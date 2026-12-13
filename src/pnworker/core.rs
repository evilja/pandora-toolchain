use crate::lib::db::core::JobDb;
use crate::lib::p2p::core::cleanup_torrent_runtime;
use crate::lib::p2p::nyaaise::TorrentType;
use crate::lib::subs::ensure_ass_bytes;
use crate::lib::mpeg::logo::ServerLogo;
use crate::pnworker::server_effects::write_job_logo;
use crate::lumiere_broker::cleanup_expired_hls;
use crate::pnworker::cache::{
    cache_encode_input, cleanup_expired_input_cache, cleanup_input_cache_startup,
    duplicate_input_path, duplicate_path_to_container, duplicate_source_orphaned,
    duplicate_source_owner,
    duplicate_source_ready, input_cache_keys, jobs_share_input, jobs_share_source, past_downloaded,
    use_cache_or_wait, use_cached_input,
};
use crate::pnworker::forwarding::{
    encode_forward_keys, forwarded_worker_for, is_forwardable_encode, mark_forwarded,
    persist_forwarded_wait, queued_encode_parent, sync_forwarded_jobs, sync_forwarded_state,
};
use crate::pnworker::batch::{
    BatchRequest, batch_child_may_dispatch, batch_page_available, build_batch_child,
    persist_batch_progress, store_batch_token,
};
use crate::pnworker::estimate::QueueEstimator;
use crate::pnworker::frontend::Frontend;
use crate::pnworker::heartbeat::core::{TypedShrine, Worker};
use crate::pnworker::keep::{
    KeywordResolve, ResolvedKeywords, cleanup_expired_keeps, cleanup_keep_startup,
    mark_output_failed, prepare_keep, reserve_output, resolve_keywords_for_keycode, scope,
    store_output,
};
use crate::pnworker::lifecycle::{cleanup_job, render};
use crate::pnworker::studio::{cleanup_expired_studios, cleanup_studios_startup};
use crate::pnworker::messages::{
    ENCODE_AUDIO_PROG, ENCODE_CONCAT_PROG, ENCODE_MUX_PROG, ENCODE_PROG, ENCODE_STALLED, ENCODE_WARNING, GITQUERY_BLOCKED, JOB_SETUP_FAIL,
    MessagePayload, QUEUE_TOO_LONG, QUEUED, TORRENT_DUPLICATE_WAIT, TORRENT_FILE_DONE, UPLOAD_DONE,
    UPLOAD_PROG, WORKER_ASSIGN,
};
use crate::pnworker::presence::{Presence, presence_from_queue};
use crate::pnworker::progress::{drive_link_from_payload, persist_side_effects};
use crate::pnworker::pull::{git_pull, git_reset, head_commit, head_oid, SyncReport};
use crate::pnworker::server_effects::load_server_settings;
use crate::pnworker::drive_cleanup::{
    delete_job_drive_upload, drive_deletable_job_type, persist_job_drive_upload,
    DriveDeleteOutcome,
};
use crate::pnworker::smartcode_drive::{replace_smartcode_upload, SmartcodeDriveUpload};
use crate::pnworker::workers::downloadworker::*;
use crate::pnworker::workers::encodeworker::*;
use crate::pnworker::workers::probeworker::*;
use crate::pnworker::workers::uploadworker::*;
use crate::pnworker::workers_view::{
    build_workers_model, render_detail_lines, render_workers_columns, worker_waiting, WorkerJobView,
};
use crate::pnworker::worker_slots::{download_worker_slots, probe_worker_slots, upload_worker_slots};
use crate::pnworker::util::job_cancelled;
use serenity::all::{Context, CreateEmbed, Message};
use std::collections::HashMap;
use std::env;
use std::path::PathBuf;
use std::time::{Instant, SystemTime, UNIX_EPOCH};
use tokio::fs::{File, create_dir_all, remove_dir_all, rename, write};
use tokio::sync::mpsc::Receiver;
use tokio::time::Duration;
use tokio::time::sleep;

pub type CommData = (u64, MessagePayload, Option<Stage>);

#[derive(Clone)]
pub enum WorkerMsg {
    Download(DownloadData),
    Probe(ProbeData),
    Preview(PreviewData),
    StudioPreview(StudioData),
    Encode(EncodeData),
    Studio(StudioData),
    Keycode(KeycodeData),
    Upload(UploadData),
    UploadAll(UploadAllData),
    Subs(SubsData),
    // The browser editor's copy of a linked video; same payload as `/subs`, different output.
    SubsMedia(SubsData),
    // Caramel Analysis of a downloaded source, with the settings it was asked for.
    Caramel(crate::pnworker::caramel::CaramelData),
}

pub const STRUCT: [&str; 3] = ["contents", "work", "log"];

pub async fn pn_worker(mut rx: Receiver<JobClass>) {
    let _proxy_monitor = crate::pnworker::proxy_health::start().await;
    let db = JobDb::new().await.unwrap();
    db.init_schema().await.unwrap();
    db.migrate().await.unwrap();
    db.fail_stale_active().await.unwrap();
    cleanup_torrent_runtime().await;
    cleanup_input_cache_startup().await;
    cleanup_keep_startup().await;
    cleanup_studios_startup().await;
    cleanup_expired_hls().await;
    crate::pnworker::subs_media::cleanup_expired_subs_media().await;
    crate::pnworker::caramel::cleanup_expired_caramel_reports().await;

    let mut queue: Vec<Job> = vec![];
    let mut shrine: TypedShrine<WorkerMsg> = TypedShrine::new();
    shrine.layer(Worker::Download, pn_dloadworker, 5, 50);
    shrine.layer(Worker::Encode, pn_encdeworker, 5, 50);
    // The same worker function on a second channel. An idle encode spends most of its life blocked
    // on the foreground marker, and `Worker::Encode` serves its jobs one at a time, so sharing that
    // lane would mean an idle job waiting for a quiet machine while being the reason it is busy.
    shrine.layer(Worker::IdleEncode, pn_encdeworker, 5, 50);
    shrine.layer(Worker::Upload, pn_uloadworker, 5, 50);
    shrine.layer(Worker::Probe, pn_probeworker, 5, 50);
    let mut queue_estimator = QueueEstimator::new();
    let mut next_encode_dispatch_order = 1u64;
    let mut encodes_since_batch = 0u64;
    let mut encode_reboot_epoch = shrine.reboot_epoch(&Worker::Encode);
    let mut idle_encode_reboot_epoch = shrine.reboot_epoch(&Worker::IdleEncode);
    let mut gitquery: Option<HalfJob> = None;
    let mut next_cache_cleanup = tokio::time::Instant::now() + Duration::from_secs(1);
    let mut next_studio_cleanup = tokio::time::Instant::now() + Duration::from_secs(60);
    let mut next_snapshot = tokio::time::Instant::now();
    // The asset manifest is read from this loop, through `build_spec`, on every job that is
    // offered to a node. Building it walks and hashes the whole font and intro corpus, so a cold
    // cache here is the entire queue stopped behind a directory scan — which is a coordinator that
    // pauses, not one that fails, and so is not a thing anything reports. Keeping it warm off the
    // runtime means this loop only ever reads it.
    if !crate::pnworker::link::client::is_mini() {
        crate::pnworker::link::assets::spawn_manifest_refresher();
    }

    loop {
        sleep(Duration::from_millis(50)).await;

        // Once a second is plenty for something a human is reading, and keeps the loop's own cost flat.
        if tokio::time::Instant::now() >= next_snapshot {
            crate::pnworker::snapshot::publish(&shrine, &queue, gitquery.is_some());
            // The boot manager's whole input. Published from here rather than read from there
            // because the queue is this loop's to own: a task reaching into it would need a lock
            // around the hottest structure in the process to answer a question that changes when
            // somebody submits a job.
            publish_boot_demand(&queue);
            next_snapshot = tokio::time::Instant::now() + Duration::from_secs(1);
        }

        shrine.drain_heartbeats().await;
        check_encode_reboot_epoch(&shrine, &mut encode_reboot_epoch, &mut queue);
        check_idle_encode_reboot_epoch(&shrine, &mut idle_encode_reboot_epoch, &mut queue);
        // A minute, like the sweeps below. These TTLs are 30 minutes and 5 hours, and every reader of
        // a keep checks `expires_at` for itself, so sweeping each second bought nothing: it walked
        // both directories and re-parsed every keep's meta.json 60 times as often as anything could
        // expire.
        if tokio::time::Instant::now() >= next_cache_cleanup {
            cleanup_expired_input_cache().await;
            cleanup_expired_keeps().await;
            next_cache_cleanup = tokio::time::Instant::now() + Duration::from_secs(60);
        }
        if tokio::time::Instant::now() >= next_studio_cleanup {
            cleanup_expired_studios().await;
            cleanup_expired_hls().await;
            crate::pnworker::subs_media::cleanup_expired_subs_media().await;
            next_studio_cleanup = tokio::time::Instant::now() + Duration::from_secs(60);
        }

        if do_queue_things(&mut rx, &db, &mut queue, &mut shrine, &mut gitquery).await {
            check_encode_reboot_epoch(&shrine, &mut encode_reboot_epoch, &mut queue);
        check_idle_encode_reboot_epoch(&shrine, &mut idle_encode_reboot_epoch, &mut queue);
            continue;
        }
        do_link_things(&db, &mut queue, &mut shrine).await;
        // After `do_link_things`, so a job a node just gave back is offered again on the same pass
        // rather than waiting for the next one.
        do_link_waiting_things(&db, &mut queue).await;
        do_pick_things(&db, &mut queue, &mut shrine).await;
        do_probe_timeout_things(&db, &mut queue).await;
        do_encode_stall_things(&db, &mut queue, &mut shrine).await;
        do_cancel_deadline_things(&mut queue);
        check_encode_reboot_epoch(&shrine, &mut encode_reboot_epoch, &mut queue);
        check_idle_encode_reboot_epoch(&shrine, &mut idle_encode_reboot_epoch, &mut queue);
        if do_worker_message_things(&db, &mut queue, &mut shrine).await {
            check_encode_reboot_epoch(&shrine, &mut encode_reboot_epoch, &mut queue);
        check_idle_encode_reboot_epoch(&shrine, &mut idle_encode_reboot_epoch, &mut queue);
            continue;
        }
        do_duplicate_waiting_things(&db, &mut queue).await;
        do_queued_download_waiting_things(&db, &mut queue, &mut shrine).await;
        check_encode_reboot_epoch(&shrine, &mut encode_reboot_epoch, &mut queue);
        check_idle_encode_reboot_epoch(&shrine, &mut idle_encode_reboot_epoch, &mut queue);
        do_job_progression_things(
            &db,
            &mut queue,
            &mut shrine,
            &mut next_encode_dispatch_order,
            &mut encodes_since_batch,
        )
        .await;
        do_batch_lease_things(&db, &mut queue).await;
        do_batch_parent_things(&db, &mut queue).await;
        if let Some(halfjob) = gitquery.take() {
            if encode_jobs_active(&queue) {
                gitquery = Some(halfjob);
            } else {
                run_gitsync(halfjob.frontend, &mut shrine, false).await;
            }
        }
        check_encode_reboot_epoch(&shrine, &mut encode_reboot_epoch, &mut queue);
        check_idle_encode_reboot_epoch(&shrine, &mut idle_encode_reboot_epoch, &mut queue);
        queue_estimator.tick(&db, &mut queue).await;
    }
}

async fn do_queue_things(
    rx: &mut Receiver<JobClass>,
    db: &JobDb,
    queue: &mut Vec<Job>,
    shrine: &mut TypedShrine<WorkerMsg>,
    gitquery: &mut Option<HalfJob>,
) -> bool {
    let Ok(jobclass) = rx.try_recv() else {
        return false;
    };
    match jobclass {
        JobClass::Job(mut job) => {
            if gitquery.is_some() && is_encode_job_type(job.pick_then.unwrap_or(job.job_type)) {
                decline_gitquery_blocked_encode(&mut job).await;
                return true;
            }
            // Batch children are spawned by the worker itself; counting them here would let one
            // batch decline every other submission with "queue too long".
            if queue.iter().filter(|job| job.batch_parent.is_none()).count() > 4 {
                job.ready = Stage::Declined;
                render(&mut job, MessagePayload::Static(QUEUE_TOO_LONG)).await;
                if matches!(job.job_type, JobType::Studio | JobType::StudioPreview) {
                    remove_dir_all(&job.directory).await.ok();
                }
                return true;
            }
            // A coordinator that only orchestrates has no encoder to fall back to, so a job no
            // node could ever take is refused here rather than accepted into a queue it would
            // never leave. The reason names the mode, since nothing else about the deployment
            // would explain why a command that works everywhere else does not work here.
            if let Some(refusal) = crate::pnworker::link::coordinator::orchestrator_refusal(&job) {
                decline_job_setup(&mut job, refusal).await;
                if matches!(job.job_type, JobType::Studio | JobType::StudioPreview) {
                    remove_dir_all(&job.directory).await.ok();
                }
                return true;
            }
            if admit_job(db, queue, shrine, job).await {
                return true;
            }
        }
        JobClass::HalfJob(halfjob) => {
            handle_half_job(db, queue, shrine, halfjob, gitquery).await;
        }
        JobClass::DriveDelete(request) => {
            let db = db.clone();
            tokio::spawn(async move {
                handle_drive_delete(&db, request).await;
            });
        }
        JobClass::Pick(request) => {
            return handle_pick(db, queue, shrine, request).await;
        }
    }
    false
}

// Where a job that has been accepted goes: to a node when one should have it, and into this
// machine's own pipeline otherwise. Split out of the intake because a job is admitted twice when
// its source had to be listed first — once as the listing, and again as the encode it becomes —
// and the second time must take exactly the route the first did, without the queue-length and
// orchestrator refusals that were already answered. Returns whether the loop should start over.
async fn admit_job(
    db: &JobDb,
    queue: &mut Vec<Job>,
    shrine: &mut TypedShrine<WorkerMsg>,
    mut job: Job,
) -> bool {
    if job.pick_then.is_some() {
        job.pick_keep = job.keep.take();
    }
    // A job whose only route to its input is the `.torrent` its probe saved here used to be
    // refused a node for having no fetchable source. Reading it now is what lets it travel.
    let source_extras = crate::pnworker::link::coordinator::LeaseSource {
        torrent_file: read_job_torrent_file(&job).await,
        probe_job_id: None,
    };
    match try_link_offload(db, &mut job, source_extras).await {
        LinkOffload::Offered => {
            if let Err(e) = db.insert_job(&job).await {
                eprintln!("[Pandora] job {} insert failed: {}", job.job_id, e);
                decline_job_setup(&mut job, "internal error").await;
                crate::pnworker::link::board::release(job.job_id);
                return true;
            }
            queue.push(job);
            return true;
        }
        // Held for a node. The row and the message are this machine's exactly as a leased
        // job's are; only the dispatch is somewhere that does not exist yet.
        LinkOffload::Waiting => {
            if let Err(e) = db.insert_job(&job).await {
                eprintln!("[Pandora] job {} insert failed: {}", job.job_id, e);
                decline_job_setup(&mut job, "internal error").await;
                return true;
            }
            render_link_waiting(&mut job).await;
            queue.push(job);
            return true;
        }
        LinkOffload::Declined => return true,
        LinkOffload::Local => {}
    }
    if queue_new_job(db, queue, shrine, &mut job).await {
        return true;
    }
    if let Err(e) = db.insert_job(&job).await {
        eprintln!("[Pandora] job {} insert failed: {}", job.job_id, e);
        decline_job_setup(&mut job, "internal error").await;
        return true;
    }
    persist_keep_reserved(db, &job).await;
    persist_batch_progress(db, &job).await;
    queue.push(job);
    false
}

async fn handle_drive_delete(db: &JobDb, request: DriveDeleteRequest) {
    let row = match db.get_job(request.job_id).await {
        Ok(Some(row)) => row,
        Ok(None) => return,
        Err(error) => {
            eprintln!(
                "[drive-delete] could not read reacted job {}: {}",
                request.job_id, error
            );
            return;
        }
    };
    if row.channel_id as u64 != request.channel_id
        || !request.may_delete(row.author as u64)
        // Cancelled as well as Uploaded: a cancel mid-upload can leave a finished Drive copy, and
        // only a job that actually holds a deletion capability gets past the lookup below.
        || !matches!(
            crate::lib::db::core::stage_from_int(row.stage),
            Some(Stage::Uploaded | Stage::Cancelled)
        )
        || ![
            JobType::Encode as u16 as i64,
            JobType::Pancode as u16 as i64,
            JobType::Keycode as u16 as i64,
            JobType::Studio as u16 as i64,
        ]
        .contains(&row.job_type)
    {
        return;
    }
    match delete_job_drive_upload(db, request.job_id).await {
        Ok(DriveDeleteOutcome::Deleted { affected_jobs }) => println!(
            "[drive-delete] user {} removed Google Drive upload for job {} (shared job records: {:?})",
            request.author, request.job_id, affected_jobs
        ),
        Ok(DriveDeleteOutcome::NoCapability) => println!(
            "[drive-delete] job {} has no retained Google Drive deletion capability",
            request.job_id
        ),
        Err(error) => eprintln!(
            "[drive-delete] Google Drive removal failed for job {}: {}",
            request.job_id, error
        ),
    }
}

fn is_encode_job_type(job_type: JobType) -> bool {
    matches!(
        job_type,
        JobType::Encode | JobType::Pancode | JobType::Keycode | JobType::Studio | JobType::Batch
    )
}

fn encode_jobs_active(queue: &[Job]) -> bool {
    // An encode still listing its source is an encode that has not started yet, not a probe.
    queue
        .iter()
        .any(|job| is_encode_job_type(job.pick_then.unwrap_or(job.job_type)))
}

async fn decline_gitquery_blocked_encode(job: &mut Job) {
    job.ready = Stage::Declined;
    job.worker = "gitquery".to_string();
    render(
        job,
        MessagePayload::Static(GITQUERY_BLOCKED),
    )
    .await;
}

async fn decline_job_setup(job: &mut Job, reason: &str) {
    job.ready = Stage::Declined;
    if let Some(keep) = &job.keep {
        mark_output_failed(&scope(job.server_id), keep).await.ok();
    }
    render(
        job,
        MessagePayload::Progress(JOB_SETUP_FAIL, vec![reason.to_string()]),
    )
    .await;
    let _ = remove_dir_all(&job.directory).await;
}

// The lane a job's encode was dispatched to, written into `job.worker` and read back wherever the
// two have to be told apart — which lane rebooted, and whether the encode holds the foreground
// marker every other idle encoder waits on.
pub const FOREGROUND_ENCODE_WORKER: &str = "enc-main";
pub const IDLE_ENCODE_WORKER: &str = "enc-idle";

// A rebooted layer starts with an empty inbox, so whatever was queued for the old one is gone and
// has to be dispatched again. Only jobs handed to a *previous* layer qualify: `shrine.send` reboots
// an expired layer before sending, so without the epoch check the job dispatched microseconds ago
// would be cleared and sent a second time, putting two encoders on one work directory.
//
// The two encode lanes reboot on separate clocks, so a reset has to name the lane it is for: an
// `enc-main` job holding a dispatch epoch from its own lane would otherwise be handed back every
// time the idle lane rebooted past it, and dispatched a second time onto a directory an encoder
// still holds.
fn reset_encode_dispatches_after_reboot(queue: &mut [Job], epoch: u32, idle_lane: bool) {
    for job in queue {
        if (job.worker == IDLE_ENCODE_WORKER) != idle_lane {
            continue;
        }
        if job.encode_dispatch_epoch >= epoch {
            continue;
        }
        if job.ready == Stage::Downloaded
            || (job.job_type == JobType::Keycode && job.ready == Stage::Queued)
        {
            job.encode_dispatched = false;
            job.encode_dispatch_order = None;
            job.encode_dispatched_at = None;
            job.opportunistic_encode = false;
        }
    }
}

// An encode-class job that will need `enc-main` and is still waiting on its input. A job that is
// ready to encode while one of these sits ahead of it in the queue only got there first because
// its download was quicker, and taking the encoder would make the job that was asked for first
// wait out this whole encode once its own input lands.
fn awaits_its_input(job: &Job) -> bool {
    matches!(job.job_type, JobType::Encode | JobType::Pancode)
        && job.forward_parent.is_none()
        && job.link_node.is_none()
        && !job.link_waiting
        && !job.encode_dispatched
        && matches!(job.ready, Stage::Queued | Stage::Downloading)
}

// How close to done an overtaken job lets an opportunistic encode get before it stops waiting for
// it. A pause costs nothing, but one taken a minute from the end parks a finished-but-for-the-tail
// encode — its work directory, its message, its queue slot — behind however long the encode that
// displaced it runs, which for a feature-length source is hours. The last few minutes are worth
// waiting out; anything longer is not.
const OPPORTUNISTIC_FINISH_ETA: Duration = Duration::from_secs(3 * 60);
// A progress reading older than this is not a slow encode, it is one that has stopped saying
// anything — paused on the marker, or wedged — and neither is worth holding the encoder for.
const OPPORTUNISTIC_PROGRESS_FRESH: Duration = Duration::from_secs(30);

// Whether an opportunistic encode is close enough to the end that the job it overtook should let
// it finish instead of stopping it. Measured in time rather than in frames: ninety percent of a
// six-hour encode is still most of an hour, and the question being asked is how long the waiting
// job would have to wait.
fn nearly_finished_encode(job: &Job, now: Duration) -> bool {
    if !job.opportunistic_encode
        || !job.encode_dispatched
        || !matches!(job.ready, Stage::Downloaded | Stage::Encoding)
    {
        return false;
    }
    let (Some(frame), Some(total), Some(fps)) =
        (job.encode_frame, job.encode_total, job.encode_fps)
    else {
        return false;
    };
    if total == 0 || fps <= 0.0 {
        return false;
    }
    if !job
        .encode_last_frame_at
        .is_some_and(|at| now.saturating_sub(at) <= OPPORTUNISTIC_PROGRESS_FRESH)
    {
        return false;
    }
    total.saturating_sub(frame) as f64 / fps <= OPPORTUNISTIC_FINISH_ETA.as_secs_f64()
}

fn check_encode_reboot_epoch(
    shrine: &TypedShrine<WorkerMsg>,
    encode_reboot_epoch: &mut u32,
    queue: &mut [Job],
) {
    let current_encode_reboot_epoch = shrine.reboot_epoch(&Worker::Encode);
    if current_encode_reboot_epoch != *encode_reboot_epoch {
        reset_encode_dispatches_after_reboot(queue, current_encode_reboot_epoch, false);
        *encode_reboot_epoch = current_encode_reboot_epoch;
    }
}

// The idle lane reboots on its own clock, and a job dispatched into it before the reboot has to be
// handed back the same way an `enc-main` one is. Its jobs carry the same `encode_dispatched` flag,
// so the reset is the same; only the epoch it is compared against differs.
fn check_idle_encode_reboot_epoch(
    shrine: &TypedShrine<WorkerMsg>,
    idle_encode_reboot_epoch: &mut u32,
    queue: &mut [Job],
) {
    let current = shrine.reboot_epoch(&Worker::IdleEncode);
    if current != *idle_encode_reboot_epoch {
        reset_encode_dispatches_after_reboot(queue, current, true);
        *idle_encode_reboot_epoch = current;
    }
}

enum LinkOffload {
    // Handed to a node. The mirror row is inserted and queued, but nothing is dispatched here.
    Offered,
    // Keep it on this machine, exactly as before the link existed.
    Local,
    // Held for a node. Only an orchestrator produces this: the job is queued and rendered but
    // dispatched to nothing here, and `do_link_waiting_things` offers it as soon as a node is free.
    Waiting,
    // Setup refused the job outright (an unusable subtitle); it is already finished.
    Declined,
}

// The one place a job leaves this machine. It runs before `queue_new_job`, because everything that
// function does — preparing a work directory, dispatching a download — is what the node will do
// instead. A job that finds no free node simply falls through and runs here, so the cluster being
// full, drained, or absent is never a reason for work to wait.
async fn try_link_offload(
    db: &JobDb,
    job: &mut Job,
    source_extras: crate::pnworker::link::coordinator::LeaseSource,
) -> LinkOffload {
    try_link_offload_to(db, job, source_extras, None).await
}

// The same thing with the node already decided. Only a `/keycode` uses it: its inputs are keywords
// and a keyword is a file on the machine that produced it, so a free node is no use — this is the
// one lease that is not a scheduling choice.
async fn try_link_offload_to(
    db: &JobDb,
    job: &mut Job,
    source_extras: crate::pnworker::link::coordinator::LeaseSource,
    pin: Option<&str>,
) -> LinkOffload {
    // Where a keep chain already lives, when this job is continuing one.
    let placement = match pin {
        Some(node) => KeepPlacement::Pinned(node.to_string()),
        None => keep_placement(job).await,
    };
    // A job pinned to one machine must never quietly run somewhere else, whatever this coordinator
    // would otherwise do with it: that is the whole of what the pin is for.
    let pinned = matches!(placement, KeepPlacement::Pinned(_));
    let chosen = match placement {
        // Every part of a keep chain has to end up on one machine, or the `/keycode` that joins
        // them has nowhere to run — and the failure would land on the person running the join,
        // hours after the encode that caused it. A part whose parent is here stays here.
        KeepPlacement::Local => {
            if crate::pnworker::link::coordinator::is_orchestrator() {
                // The chain was started on this machine, which no longer encodes. Continuing it is
                // impossible rather than merely slow, so it is said now instead of after a wait
                // that could never end.
                decline_job_setup(
                    job,
                    "the keyword this continues was kept on the coordinator, which now runs no encodes",
                )
                .await;
                return LinkOffload::Declined;
            }
            return LinkOffload::Local;
        }
        KeepPlacement::Pinned(node) => Ok(node),
        KeepPlacement::Free => {
            crate::pnworker::link::coordinator::choose_node(job, source_extras.has_file())
        }
    };
    let must_offload =
        pinned || crate::pnworker::link::coordinator::must_offload(job, source_extras.has_file());
    let node = match chosen {
        Ok(node) => node,
        Err(reason) => {
            // On an ordinary coordinator this is the whole answer: no node, so it runs here. An
            // orchestrator has no local encoder to fall back to, so the job is held instead — with
            // the reason attached, because a job that sits still and says nothing is the one
            // failure mode this mode could introduce.
            if must_offload {
                return hold_for_node(db, job, reason.describe()).await;
            }
            return LinkOffload::Local;
        }
    };
    // An HLS-only release is served for twelve hours from the machine that published it, and a
    // node has no public hostname to serve it from. Such a job is still encoded remotely; the node
    // holds its finished MP4 and hands it back, and this machine does the publishing, so every
    // playback URL stays on the one hostname that is already public. Distribution uploads the
    // original file to external hosts on the node, independently of the guild's HLS policy.
    let return_output = job.job_type != JobType::Distribute
        && crate::pnworker::server_config::server_hls_enabled(job.server_id).await;
    // A node has no `meta.pandora` for the originating guild, so the upload policy travels with
    // the job rather than being looked up on the far side.
    let drive_only = crate::pnworker::server_config::server_drive_only(job.server_id).await;
    let label = crate::pnworker::link::coordinator::worker_label(&node);
    // The same preparation a local job gets, and for the same reason: this is where a subtitle is
    // normalised to ASS and where an unusable one is refused with its own message, so a node can
    // never be the thing that discovers the attachment was a PGS stream.
    if let Err(reason) = prepare_queued_job(job, &label, true).await {
        decline_job_setup(job, &reason).await;
        return LinkOffload::Declined;
    }
    // The keyword a kept output will be stored under is allocated here, before the spec is built,
    // because the pool is one namespace and this machine is the one that hands out of it: two
    // machines choosing freely would give the same word to two keeps and describe one nobody asked
    // for. It also reserves the record, which is what a later `/keycode` reads to find out the
    // keep exists and, once the node reports, which machine is holding it.
    if job.keep.is_some() {
        let kind = crate::pnworker::link::coordinator::keep_kind_for(job);
        if !prepare_keep_job(job, kind).await {
            decline_job_setup(job, "the keyword for this keep could not be reserved").await;
            return LinkOffload::Declined;
        }
    }
    let spec = crate::pnworker::link::coordinator::build_spec(
        job,
        &source_extras,
        return_output,
        drive_only,
    );
    if !crate::pnworker::link::board::offer(&node, spec) {
        // The node stopped being a candidate between the choice and the offer. Somewhere else has
        // to own the job — the waiting pool, for an orchestrator or for anything pinned to one
        // machine, and this machine's own encoders otherwise.
        if must_offload {
            return hold_for_node(db, job, format!("`{node}` stopped taking work")).await;
        }
        return LinkOffload::Local;
    }
    job.link_waiting = false;
    job.link_wait_reason = None;
    job.link_node = Some(node.clone());
    job.link_return_output = return_output;
    job.worker = label;
    job.ready = Stage::Queued;
    db.update_worker(job.job_id, &job.worker).await.ok();
    println!(
        "[link] job {} offered to {}{}",
        job.job_id,
        node,
        if return_output { " (output returns here for HLS publication)" } else { "" }
    );
    LinkOffload::Offered
}

// Where a job that continues an existing keep has to run.
//
// A keep exists so a later `/keycode` can join it, and a join is one ffmpeg run over one set of
// files: parts of a chain scattered over two machines are parts that can never be joined. The
// parent keyword's own record is what says where the chain is, so every part after the first
// follows it — and a chain that started here stays here, which is the behaviour a deployment with
// no nodes always had.
enum KeepPlacement {
    Free,
    Local,
    Pinned(String),
}

async fn keep_placement(job: &Job) -> KeepPlacement {
    let Some(parent) = job.keep.as_ref().and_then(|keep| keep.keyword.clone()) else {
        // A keep that starts a chain can begin anywhere; everything after it follows.
        return KeepPlacement::Free;
    };
    let scope = scope(job.server_id);
    if let Some(node) = crate::pnworker::keep::keyword_node(&scope, &parent).await {
        return KeepPlacement::Pinned(node);
    }
    if crate::pnworker::keep::keyword_is_local(&scope, &parent).await {
        return KeepPlacement::Local;
    }
    // No such keyword. Preparation refuses it in a moment with a message naming it, which is a
    // better place for that answer than here.
    KeepPlacement::Free
}

// The worker label a job held for a node wears. It is deliberately not `lnk-…`: nothing is running
// it, and `/workers` reading it as a leased job would show a machine that has never seen it.
pub(crate) const LINK_WAITING_WORKER: &str = "lnk-wait";

// Holds a job for a node instead of running it here. Only ever reached on an orchestrator.
//
// The job is prepared exactly as an offered one is — that is where an unusable subtitle is refused
// with its own message — so the difference between waiting and leased is one flag and a reason,
// and the moment a node frees, `do_link_waiting_things` offers it with nothing left to do first.
async fn hold_for_node(db: &JobDb, job: &mut Job, reason: String) -> LinkOffload {
    if !job.link_waiting {
        // The same preparation an offered job gets, and for the same reason: a subtitle that
        // cannot be used is refused here rather than after an unbounded wait for a node.
        if let Err(refusal) = prepare_queued_job(job, LINK_WAITING_WORKER, true).await {
            decline_job_setup(job, &refusal).await;
            return LinkOffload::Declined;
        }
        job.link_waiting = true;
        job.ready = Stage::Queued;
        job.worker = LINK_WAITING_WORKER.to_string();
        db.update_worker(job.job_id, &job.worker).await.ok();
    }
    if job.link_wait_reason.as_deref() != Some(reason.as_str()) {
        println!("[link] job {} is waiting for a node: {reason}", job.job_id);
        job.link_wait_reason = Some(reason);
    }
    LinkOffload::Waiting
}

async fn queue_new_job(
    db: &JobDb,
    queue: &mut Vec<Job>,
    shrine: &mut TypedShrine<WorkerMsg>,
    job: &mut Job,
) -> bool {
    match job.job_type {
        JobType::Encode => queue_encode_job(db, queue, shrine, job).await,
        JobType::Probe => queue_probe_job(db, queue, shrine, job).await,
        // A browser-editor source needs exactly what an extraction does — the one video file —
        // so it queues the same way and only differs once downloaded.
        // Caramel Analysis reads the same single video, so it queues the same way too.
        JobType::Subs | JobType::SubsMedia | JobType::Caramel => queue_subs_job(db, queue, shrine, job).await,
        JobType::Pancode => queue_pancode_job(db, queue, shrine, job).await,
        JobType::Batch => queue_batch_job(db, queue, shrine, job).await,
        JobType::Backup | JobType::Distribute => queue_backup_job(db, queue, shrine, job).await,
        JobType::BackupAll => queue_backup_all_job(db, queue, shrine, job).await,
        JobType::Keycode => queue_keycode_job(db, queue, shrine, job).await,
        JobType::Preview => queue_preview_job(db, queue, shrine, job).await,
        JobType::Studio => queue_studio_job(db, queue, shrine, job).await,
        JobType::StudioPreview => queue_studio_preview_job(db, queue, shrine, job).await,
        _ => false,
    }
}

// Sets up the work directory for a queued job. The error string is the reason the
// caller hands to decline_job_setup, so subtitle problems reach the user as themselves
// instead of a generic setup failure.
async fn prepare_queued_job(job: &mut Job, worker: &str, write_subtitle: bool) -> Result<(), String> {
    job.worker = worker.to_string();
    if let Some((parent, keyword)) = keep_keywords(job) {
        render(
            job,
            MessagePayload::Progress(crate::pnworker::messages::KEEP_READY, vec![parent, keyword]),
        )
        .await;
    } else {
        render(job, MessagePayload::Static(QUEUED)).await;
    }
    for i in STRUCT {
        if let Err(e) = create_dir_all(job.directory.join(i)).await {
            eprintln!(
                "[Pandora] job {} work directory setup failed: {}",
                job.job_id, e
            );
            return Err("could not prepare the work directory".to_string());
        }
    }
    if write_subtitle {
        // Anything ffmpeg can read as text is accepted and normalised here, since libass
        // only takes ASS/SSA and the attachment arrives as raw bytes.
        if !job.attachment.is_empty() {
            match ensure_ass_bytes(&job.attachment).await {
                Ok(converted) => {
                    if converted.warning.is_some() {
                        println!("[Pandora] job {} subtitle converted to ASS", job.job_id);
                    }
                    job.attachment = converted.bytes;
                }
                Err(e) => {
                    eprintln!("[Pandora] job {} subtitle conversion failed: {}", job.job_id, e);
                    return Err(e);
                }
            }
        }
        if let Err(e) = write(
            job.directory.join("contents").join("subtitle.ass"),
            &job.attachment,
        )
        .await
        {
            eprintln!(
                "[Pandora] job {} subtitle setup failed: {}",
                job.job_id, e
            );
            return Err("could not prepare the work directory".to_string());
        }
        if let Some(watermark) = &job.server_watermark {
            if let Err(e) = write(
                job.directory.join("contents").join("server_watermark.ass"),
                watermark,
            )
            .await
            {
                eprintln!(
                    "[Pandora] job {} watermark setup failed: {}",
                    job.job_id, e
                );
                return Err("could not prepare the work directory".to_string());
            }
        }
        // Beside the job rather than read from the server's config directory at encode time, so a
        // logo replaced while this job was queued cannot change what it ships — the same reason the
        // ASS watermark is copied here, and the same reason a leased job carries its bytes.
        //
        // The placement is written beside the picture because the job directory is what every
        // worker reads: the download worker's speculative prefix and the encode that adopts it both
        // have to burn in the same logo in the same corner, and one of them reading the server's
        // live config would produce half an episode with the logo somewhere else.
        if let Some(logo) = &job.server_logo {
            if let Err(e) = write_job_logo(&job.directory, logo).await {
                eprintln!("[Pandora] job {} logo setup failed: {}", job.job_id, e);
                return Err("could not prepare the work directory".to_string());
            }
        }
    }
    Ok(())
}

async fn queue_encode_job(
    db: &JobDb,
    queue: &mut Vec<Job>,
    shrine: &mut TypedShrine<WorkerMsg>,
    job: &mut Job,
) -> bool {
    if !prepare_keep_job(job, KeepKind::Encode).await {
        render(
            job,
            MessagePayload::Progress(
                crate::pnworker::messages::KEEP_FAIL,
                vec!["invalid or unavailable keyword".to_string()],
            ),
        )
        .await;
        return true;
    }
    if let Err(reason) = prepare_queued_job(job, "dwl-pending", true).await {
        decline_job_setup(job, &reason).await;
        return true;
    }
    if let Some((parent_id, parent_stage, forwarded_worker)) = queued_encode_parent(job, queue) {
        mark_forwarded(job, parent_id, parent_stage, &forwarded_worker);
        render(
            job,
            MessagePayload::Progress(TORRENT_DUPLICATE_WAIT, vec![parent_id.to_string()]),
        )
        .await;
        if let Err(e) = db.insert_job(job).await {
            eprintln!(
                "[Pandora] forwarded job {} insert failed: {}",
                job.job_id, e
            );
        }
        persist_forwarded_wait(db, job).await;
        queue.push(job.clone());
        return true;
    }
    // Empty for every encode that names its source outright. An index is only here when the source
    // turned out to be a pack and the requester picked a file out of its listing.
    queue_download_job(db, queue, shrine, job, job.probe_file_index.into_iter().collect(), false).await
}

async fn queue_probe_job(
    db: &JobDb,
    queue: &[Job],
    shrine: &mut TypedShrine<WorkerMsg>,
    job: &mut Job,
) -> bool {
    if let Err(reason) = prepare_queued_job(job, "prw-pending", false).await {
        decline_job_setup(job, &reason).await;
        return true;
    }
    if !dispatch_or_kill(
        shrine,
        &Worker::Probe,
        WorkerMsg::Probe((job.directory.clone(), job.torrent.clone(), job.job_id)),
        job,
        db,
        true,
    )
    .await
    {
        return true;
    }
    job.ready = Stage::Probing;
    job.frontend
        .set_presence(Presence::Probing {
            idx: queue.len(),
            total: queue.len() + 1,
        })
        .await;
    false
}

// A job built from a probe adopts the .torrent the probe already fetched instead of downloading it
// again: the file index the caller picked is an index into that exact metainfo, so refetching risks
// selecting against a different one. Returns whether the copy landed — what a miss means is the
// caller's to decide: most fall back to refetching from the link (see `can_refetch_probed_source`).
// The `.torrent` this job would download from, if it is a file on this machine rather than a link.
// A job that has one can be leased even with an empty source link, because the bytes travel with it.
pub(crate) async fn read_job_torrent_file(job: &Job) -> Option<Vec<u8>> {
    // A link or a magnet is something the node can resolve for itself, and the metainfo can be
    // hundreds of kilobytes of lease payload. Only a source with no route at all needs the bytes.
    if !job.torrent.get().trim().is_empty() {
        return None;
    }
    let candidates = [
        job.directory.join("contents").join("fetch.torrent"),
        // Before a Pancode is set up its own copy does not exist yet; the probe that produced its
        // file list is holding the only one.
        job.probe_job_id
            .map(|probe_id| probe_work_dir(probe_id).join("contents").join("fetch.torrent"))
            .unwrap_or_default(),
    ];
    for path in candidates {
        if path.as_os_str().is_empty() {
            continue;
        }
        if let Ok(bytes) = tokio::fs::read(&path).await {
            if !bytes.is_empty() {
                return Some(bytes);
            }
        }
    }
    None
}

// Whether a job whose probe's `.torrent` is gone can fetch it again from its own link. Only a
// torrent link or a magnet names the metainfo the probe listed; a Drive or direct link was never
// probed, and an empty link (an API backup named only by its probe) has nothing to fetch. A probe
// is cleaned up with its work directory, so a pick `/source` recorded in `SOURCE.md` outlives it
// within hours — `/episode-file` and `/smartcode` read those picks long after.
fn can_refetch_probed_source(torrent: &TorrentType) -> bool {
    matches!(torrent, TorrentType::Link(_) | TorrentType::Magnet(_)) && !torrent.get().trim().is_empty()
}

fn probe_work_dir(probe_id: u64) -> PathBuf {
    env::current_dir()
        .unwrap_or_else(|_| PathBuf::from("."))
        .join("DB")
        .join("work")
        .join(probe_id.to_string())
}

async fn adopt_probe_torrent(job: &Job, probe_id: u64) -> bool {
    let probe_dir = env::current_dir()
        .unwrap_or_else(|_| PathBuf::from("."))
        .join("DB")
        .join("work")
        .join(probe_id.to_string());
    tokio::fs::copy(
        probe_dir.join("contents").join("fetch.torrent"),
        job.directory.join("contents").join("fetch.torrent"),
    )
    .await
    .is_ok()
}

async fn queue_pancode_job(
    db: &JobDb,
    queue: &[Job],
    shrine: &mut TypedShrine<WorkerMsg>,
    job: &mut Job,
) -> bool {
    let Some(probe_id) = job.probe_job_id else {
        decline_job_setup(job, "probe job id missing").await;
        return true;
    };
    if !prepare_keep_job(job, KeepKind::Encode).await {
        render(
            job,
            MessagePayload::Progress(
                crate::pnworker::messages::KEEP_FAIL,
                vec!["invalid or unavailable keyword".to_string()],
            ),
        )
        .await;
        return true;
    }
    if let Err(reason) = prepare_queued_job(job, "dwl-pending", true).await {
        decline_job_setup(job, &reason).await;
        return true;
    }

    if !adopt_probe_torrent(job, probe_id).await && job.torrent.get().trim().is_empty() {
        decline_job_setup(job, "probe torrent data is no longer available").await;
        return true;
    }

    if let Some(index) = job.probe_file_index {
        if let Some(episode) = listed_file_episode(db, probe_id, index).await {
            job.display_link = Some(format!(
                "{} • file #{} • {}",
                crate::lib::p2p::nyaaise::display_source_link(&job.torrent.get()),
                index,
                episode
            ));
        }
    }
    queue_download_job(db, queue, shrine, job, job.probe_file_index.into_iter().collect(), false).await
}

// Extraction needs the video and nothing else — no subtitle attachment, no
// preset — so it queues straight to the downloader and picks a probed file index
// when one was supplied.
async fn queue_subs_job(
    db: &JobDb,
    queue: &[Job],
    shrine: &mut TypedShrine<WorkerMsg>,
    job: &mut Job,
) -> bool {
    if let Err(reason) = prepare_queued_job(job, "dwl-pending", false).await {
        decline_job_setup(job, &reason).await;
        return true;
    }
    if let Some(probe_id) = job.probe_job_id {
        if !adopt_probe_torrent(job, probe_id).await && job.torrent.get().trim().is_empty() {
            decline_job_setup(job, "probe torrent data is no longer available").await;
            return true;
        }
    }
    queue_download_job(
        db,
        queue,
        shrine,
        job,
        job.probe_file_index.into_iter().collect(),
        false,
    )
    .await
}

// A batch owns one download of many files. Its own work directory only ever holds the torrent —
// the per-episode subtitle goes to the child job that the finished file is handed to, so nothing
// here writes `contents/subtitle.ass`.
async fn queue_batch_job(
    db: &JobDb,
    queue: &[Job],
    shrine: &mut TypedShrine<WorkerMsg>,
    job: &mut Job,
) -> bool {
    let Some(batch) = job.batch.clone() else {
        decline_job_setup(job, "batch selection missing").await;
        return true;
    };
    if batch.entries.is_empty() {
        decline_job_setup(job, "batch selection is empty").await;
        return true;
    }
    if let Err(reason) = prepare_queued_job(job, "dwl-pending", false).await {
        decline_job_setup(job, &reason).await;
        return true;
    }

    if !adopt_probe_torrent(job, batch.probe_job_id).await && job.torrent.get().trim().is_empty() {
        decline_job_setup(job, "probe torrent data is no longer available").await;
        return true;
    }

    store_batch_token(&batch.token, job.job_id).await;
    // A batch parent's whole job is one download feeding children that hard-link out of it, and a
    // coordinator that downloads no video cannot be the one doing it. Every episode is leased
    // instead — `do_batch_lease_things` claims each entry into a child a node fetches for itself —
    // so the parent is only bookkeeping: it holds the metainfo the children travel with, and it
    // waits for them.
    //
    // Leaving it at `Queued` is what stops the download and everything downstream of it. The stage
    // is not a lie about a torrent that is running, `settle_download` never fires (there is no
    // delivery that could come up short), and `do_batch_parent_things` still ends the batch when
    // the last episode is terminal.
    if crate::pnworker::link::coordinator::is_orchestrator() {
        job.ready = Stage::Queued;
        job.worker = LINK_WAITING_WORKER.to_string();
        db.update_worker(job.job_id, &job.worker).await.ok();
        render_batch_parent(job).await;
        return false;
    }
    queue_download_job(db, queue, shrine, job, batch.file_indices(), true).await
}

async fn queue_backup_job(
    db: &JobDb,
    queue: &[Job],
    shrine: &mut TypedShrine<WorkerMsg>,
    job: &mut Job,
) -> bool {
    if !prepare_keep_job(job, KeepKind::Backup).await {
        render(
            job,
            MessagePayload::Progress(
                crate::pnworker::messages::KEEP_FAIL,
                vec!["invalid or unavailable keyword".to_string()],
            ),
        )
        .await;
        return true;
    }
    if let Err(reason) = prepare_queued_job(job, "dwl-pending", false).await {
        decline_job_setup(job, &reason).await;
        return true;
    }
    if let Some(probe_id) = job.probe_job_id {
        if !adopt_probe_torrent(job, probe_id).await && !can_refetch_probed_source(&job.torrent) {
            decline_job_setup(job, "probe torrent data is no longer available").await;
            return true;
        }
    }
    queue_download_job(db, queue, shrine, job, job.probe_file_index.into_iter().collect(), false).await
}

async fn queue_keycode_job(
    db: &JobDb,
    queue: &[Job],
    _shrine: &mut TypedShrine<WorkerMsg>,
    job: &mut Job,
) -> bool {
    if let Err(reason) = prepare_queued_job(job, "enc-main", !job.attachment.is_empty()).await {
        decline_job_setup(job, &reason).await;
        return true;
    }
    let Some(request) = job.keycode.clone() else {
        render(
            job,
            MessagePayload::Progress(
                crate::pnworker::messages::KEYCODE_FAIL,
                vec!["missing keycode request".to_string()],
            ),
        )
        .await;
        return true;
    };
    if request.keywords.is_empty() {
        render(
            job,
            MessagePayload::Progress(
                crate::pnworker::messages::KEYCODE_FAIL,
                vec!["at least one keyword is required".to_string()],
            ),
        )
        .await;
        return true;
    }
    persist_keycode_waiting(db, job, &request.keywords).await;
    job.frontend
        .set_presence(Presence::QueueTotal(queue.len() + 1))
        .await;
    false
}

enum KeycodeDispatch {
    Waiting,
    Dispatched,
    Failed,
}

async fn try_dispatch_keycode(
    db: &JobDb,
    shrine: &mut TypedShrine<WorkerMsg>,
    job: &mut Job,
    next_encode_dispatch_order: &mut u64,
) -> KeycodeDispatch {
    let Some(request) = job.keycode.clone() else {
        return fail_keycode(db, job, "missing keycode request").await;
    };
    let resolved =
        match resolve_keywords_for_keycode(&scope(job.server_id), &request.keywords).await {
            Ok(KeywordResolve::Ready(resolved)) => resolved,
            Ok(KeywordResolve::Waiting(waiting)) => {
                persist_keycode_waiting(db, job, &waiting).await;
                return KeycodeDispatch::Waiting;
            }
            Err(e) => return fail_keycode(db, job, &e).await,
        };
    dispatch_keycode_ready(
        db,
        shrine,
        job,
        request,
        resolved,
        next_encode_dispatch_order,
    )
    .await
}

async fn dispatch_keycode_ready(
    db: &JobDb,
    shrine: &mut TypedShrine<WorkerMsg>,
    job: &mut Job,
    _request: KeycodeRequest,
    resolved: ResolvedKeywords,
    next_encode_dispatch_order: &mut u64,
) -> KeycodeDispatch {
    if resolved.kind == KeepKind::Backup && job.attachment.is_empty() {
        return fail_keycode(db, job, "backup keywords require a subtitle").await;
    }
    // Every keyword lives on one Pandora Mini node, so the join runs there. This is the one lease
    // that is not a scheduling decision: the files are where they are, and a free node with an
    // empty keep store cannot do the work however idle it is.
    if let Some(node) = crate::pnworker::link::coordinator::keycode_node(&resolved) {
        return lease_keycode_to(db, job, &node).await;
    }
    let inputs = resolved.paths;
    let concat = job.preset.concat().clone();
    if inputs.is_empty() {
        return fail_keycode(db, job, "no usable keyword outputs").await;
    }
    job.worker = "enc-main".to_string();
    db.update_worker(job.job_id, &job.worker).await.ok();
    if !dispatch_or_kill(
        shrine,
        &Worker::Encode,
        WorkerMsg::Keycode((
            job.directory.clone(),
            inputs,
            concat,
            resolved.kind,
            job.job_id,
            job.server_id,
        )),
        job,
        db,
        false,
    )
    .await
    {
        return KeycodeDispatch::Failed;
    }
    // Read the epoch after the send: `shrine.send` may have rebooted an expired layer on its way in.
    mark_encode_dispatched(
        job,
        next_encode_dispatch_order,
        shrine.reboot_epoch(&Worker::Encode),
    );
    KeycodeDispatch::Dispatched
}

// Hands a `/keycode` to the node holding its keeps.
//
// A failed offer is not a failed job: the node is very likely restarting, and the keeps are still
// on its disk. The job goes back to waiting and is offered again on a later pass — and if the node
// never returns, the keeps expire and `resolve_keywords_for_keycode` ends the job with the reason,
// which is a better answer than failing it the moment a machine reboots.
async fn lease_keycode_to(db: &JobDb, job: &mut Job, node: &str) -> KeycodeDispatch {
    let source = crate::pnworker::link::coordinator::LeaseSource::default();
    match try_link_offload_to(db, job, source, Some(node)).await {
        LinkOffload::Offered => KeycodeDispatch::Dispatched,
        LinkOffload::Declined => KeycodeDispatch::Failed,
        LinkOffload::Local | LinkOffload::Waiting => {
            eprintln!(
                "[link] job {} could not be offered to `{node}`, which holds its keywords; waiting",
                job.job_id
            );
            KeycodeDispatch::Waiting
        }
    }
}

async fn fail_keycode(db: &JobDb, job: &mut Job, reason: &str) -> KeycodeDispatch {
    job.ready = Stage::Failed;
    job.worker = "key-fail".to_string();
    db.update_stage(job.job_id, Stage::Failed).await.ok();
    db.update_worker(job.job_id, &job.worker).await.ok();
    render(
        job,
        MessagePayload::Progress(
            crate::pnworker::messages::KEYCODE_FAIL,
            vec![reason.to_string()],
        ),
    )
    .await;
    db.archive_job(job.job_id).await.ok();
    cleanup_job(
        &job.directory,
        &PathBuf::from("DB")
            .join("saved_data")
            .join(job.job_id.to_string()),
    )
    .await;
    KeycodeDispatch::Failed
}

async fn persist_keycode_waiting(db: &JobDb, job: &mut Job, keywords: &[String]) {
    let first_wait = job.worker != "key-wait";
    job.worker = "key-wait".to_string();
    db.update_worker(job.job_id, &job.worker).await.ok();
    let v = serde_json::json!({
        "type": "keycode",
        "waiting": keywords,
    });
    db.update_progress(job.job_id, &v.to_string()).await.ok();
    if first_wait {
        render(
            job,
            MessagePayload::Progress(
                crate::pnworker::messages::KEYCODE_WAIT,
                vec![keywords.join(", ")],
            ),
        )
        .await;
    }
}

async fn prepare_keep_job(job: &mut Job, kind: KeepKind) -> bool {
    let Some(mut keep) = job.keep.clone() else {
        return true;
    };
    // Already allocated, and not here. A leased keep is prepared on the coordinator before the job
    // leaves — the keyword pool is one namespace and one machine hands out of it — and the reserved
    // record is the coordinator's too. Running any of this again would allocate a second keyword,
    // store the file under a name nothing looks for, and leave the name that was promised empty.
    if keep.output_keyword.is_some() {
        return true;
    }
    let prepared = match prepare_keep(&scope(job.server_id), kind, &keep).await {
        Ok(prepared) => prepared,
        Err(e) => {
            eprintln!("[Pandora] keep prepare failed for {}: {}", job.job_id, e);
            return false;
        }
    };
    keep.parent_keyword = Some(prepared.parent_keyword);
    keep.output_keyword = Some(prepared.output_keyword);
    if kind == KeepKind::Encode && keep.keyword.is_some() {
        job.preset = preset_without_intro(&job.preset);
    }
    job.keep = Some(keep);
    if let Some(keep) = &job.keep {
        if let Err(e) = reserve_output(
            &scope(job.server_id),
            kind,
            keep,
            if kind == KeepKind::Encode {
                Some(&job.preset)
            } else {
                None
            },
            job.job_id,
        )
        .await
        {
            eprintln!(
                "[Pandora] keep reservation failed for {}: {}",
                job.job_id, e
            );
            return false;
        }
    }
    true
}

async fn persist_keep_reserved(db: &JobDb, job: &Job) {
    let Some((parent, keyword)) = keep_keywords(job) else {
        return;
    };
    let v = serde_json::json!({
        "type": "keep",
        "keyword": keyword,
        "parent_keyword": parent,
        "ready": false,
    });
    db.update_progress(job.job_id, &v.to_string()).await.ok();
}

fn keep_keywords(job: &Job) -> Option<(String, String)> {
    let keep = job.keep.as_ref()?;
    Some((keep.parent_keyword.clone()?, keep.output_keyword.clone()?))
}

fn preset_without_intro(preset: &Preset) -> Preset {
    match preset {
        Preset::PseudoLossless(_) => Preset::PseudoLossless(Concat::NONE),
        Preset::Dummy(_) => Preset::Dummy(Concat::NONE),
        Preset::Standard(_) => Preset::Standard(Concat::NONE),
        Preset::VerySlow(_) => Preset::VerySlow(Concat::NONE),
        Preset::Gpu(_) => Preset::Gpu(Concat::NONE),
        Preset::Av1(_) => Preset::Av1(Concat::NONE),
        Preset::Hd720(_) => Preset::Hd720(Concat::NONE),
        Preset::Sd480(_) => Preset::Sd480(Concat::NONE),
        Preset::Named(name, _) => Preset::Named(name.clone(), Concat::NONE),
        Preset::Copy => Preset::Copy,
    }
}

async fn queue_backup_all_job(
    db: &JobDb,
    queue: &[Job],
    shrine: &mut TypedShrine<WorkerMsg>,
    job: &mut Job,
) -> bool {
    if let Err(reason) = prepare_queued_job(job, "dwl-pending", false).await {
        decline_job_setup(job, &reason).await;
        return true;
    }
    if !dispatch_or_kill(
        shrine,
        &Worker::Download,
        WorkerMsg::Download((
            job.directory.clone(),
            job.torrent.clone(),
            job.job_id,
            Vec::new(),
            true,
            None,
        )),
        job,
        db,
        true,
    )
    .await
    {
        return true;
    }
    if job.ready == Stage::Queued {
        job.ready = Stage::Downloading;
        job.frontend
            .set_presence(Presence::Downloading {
                idx: queue.len(),
                total: queue.len() + 1,
            })
            .await;
    }
    false
}

async fn queue_preview_job(
    db: &JobDb,
    queue: &[Job],
    shrine: &mut TypedShrine<WorkerMsg>,
    job: &mut Job,
) -> bool {
    if let Err(reason) = prepare_queued_job(job, "dwl-pending", true).await {
        decline_job_setup(job, &reason).await;
        return true;
    }
    queue_download_job(db, queue, shrine, job, Vec::new(), false).await
}

async fn queue_studio_job(
    _db: &JobDb,
    queue: &[Job],
    shrine: &mut TypedShrine<WorkerMsg>,
    job: &mut Job,
) -> bool {
    let Some(request) = job.studio.clone() else {
        decline_job_setup(job, "missing Studio render manifest").await;
        return true;
    };
    if !request.manifest.exists() {
        decline_job_setup(job, "Studio render manifest is missing").await;
        return true;
    }
    if prepare_queued_job(job, "enc-main", false).await.is_err() {
        decline_job_setup(job, "could not prepare the Studio work directory").await;
        return true;
    }
    if !dispatch_or_kill(
        shrine,
        &Worker::Encode,
        WorkerMsg::Studio((job.directory.clone(), request.manifest, job.job_id)),
        job,
        _db,
        false,
    ).await {
        return true;
    }
    job.ready = Stage::Encoding;
    job.encode_dispatched = true;
    job.frontend.set_presence(Presence::Encoding { idx: queue.len(), total: queue.len() + 1 }).await;
    false
}

async fn queue_studio_preview_job(
    _db: &JobDb,
    queue: &[Job],
    shrine: &mut TypedShrine<WorkerMsg>,
    job: &mut Job,
) -> bool {
    let Some(request) = job.studio.clone() else {
        decline_job_setup(job, "missing Studio preview manifest").await;
        return true;
    };
    if !request.manifest.exists() {
        decline_job_setup(job, "Studio preview manifest is missing").await;
        return true;
    }
    if prepare_queued_job(job, "prw-pending", false).await.is_err() {
        decline_job_setup(job, "could not prepare the Studio preview directory").await;
        return true;
    }
    if !dispatch_or_kill(
        shrine,
        &Worker::Probe,
        WorkerMsg::StudioPreview((job.directory.clone(), request.manifest, job.job_id)),
        job,
        _db,
        false,
    ).await {
        return true;
    }
    job.ready = Stage::Encoding;
    job.frontend.set_presence(Presence::Encoding { idx: queue.len(), total: queue.len() + 1 }).await;
    false
}

async fn queue_download_job(
    db: &JobDb,
    queue: &[Job],
    shrine: &mut TypedShrine<WorkerMsg>,
    job: &mut Job,
    file_indices: Vec<u64>,
    preserve_all: bool,
) -> bool {
    // Both shortcuts below hand back a single `input.mkv`. A batch needs its own multi-file
    // download or no per-file completion ever fires and it produces nothing, so it always runs its
    // own transfer; a torrent genuinely locked elsewhere fails it visibly instead.
    let batch = job.batch.is_some();
    if !batch && use_cache_or_wait(db, job, queue).await {
        job.frontend
            .set_presence(Presence::Downloading {
                idx: queue.len(),
                total: queue.len() + 1,
            })
            .await;
    } else if !batch && wait_for_active_torrent_download(db, job, queue).await {
        job.frontend
            .set_presence(Presence::Downloading {
                idx: queue.len(),
                total: queue.len() + 1,
            })
            .await;
    } else if !dispatch_or_kill(
        shrine,
        &Worker::Download,
        WorkerMsg::Download((
            job.directory.clone(),
            job.torrent.clone(),
            job.job_id,
            file_indices,
            preserve_all,
            if !preserve_all && matches!(job.job_type, JobType::Encode | JobType::Pancode) {
                download_aot_for(&job.preset)
            } else {
                None
            },
        )),
        job,
        db,
        true,
    )
    .await
    {
        return true;
    }
    if job.ready == Stage::Queued {
        job.ready = Stage::Downloading;
        job.frontend
            .set_presence(Presence::Downloading {
                idx: queue.len(),
                total: queue.len() + 1,
            })
            .await;
    }
    false
}

fn active_torrent_download_source(job: &Job, queue: &[Job]) -> Option<PathBuf> {
    queue
        .iter()
        .find(|other| {
            let active_download = other.ready == Stage::Downloading && other.duplicate_source.is_none();
            let earlier_queued_wait = other.ready == Stage::Queued
                && other.worker == "dwl-pending"
                && (other.requested_at < job.requested_at
                    || (other.requested_at == job.requested_at && other.job_id < job.job_id));
            other.forward_parent.is_none()
                && other.batch.is_none()
                && other.job_id != job.job_id
                && (active_download || earlier_queued_wait)
                && jobs_share_source(job, other)
        })
        .map(|other| other.directory.join("contents").join("torrent"))
}

async fn wait_for_active_torrent_download(db: &JobDb, job: &mut Job, queue: &[Job]) -> bool {
    let Some(source) = active_torrent_download_source(job, queue) else {
        return false;
    };
    job.ready = Stage::Queued;
    job.worker = "dwl-pending".to_string();
    let v = serde_json::json!({ "type": "download", "waiting": "cache" });
    db.update_progress(job.job_id, &v.to_string()).await.ok();
    db.update_worker(job.job_id, &job.worker).await.ok();
    db.update_stage(job.job_id, job.ready).await.ok();
    render(
        job,
        MessagePayload::Progress(TORRENT_DUPLICATE_WAIT, vec![source.display().to_string()]),
    )
    .await;
    true
}

async fn handle_half_job(
    db: &JobDb,
    queue: &mut Vec<Job>,
    shrine: &mut TypedShrine<WorkerMsg>,
    halfjob: HalfJob,
    gitquery: &mut Option<HalfJob>,
) {
    match halfjob.job_type {
        JobType::Cancel => {
            // Reactions name a message, and the queue is keyed by the message that answered the
            // command. A batch episode that got a message of its own (no batch page configured) has
            // an internal id instead, so without the second lookup ❌ on it did nothing and 🔪
            // deleted the message while the encode carried on behind it.
            let target = queue
                .iter()
                .position(|i| halfjob.job_id == i.job_id)
                .or_else(|| {
                    queue.iter().position(|i| {
                        i.batch_parent.is_some() && i.frontend.message_id() == Some(halfjob.job_id)
                    })
                })
                .filter(|&pos| halfjob.may_cancel(queue[pos].author));
            if let Some(pos) = target {
                let target_id = queue[pos].job_id;
                // Cancelling the batch has to reach the episodes it already handed to the encoder;
                // they are ordinary jobs by then and nothing else would stop them.
                if queue[pos].batch.is_some() {
                    let parent_id = queue[pos].job_id;
                    let children: Vec<(u64, PathBuf, Option<String>, bool)> = queue
                        .iter()
                        .filter(|job| job.batch_parent == Some(parent_id))
                        .map(|job| {
                            (
                                job.job_id,
                                job.directory.clone(),
                                job.link_node.clone(),
                                job.link_waiting,
                            )
                        })
                        .collect();
                    for (child_id, directory, node, waiting) in children {
                        // A leased episode is executing on a node. The marker file below would
                        // land in this machine's unused copy of its work directory, where nothing
                        // ever reads it, so the cancel has to ride that node's next renew exactly
                        // as it does for a leased job cancelled on its own.
                        if let Some(node) = node {
                            if request_link_cancel(queue, child_id, &node) {
                                continue;
                            }
                        }
                        // An episode held for a node is the same problem read forwards: the marker
                        // is only ever read by the worker that runs the encode, and on an
                        // orchestrator no worker here ever will. Left alone it would be offered to
                        // a node minutes after the batch it belongs to was cancelled.
                        if waiting {
                            if let Some(child_pos) =
                                queue.iter().position(|job| job.job_id == child_id)
                            {
                                queue[child_pos].link_waiting = false;
                                finalize_cancelled_job(db, queue, child_pos).await;
                            }
                            continue;
                        }
                        File::create(directory.join("CANCEL")).await.ok();
                        // The marker only stops an episode some worker is running. One still
                        // waiting for its turn at the encoder (every episode after the first, as a
                        // rule) has no worker to read it, and the dispatcher skips a marked job, so
                        // without ending it here it would sit in the queue until the next restart.
                        if let Some(child_pos) = queue.iter().position(|job| job.job_id == child_id)
                        {
                            if cancel_disposition(&queue[child_pos]) == CancelDisposition::Immediate {
                                finalize_cancelled_job(db, queue, child_pos).await;
                            } else if queue[child_pos].cancel_requested_at.is_none() {
                                queue[child_pos].cancel_requested_at = Some(unix_now());
                            }
                        }
                    }
                }
                // Ending episodes above removed them from the queue, so the parent's index is
                // looked up again rather than trusted.
                let Some(pos) = queue.iter().position(|job| job.job_id == target_id) else {
                    return;
                };
                // A leased job is cancelled where it is running. The request rides the node's
                // next renew; the node then takes its own local cancel path and reports back, so
                // the job ends through exactly the same events as any other remote transition.
                if let Some(node) = queue[pos].link_node.clone() {
                    if request_link_cancel(queue, target_id, &node) {
                        return;
                    }
                    // The lease is already gone; fall through and end it here.
                }
                let disposition = cancel_disposition(&queue[pos]);
                if let Err(e) = File::create(queue[pos].directory.join("CANCEL")).await {
                    if disposition == CancelDisposition::CancelFile {
                        eprintln!(
                            "[Pandora] cancel marker could not be written; job {} will finish its current stage: {}",
                            queue[pos].job_id, e
                        );
                    } else {
                        eprintln!(
                            "[Pandora] cancel marker could not be written for job {}: {}",
                            queue[pos].job_id, e
                        );
                    }
                }
                if disposition == CancelDisposition::Immediate {
                    finalize_cancelled_job(db, queue, pos).await;
                } else if queue[pos].cancel_requested_at.is_none() {
                    queue[pos].cancel_requested_at = Some(unix_now());
                }
            }
        }
        JobType::Hearts => {
            let mut frontend = halfjob.frontend;
            let statuses = shrine.hearts();
            let all_alive = statuses.iter().all(|status| status.alive);
            let mut details = String::new();
            for status in statuses {
                let beat = if status.alive {
                    format!("✅ Last beat `{}s` ago", status.last_beat_secs)
                } else {
                    "❌ No heartbeat".to_string()
                };
                details.push_str(&format!(
                    "**{:?}** — {} • reboots `{}`\n",
                    status.worker, beat, status.reboot_count
                ));
            }
            let embed = CreateEmbed::new()
                .title("💗 Pandora shrine health")
                .description(details)
                .colour(if all_alive { serenity::all::Colour::DARK_GREEN } else { serenity::all::Colour::RED })
                .timestamp(serenity::model::Timestamp::now());
            frontend.set_embed(embed).await;
        }
        JobType::Workers => {
            let mut frontend = halfjob.frontend;
            frontend.set_embed(create_workers_embed(queue).await).await;
        }
        JobType::GitSync => {
            run_gitsync(halfjob.frontend, shrine, false).await;
        }
        JobType::GitForce => {
            run_gitsync(halfjob.frontend, shrine, true).await;
        }
        JobType::Restart => {
            run_restart(halfjob.frontend, shrine).await;
        }
        JobType::GitQuery => {
            let mut frontend = halfjob.frontend.clone();
            if gitquery.is_some() {
                frontend
                    .set_text("A git query is already waiting for encode jobs to finish.")
                    .await;
            } else if encode_jobs_active(queue) {
                frontend
                    .set_text("Git query armed. New encode jobs are disabled; git sync will run after current encode jobs finish.")
                    .await;
                *gitquery = Some(halfjob);
            } else {
                run_gitsync(halfjob.frontend, shrine, false).await;
            }
        }
        _ => {}
    }
}

// `force` is `/gitforce`: reset onto origin's tip rather than fast-forwarding towards it, and bump
// the build whether or not anything moved. Both halves exist for the same reason — a fast-forward
// cannot rescue a checkout that has diverged, and a build that only moves with HEAD cannot make a
// cluster restart onto a rebuild. Neither belongs in `/gitsync`, which is run constantly and must
// not discard local state or restart every node for nothing.
async fn run_gitsync(mut frontend: Frontend, shrine: &mut TypedShrine<WorkerMsg>, force: bool) {
    frontend.notify_recompiling();
    shrine.kill().await;
    let repo_path = env::var("PANDORA_GITSYNC_REPO").unwrap_or_else(|_| {
        std::env::current_dir()
            .unwrap()
            .to_str()
            .unwrap()
            .to_owned()
    });
    println!("{}", repo_path);
    // Captured before the checkout moves, so "did this sync actually change anything" is answered
    // by comparing commits rather than by trusting the pull to have said so.
    let previous = head_oid(&repo_path);
    let outcome = if force {
        // An empty target means origin's branch tip, which is the only thing `/gitforce` can mean
        // when it is invoked from Discord with nothing to name.
        git_reset(&repo_path, "")
    } else {
        git_pull(&repo_path)
    };
    // A failed pull still reports HEAD, so the reply always names the revision the bot restarts on.
    let (synced, status, report) = match outcome {
        Ok(report) => (
            true,
            "Kaynak kodlar git ile güncellendi.\nBot yeniden başlatılıyor.",
            Some(report),
        ),
        Err(e) => {
            println!("{}", e);
            (
                false,
                "Git güncellemesi başarısız oldu.\nBot yine de yeniden başlatılıyor.",
                head_commit(&repo_path).map(SyncReport::at_head),
            )
        }
    };
    let mut lines = vec![status.to_string()];
    if let Some(report) = report {
        lines.extend(report.lines());
    }
    if synced {
        lines.extend(advance_release(&repo_path, previous.as_deref(), force).await);
    }
    // Even when HEAD did not move, an older Docker image may have been built without the
    // complete link package. Rebuild that image once so stock-x264 nodes can fetch it. A normal
    // no-op sync with an already published package does not need another image build.
    let current = head_oid(&repo_path).unwrap_or_default();
    let rebuild = synced && (force || previous.as_deref() != Some(current.as_str())
        || crate::pnworker::link::binaries::published(&current).is_none());
    frontend.set_text(&lines.join("\n")).await;
    preserve_work_logs().await;
    let _ = remove_dir_all(PathBuf::from("DB").join("work")).await;
    if rebuild {
        crate::lib::release::restart_into_new_build().await;
    }
    // No new release or package is needed: exit into the restart loop without asking a Docker
    // host to rebuild an image whose source and distributable binaries are already current.
    tokio::time::sleep(Duration::from_secs(1)).await;
    std::process::exit(0);
}

// `/restart`: everything `/gitsync` does to the running process, and nothing it does to the
// checkout. The shrine is killed, unfinished jobs' logs are kept and `DB/work` is cleared exactly
// as a sync would, and the exit is a plain 0 into `start.sh` / Docker's restart policy. No build
// bump and no rebuild request: the source did not move, so the nodes have nothing to update to
// and a Docker host has nothing to rebuild — the binary that comes back is the one that left.
//
// What it is for is picking up state that only startup reads: a native ffmpeg that `/build-ffmpeg`
// just installed, a preset file, an `env.pandora` edit — without paying for a pull that would
// otherwise be the only way to get there.
async fn run_restart(mut frontend: Frontend, shrine: &mut TypedShrine<WorkerMsg>) {
    frontend.notify_recompiling();
    shrine.kill().await;
    frontend.set_text("Aktif işler durduruldu.\nBot yeniden başlatılıyor.").await;
    preserve_work_logs().await;
    let _ = remove_dir_all(PathBuf::from("DB").join("work")).await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    std::process::exit(0);
}

// The build number, and the migrations that go with it.
//
// The number moves only when the checkout did, because it is what every node in the cluster resets
// and restarts on: bumping it for a sync that pulled nothing would drain and restart every machine
// to arrive back where they started. `/gitforce` is the deliberate exception, and it is a separate
// command precisely so that cost is asked for rather than paid by accident.
//
// Migrations run here — after the pull, before the exit — which is the only moment they can. The
// scripts are the newly pulled ones and the binary is still the old one, so a migration prepares
// the state that the build about to be compiled expects to find.
async fn advance_release(repo_path: &str, previous: Option<&str>, force: bool) -> Vec<String> {
    let current = head_oid(repo_path).unwrap_or_default();
    let moved = previous != Some(current.as_str());
    if !moved && !force {
        return Vec::new();
    }
    let record = crate::lib::release::bump(&current);
    if force {
        // Nodes reset rather than fast-forward onto this one. Recorded against the build so the
        // next ordinary sync stops matching it and the reset does not repeat forever.
        crate::pnworker::link::board::mark_forced_reset(record.build);
    }
    let mut lines = vec![format!(
        "Build `{}`{}.",
        record.build,
        if force { " — nodes will reset onto it" } else { "" }
    )];
    let run = crate::lib::migration::run_pending(std::path::Path::new(repo_path)).await;
    if let Some(summary) = run.summary() {
        lines.push(summary);
    }
    lines
}

// `/gitsync` clears DB/work so the restart does not inherit half-finished scratch directories, but a
// job's logs only reach DB/saved_data when it *archives*. Anything still running at sync time —
// which includes every job that was stuck, the exact case worth reading afterwards — lost its logs
// to that wipe. Move them out first; the scratch data still goes.
async fn preserve_work_logs() {
    let saved = preserve_logs_from(
        &PathBuf::from("DB").join("work"),
        &PathBuf::from("DB").join("saved_data"),
    )
    .await;
    if !saved.is_empty() {
        // These are the jobs the wipe on the next line is about to break. Each one dies moments
        // later with its scratch gone — "No such file or directory" from a tool that was healthy a
        // second earlier — and nothing else on either side names the connection. Print the ids so a
        // failed encode can be traced back to the deploy that caused it.
        println!(
            "[Pandora] gitsync is clearing DB/work under {} unfinished job(s): {}",
            saved.len(),
            saved.iter().map(u64::to_string).collect::<Vec<String>>().join(", ")
        );
    }
}

// Returns the ids whose logs it kept — which is also the list of jobs the caller's wipe is about
// to pull the ground out from under.
async fn preserve_logs_from(work: &std::path::Path, saved_data: &std::path::Path) -> Vec<u64> {
    let Ok(mut entries) = tokio::fs::read_dir(work).await else {
        return Vec::new();
    };
    let mut saved = Vec::new();
    while let Ok(Some(entry)) = entries.next_entry().await {
        let source = entry.path().join("log");
        if !source.is_dir() {
            continue;
        }
        // Job directories are named by job id; batch-pending and other scratch dirs are not, and
        // have no logs to keep anyway.
        let Some(job_id) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<u64>().ok())
        else {
            continue;
        };
        let dest = saved_data.join(job_id.to_string());
        if create_dir_all(&dest).await.is_err() {
            continue;
        }
        let dest = dest.join("log");
        // An archived job already moved its logs there; never overwrite the finished copy.
        if dest.exists() {
            continue;
        }
        if rename(&source, &dest).await.is_ok() {
            saved.push(job_id);
        }
    }
    saved.sort_unstable();
    saved
}

#[derive(Copy, Clone, Debug, PartialEq)]
enum CancelDisposition {
    Immediate,
    CancelFile,
}

async fn create_workers_embed(queue: &[Job]) -> CreateEmbed {
    let download = download_worker_slots().await;
    let probe = probe_worker_slots().await;
    let upload = upload_worker_slots().await;
    let views = queue
        .iter()
        .map(|job| WorkerJobView {
            worker: job.worker.clone(),
            active: worker_active_stage(job.ready),
            waiting: worker_waiting(&job.worker),
            job_id: job.job_id,
            organisation: job_organisation(job),
            type_label: job_type_label(job.job_type),
            stage_label: stage_label(job.ready),
        })
        .collect::<Vec<_>>();
    let model = build_workers_model(&views, download, probe, upload);
    let (download_column, core_column, upload_column) = render_workers_columns(&model);
    let mut embed = CreateEmbed::new()
        .title("Pandora workers")
        .description(format!("{} active queue item(s)", model.queue_len))
        .field("download", download_column, true)
        .field("core", core_column, true)
        .field("upload", upload_column, true);
    if !model.active.is_empty() {
        embed = embed.field("active", render_detail_lines(&model.active), false);
    }
    if !model.waiting.is_empty() {
        embed = embed.field("waiting", render_detail_lines(&model.waiting), false);
    }
    embed
}

fn job_organisation(job: &Job) -> String {
    if let Some(name) = job
        .smartcode_drive_name
        .as_ref()
        .map(|name| name.organisation.trim())
        .filter(|name| !name.is_empty())
    {
        return name.to_string();
    }
    if let Some(org) = job
        .server_id
        .and_then(|server_id| organisation_from_channel_meta(server_id, job.channel_id))
    {
        return org;
    }
    "anonymous".to_string()
}

fn organisation_from_channel_meta(server_id: u64, channel_id: u64) -> Option<String> {
    let path = PathBuf::from("DB")
        .join("config")
        .join(server_id.to_string())
        .join(channel_id.to_string())
        .join("meta.toml");
    let raw = std::fs::read_to_string(path).ok()?;
    let val = toml::from_str::<toml::Value>(&raw).ok()?;
    let repo_url = val.get("repo_url")?.as_str()?.trim();
    organisation_from_repo_url(repo_url)
}

fn organisation_from_repo_url(repo_url: &str) -> Option<String> {
    let repo_url = repo_url.trim();
    if repo_url.is_empty() {
        return None;
    }
    if let Ok(url) = reqwest::Url::parse(repo_url) {
        return url
            .path_segments()
            .and_then(|mut segments| segments.next())
            .map(str::trim)
            .filter(|org| !org.is_empty())
            .map(|org| org.to_string());
    }
    repo_url
        .trim_end_matches('/')
        .rsplit_once('/')
        .and_then(|(left, _)| left.rsplit('/').next())
        .map(str::trim)
        .filter(|org| !org.is_empty())
        .map(|org| org.to_string())
}

fn worker_active_stage(stage: Stage) -> bool {
    matches!(
        stage,
        Stage::Probing | Stage::Downloading | Stage::Encoding | Stage::Uploading
    )
}

fn job_type_label(job_type: JobType) -> &'static str {
    match job_type {
        JobType::Encode => "encode",
        JobType::Cancel => "cancel",
        JobType::Hearts => "hearts",
        JobType::Workers => "workers",
        JobType::GitSync => "gitsync",
        JobType::Probe => "probe",
        JobType::Pancode => "pancode",
        JobType::Backup => "backup",
        JobType::Distribute => "distribute",
        JobType::BackupAll => "backupall",
        JobType::Keycode => "keycode",
        JobType::GitQuery => "gitquery",
        JobType::Preview => "preview",
        JobType::Studio => "studio",
        JobType::StudioPreview => "studio-preview",
        JobType::Batch => "batch",
        JobType::Subs => "subs",
        JobType::SubsMedia => "subs-media",
        JobType::Caramel => "caramel",
        JobType::GitForce => "gitforce",
        JobType::Restart => "restart",
    }
}

fn stage_label(stage: Stage) -> &'static str {
    match stage {
        Stage::Queued => "queued",
        Stage::Probing => "probing",
        Stage::Probed => "probed",
        Stage::Downloading => "downloading",
        Stage::Downloaded => "downloaded",
        Stage::Encoding => "encoding",
        Stage::Encoded => "encoded",
        Stage::Uploading => "uploading",
        Stage::Uploaded => "uploaded",
        Stage::Failed => "failed",
        Stage::Declined => "declined",
        Stage::Cancelled => "cancelled",
    }
}

async fn persist_smartcode_drive_upload(job: &Job, payload: &MessagePayload, stage: Option<Stage>) {
    if stage != Some(Stage::Uploaded) || job.smartcode_drive_name.is_none() {
        return;
    }
    let Some(server_id) = job.server_id else {
        return;
    };
    let MessagePayload::Progress(id, args) = payload else {
        return;
    };
    if *id != UPLOAD_PROG && *id != UPLOAD_DONE && *id != crate::pnworker::messages::UPLOAD_BACKUP_PROG {
        return;
    }
    let Some(name) = job.smartcode_drive_name.as_ref() else {
        return;
    };
    let Some(file_id) = args.get(5).map(|s| s.trim()).filter(|s| !s.is_empty()) else {
        return;
    };
    let Some(folder_id) = args.get(6).map(|s| s.trim()).filter(|s| !s.is_empty()) else {
        return;
    };
    let profile = args.get(7).cloned().unwrap_or_default();
    let delete_token = args.get(8).cloned().unwrap_or_default();
    let root = args.get(9).map(|value| value.trim()).unwrap_or_default();
    if !profile.starts_with("guild:") || root != "smartcode" {
        return;
    }
    let url = args.first().cloned().unwrap_or_default();
    let upload = SmartcodeDriveUpload {
        job_id: job.job_id,
        file_id: file_id.to_string(),
        folder_id: folder_id.to_string(),
        profile,
        delete_token,
        url,
    };
    if let Err(e) = replace_smartcode_upload(server_id, job.channel_id, name.episode, upload).await {
        eprintln!(
            "[smartcode-drive] failed to replace Drive upload for server={} channel={} episode={}: {}",
            server_id, job.channel_id, name.episode, e
        );
    }
}

fn cancel_disposition(job: &Job) -> CancelDisposition {
    if job.forward_parent.is_some() {
        return CancelDisposition::Immediate;
    }
    if job.encode_dispatched {
        return CancelDisposition::CancelFile;
    }
    if job.duplicate_source.is_some() || job.worker == "key-wait" {
        return CancelDisposition::Immediate;
    }
    // `dwl-pending` names two different things. At `Queued` the job is held here and nothing has
    // it, so ending it now is right. At `Downloading` it has already been sent to the downloader,
    // which may be holding it in its own backlog until a slot frees: deleting the work directory
    // then deletes the marker too, and the downloader later finds no cancel, recreates the
    // directory and fetches the whole source for a job nobody is tracking any more.
    if job.worker == "dwl-pending" && job.ready == Stage::Queued {
        return CancelDisposition::Immediate;
    }
    match job.ready {
        Stage::Queued | Stage::Downloaded | Stage::Probed | Stage::Encoded => {
            CancelDisposition::Immediate
        }
        Stage::Probing | Stage::Downloading | Stage::Encoding | Stage::Uploading => {
            CancelDisposition::CancelFile
        }
        Stage::Uploaded | Stage::Failed | Stage::Declined | Stage::Cancelled => {
            CancelDisposition::Immediate
        }
    }
}

async fn finalize_cancelled_job(db: &JobDb, queue: &mut Vec<Job>, pos: usize) {
    let job_id = queue[pos].job_id;
    let previous_ready = queue[pos].ready;
    let payload = MessagePayload::Static(crate::pnworker::messages::JOB_CANCELLED);
    queue[pos].ready = Stage::Cancelled;
    db.update_stage(job_id, Stage::Cancelled).await.ok();
    if past_downloaded(previous_ready) {
        cache_encode_input(&queue[pos]).await;
    }
    if let Some(keep) = &queue[pos].keep {
        mark_output_failed(&scope(queue[pos].server_id), keep).await.ok();
    }
    render(&mut queue[pos], payload.clone()).await;
    let parent_worker = queue[pos].worker.clone();
    sync_forwarded_jobs(db, queue, job_id, Some(Stage::Cancelled), &payload, &parent_worker).await;
    let Some(pos) = queue.iter().position(|job| job.job_id == job_id) else {
        return;
    };
    // A worker-reported cancel counts against its batch through `do_worker_message_things`; one
    // ended here has to be counted too, or a batch with one episode cancelled never completes.
    if let Some(parent_id) = queue[pos].batch_parent {
        update_batch_parent(db, queue, parent_id, job_id, Stage::Cancelled).await;
    }
    let directory = queue[pos].directory.clone();
    let frontend = queue[pos].frontend.clone();
    db.archive_job(job_id).await.ok();
    cleanup_job(
        &directory,
        &PathBuf::from("DB").join("saved_data").join(job_id.to_string()),
    )
    .await;
    queue.remove(pos);
    frontend.set_presence(presence_from_queue(queue)).await;
}

// Everything a Pandora Mini node has said since the last pass, plus the leases it has stopped
// saying anything about. Remote jobs progress only through here: they are skipped by every local
// dispatch, so this function is the whole of their lifecycle on this machine.
async fn do_link_things(db: &JobDb, queue: &mut Vec<Job>, shrine: &mut TypedShrine<WorkerMsg>) {
    use crate::pnworker::link::board::{self, LinkEvent};
    use crate::pnworker::link::spec::LinkOutcome;

    let settings = board::settings();
    let mut events = board::drain_events();
    // A node that has gone quiet takes the same path out as one that reported failure, so that
    // losing a machine and a machine losing a job are one code path and not two.
    for lease in board::expire_leases(settings.lease_timeout_secs) {
        if lease.was_running {
            eprintln!(
                "[link] {} | job {} lease expired; taking it back",
                lease.node, lease.job_id
            );
        } else {
            // Nothing was attempted, so this costs the job no attempt — the same reasoning a
            // decline is given. What it does cost the node is one of its missed pickups, and
            // `expire_leases` has already drained it if it has run out of those.
            eprintln!(
                "[link] {} | job {} was never collected; offering it elsewhere",
                lease.node, lease.job_id
            );
        }
        events.push(LinkEvent::Lost {
            job_id: lease.job_id,
            node: lease.node,
            was_running: lease.was_running,
        });
    }

    for event in events {
        match event {
            LinkEvent::Reports {
                job_id,
                node,
                worker,
                reports,
            } => {
                apply_link_reports(db, queue, job_id, &node, &worker, reports).await;
            }
            LinkEvent::Finished {
                job_id,
                node,
                outcome,
                reason,
                reports,
                warnings,
            } => {
                if let Some(pos) = link_job_position(queue, job_id, &node) {
                    queue[pos].encode_warnings.extend(warnings);
                }
                apply_link_reports(db, queue, job_id, &node, "", reports).await;
                match outcome {
                    // A node that cannot run this job at all — a preset it does not have, an asset
                    // it cannot resolve. Nothing was attempted, so it costs no retry.
                    LinkOutcome::Declined => {
                        eprintln!(
                            "[link] {node} | job {job_id} declined ({}); {}",
                            reason.unwrap_or_else(|| "no reason given".to_string()),
                            if crate::pnworker::link::coordinator::is_orchestrator() {
                                "offering it to another node"
                            } else {
                                "running it here"
                            }
                        );
                        // Remembered so the same node is not handed the same job again on the next
                        // pass. On a coordinator that encodes, the job goes local and nothing ever
                        // reads this; on an orchestrator it is what stops a two-machine loop.
                        if let Some(pos) = link_job_position(queue, job_id, &node) {
                            if !queue[pos].link_avoid_nodes.contains(&node) {
                                queue[pos].link_avoid_nodes.push(node.clone());
                            }
                            queue[pos].link_avoid_since = Some(Instant::now());
                        }
                        requeue_link_job(db, queue, shrine, job_id, false).await;
                    }
                    // The node encoded and handed its output back. This is not a terminal state:
                    // the job resumes here at `Encoded` and takes the ordinary local upload path,
                    // which is what puts an HLS release on the one hostname that is public.
                    LinkOutcome::Returned => {
                        resume_returned_job(db, queue, job_id, &node).await;
                    }
                    // The probe answered. The job stays in the queue at `Probed` exactly as a
                    // local probe would, waiting for a file to be selected and archived by the
                    // probe timeout; only the lease is over.
                    LinkOutcome::Probed => {
                        release_probed_job(db, queue, job_id, &node).await;
                    }
                    _ => {
                        // Uploaded, Failed and Cancelled all arrive as reports carrying their own
                        // terminal stage, which `apply_link_reports` has already settled. Anything
                        // still in the queue reported no terminal payload, and is finished here so
                        // a job cannot outlive its lease.
                        settle_link_terminal(db, queue, job_id, &node, outcome, reason).await;
                    }
                }
            }
            LinkEvent::Lost { job_id, node, was_running } => {
                // The node that just lost this job is stepped over while another one is free, for
                // the same reason a node that declined it is: on an orchestrator the alternative
                // is handing it straight back to the machine that is currently down, spending the
                // job's second and last attempt on it, and failing a job the rest of the cluster
                // could have run. The exclusion is forgiven on a timer.
                if let Some(pos) = link_job_position(queue, job_id, &node) {
                    if !queue[pos].link_avoid_nodes.contains(&node) {
                        queue[pos].link_avoid_nodes.push(node.clone());
                    }
                    queue[pos].link_avoid_since = Some(Instant::now());
                }
                requeue_link_job(db, queue, shrine, job_id, was_running).await;
            }
        }
    }
}

// The `.torrent` this machine can hand to a node with a job, if it has one.
//
// A batch child never has its own: its input is one index of the parent's download, and the
// metainfo lives in the parent's work directory when the source arrived as an uploaded file rather
// than a link. Reading it off the child would answer "no source" for exactly the episodes that do
// have one.
async fn link_source_file(queue: &[Job], pos: usize) -> Option<Vec<u8>> {
    let holder = match queue[pos].batch_parent {
        Some(parent_id) => queue.iter().find(|job| job.job_id == parent_id)?,
        None => &queue[pos],
    };
    read_job_torrent_file(holder).await.filter(|bytes| !bytes.is_empty())
}

// The probe a leased batch child has to name. It belongs to the parent — a child carries none of
// its own, so the first one to finish cannot archive the probe out from under its siblings.
fn batch_probe_id(queue: &[Job], pos: usize) -> Option<u64> {
    let parent_id = queue[pos].batch_parent?;
    queue
        .iter()
        .find(|job| job.job_id == parent_id)?
        .batch
        .as_ref()
        .map(|batch| batch.probe_job_id)
}

// What a waiting job says while it waits. It is rendered on the transitions worth a message edit —
// when the job starts waiting and when the reason changes — and not on the pass that merely finds
// the same cluster still full, because a job embed rewritten twenty times a second is a job embed
// nobody can read.
async fn render_link_waiting(job: &mut Job) {
    let reason = job
        .link_wait_reason
        .clone()
        .unwrap_or_else(|| "no node is free".to_string());
    render(
        job,
        MessagePayload::Progress(crate::pnworker::messages::LINK_WAITING, vec![reason]),
    )
    .await;
}

// How long a node this job was turned away from stays stepped over. Long enough that a node in the
// state that turned it away — an asset corpus it could not sync, a preset file nobody copied over,
// a reboot it was in the middle of — is not asked again while it is still in it, and short enough
// that a node an operator has just fixed is back in rotation without anybody restarting anything.
const LINK_AVOID_FORGIVENESS: Duration = Duration::from_secs(5 * 60);

// The jobs a boot could help: the ones held for a node right now. A job that ran here, or that is
// on a node already, is not demand — and neither is a node that went offline with nothing waiting
// for it, which is the whole reason this reads the queue rather than the roster.
//
// On a coordinator that encodes this is always empty, because such a job runs locally instead of
// waiting. That is deliberate: the local fallback stays exactly as it was, and boot profiles change
// what happens only where a job would otherwise sit.
fn publish_boot_demand(queue: &[Job]) {
    use crate::pnworker::boot::manager::Demand;

    let demand = queue
        .iter()
        .filter(|job| job.link_waiting && job.link_node.is_none() && job.ready == Stage::Queued)
        .map(|job| Demand {
            job_id: job.job_id,
            preset: crate::pnworker::link::spec::preset_name(&job.preset),
        })
        .collect();
    crate::pnworker::boot::manager::publish_demand(demand);
}

// Jobs being held for a node, offered the moment one is free.
//
// A job reaches the pool only when it must not run here: on an orchestrator, which runs nothing, or
// because it is pinned to the machine holding the keep chain it continues. Either way this machine
// is not an answer, which is why `LinkOffload::Local` below is a failure rather than a fallback.
//
// This is the counterpart of the fallback an ordinary coordinator has for everything else: there,
// `choose_node` answering with a reason means the job runs here and the question is never asked
// again. Here the question is asked on every pass, which is why `pick_node` is a pure lookup over
// an in-memory roster and why the reason it gives is only rendered when it changes.
async fn do_link_waiting_things(db: &JobDb, queue: &mut Vec<Job>) {
    let waiting: Vec<u64> = queue
        .iter()
        // `Stage::Queued` is what a waiting job is; anything else means something else has already
        // taken it — a cancel finalising it, most of all — and offering it now would put a node on
        // a job that has ended.
        .filter(|job| job.link_waiting && job.link_node.is_none() && job.ready == Stage::Queued)
        .map(|job| job.job_id)
        .collect();
    for job_id in waiting {
        let Some(pos) = queue.iter().position(|job| job.job_id == job_id) else {
            continue;
        };
        // Nodes this job has already been turned away from are stepped over. The exclusion expires,
        // because everything that puts a node on that list — a corpus it could not sync, a reboot
        // it was in the middle of — is something that gets fixed, and a job that refused to go
        // back to a machine that is now healthy would be waiting for nothing.
        if !queue[pos].link_avoid_nodes.is_empty()
            && queue[pos]
                .link_avoid_since
                .is_some_and(|at| at.elapsed() >= LINK_AVOID_FORGIVENESS)
        {
            let cleared = std::mem::take(&mut queue[pos].link_avoid_nodes);
            queue[pos].link_avoid_since = None;
            println!(
                "[link] job {job_id} may be offered to {} again",
                cleared.join(", ")
            );
        }
        // Out of attempts. There is no local pipeline to fall back to, so it ends here rather than
        // touring a cluster that has already lost it twice — and it ends *said*, with the nodes it
        // was lost on, which is the whole difference between this and a job that never moves.
        if queue[pos].link_attempts >= crate::pnworker::link::coordinator::LINK_MAX_ATTEMPTS {
            fail_link_exhausted(db, queue, job_id).await;
            continue;
        }
        // Asked before anything is read, because the answer is usually "no node is free" and this
        // runs twenty times a second for as long as a job waits. `pick_node` is a lookup over an
        // in-memory roster; everything below it touches a disk.
        //
        // `true` is the optimistic answer to "could a source travel with it": the job was held
        // because it *is* leasable, and the real file is read once a node is actually waiting for
        // it. A batch child answers `true` legitimately — its parent holds the metainfo.
        match crate::pnworker::link::coordinator::choose_node(&queue[pos], true) {
            Err(reason) => {
                let reason = reason.describe();
                if queue[pos].link_wait_reason.as_deref() != Some(reason.as_str()) {
                    println!("[link] job {job_id} is waiting for a node: {reason}");
                    queue[pos].link_wait_reason = Some(reason);
                    render_link_waiting(&mut queue[pos]).await;
                }
                continue;
            }
            Ok(_) => {}
        }
        // A batch child holds neither half of its own source: the metainfo may be a file only the
        // parent has, and the probe that produced the file list belongs to the parent too. A child
        // whose parent has gone is failed rather than left waiting — nothing would ever report it.
        if queue[pos]
            .batch_parent
            .is_some_and(|parent| !queue.iter().any(|job| job.job_id == parent))
        {
            eprintln!("[link] job {job_id} lost the batch parent holding its source");
            fail_link_exhausted(db, queue, job_id).await;
            continue;
        }
        let source_extras = crate::pnworker::link::coordinator::LeaseSource {
            torrent_file: link_source_file(queue, pos).await,
            probe_job_id: batch_probe_id(queue, pos),
        };
        let mut job = queue.remove(pos);
        // Compared after the offer, so the embed is rewritten when the cluster's answer changes
        // and not on every one of the passes that find the same answer.
        let was = job.link_wait_reason.clone();
        let outcome = try_link_offload(db, &mut job, source_extras).await;
        match outcome {
            LinkOffload::Offered => {
                db.update_stage(job_id, job.ready).await.ok();
                queue.push(job);
            }
            // The job was held because it must not run here, and now it says it can. That can only
            // mean it stopped being leasable under us, and running it anyway is the one thing the
            // hold existed to prevent — an orchestrator encoding, or a keep chain splitting across
            // two machines. It is failed instead, where somebody can see it.
            LinkOffload::Local => {
                eprintln!(
                    "[link] job {job_id} can no longer be leased and must not run on this machine"
                );
                job.link_waiting = false;
                queue.push(job);
                fail_link_exhausted(db, queue, job_id).await;
            }
            LinkOffload::Waiting => {
                if job.link_wait_reason != was {
                    render_link_waiting(&mut job).await;
                }
                queue.push(job);
            }
            // Setup refused it outright and it is already finished; it must not go back in.
            LinkOffload::Declined => {
                if let Some(parent_id) = job.batch_parent {
                    update_batch_parent(db, queue, parent_id, job_id, job.ready).await;
                }
            }
        }
    }
}

// A job an orchestrator has lost on every node it was allowed to try. On a coordinator that
// encodes, this is where the job stops travelling and runs here; here there is nowhere else, so it
// ends as a failure that names the machines rather than as a queue entry that never moves.
async fn fail_link_exhausted(db: &JobDb, queue: &mut Vec<Job>, job_id: u64) {
    let Some(pos) = queue.iter().position(|job| job.job_id == job_id) else {
        return;
    };
    let attempts = queue[pos].link_attempts;
    let nodes = if queue[pos].link_avoid_nodes.is_empty() {
        "none reached it".to_string()
    } else {
        queue[pos].link_avoid_nodes.join(", ")
    };
    queue[pos].link_waiting = false;
    queue[pos].ready = Stage::Failed;
    db.update_stage(job_id, Stage::Failed).await.ok();
    let payload = MessagePayload::Progress(
        crate::pnworker::messages::LINK_NO_NODE_LEFT,
        vec![attempts.to_string(), nodes],
    );
    render(&mut queue[pos], payload).await;
    finish_link_job(db, queue, job_id).await;
}

// Asks the node holding this job to stop, and records that somebody did. The flag is what stops
// the watchdog from quietly restarting the work if the node never answers: a lease that expires is
// otherwise indistinguishable from one that was lost, and `requeue_link_job` would run to
// completion the very job that was asked to end.
fn request_link_cancel(queue: &mut [Job], job_id: u64, node: &str) -> bool {
    if !crate::pnworker::link::board::request_cancel(job_id) {
        return false;
    }
    if let Some(job) = queue.iter_mut().find(|job| job.job_id == job_id) {
        job.link_cancelled = true;
    }
    println!("[link] {node} | cancel requested for job {job_id}");
    true
}

// A node's payload, with any file it attaches pointed at this machine's copy.
//
// `/subs` and `/preview` end in a message carrying one file, and the payload names it by the path
// it had on whichever machine produced it. The node uploads the file and rewrites that argument to
// a bare name; this puts the name back together with the directory the file actually landed in. A
// path that survived the trip unrewritten — an upload that failed — is left alone, so the renderer
// reports a missing attachment rather than this silently inventing one.
fn link_payload_with_local_attachment(
    job_id: u64,
    wire: &crate::pnworker::link::spec::LinkPayload,
) -> Option<MessagePayload> {
    use crate::pnworker::link::spec::{attachment_arg, is_plain_name};

    let payload = wire.to_payload()?;
    let MessagePayload::Progress(id, mut args) = payload else {
        return Some(payload);
    };
    if let Some(index) = attachment_arg(id, &args) {
        if args.get(index).is_some_and(|name| is_plain_name(name)) {
            args[index] = crate::pnworker::util::job_work_dir(job_id)
                .join("work")
                .join(&args[index])
                .display()
                .to_string();
        }
    }
    Some(MessagePayload::Progress(id, args))
}

fn link_job_position(queue: &[Job], job_id: u64, node: &str) -> Option<usize> {
    queue
        .iter()
        .position(|job| job.job_id == job_id && job.link_node.as_deref() == Some(node))
}

// Replays a node's worker output through the same chokepoint a local job uses. Forwarding the
// payload itself rather than a summary is what makes this possible: `persist_side_effects` writes
// the progress JSON the web console reads, the Drive helpers keep their deletion capability, and
// `render` localises the message against the job's own language rather than the node's.
async fn apply_link_reports(
    db: &JobDb,
    queue: &mut Vec<Job>,
    job_id: u64,
    node: &str,
    worker: &str,
    reports: Vec<crate::pnworker::link::spec::LinkReport>,
) {
    use crate::pnworker::link::spec::stage_from_name;

    for report in reports {
        let Some(pos) = link_job_position(queue, job_id, node) else {
            return;
        };
        if let Some(metrics) = report.metrics {
            crate::pnworker::metrics::receive(job_id, metrics);
        }
        let Some(payload) = link_payload_with_local_attachment(job_id, &report.payload) else {
            eprintln!(
                "[link] {node} | job {job_id} sent message id {} this build cannot render",
                report.payload.id
            );
            continue;
        };
        let stage = report.stage.as_deref().and_then(stage_from_name);
        {
            let job = &mut queue[pos];
            if !worker.is_empty() {
                let label = crate::pnworker::link::coordinator::worker_label(node);
                if job.worker != label {
                    job.worker = label.clone();
                    db.update_worker(job_id, &label).await.ok();
                }
            }
            if let Some(stage) = stage {
                job.ready = stage;
                db.update_stage(job_id, stage).await.ok();
            }
            // The coordinator reserved this keyword and the node wrote the file. Recording where
            // it went is what makes the keyword usable: without it the reservation stays "not
            // ready" for ever and reads as a keep whose encode never finished, while the episode
            // sits on a node nobody can be told about.
            if let Some(keep) = job.keep.clone() {
                match stage {
                    Some(Stage::Uploaded) => {
                        if let Err(e) =
                            crate::pnworker::keep::mark_output_remote(&scope(job.server_id), &keep, node)
                                .await
                        {
                            eprintln!("[link] {node} | job {job_id} keep could not be recorded: {e}");
                        }
                    }
                    Some(Stage::Failed) | Some(Stage::Cancelled) | Some(Stage::Declined) => {
                        mark_output_failed(&scope(job.server_id), &keep).await.ok();
                    }
                    _ => {}
                }
            }
            if stage == Some(Stage::Uploaded) {
                if let Some(acix) = job.acix.clone() {
                    if let Some(drive) = drive_link_from_payload(&payload) {
                        if drive.starts_with("http") {
                            let pending = crate::pnworker::acix::AcixPending::new(acix, drive);
                            if let Ok(encoded) = serde_json::to_string(&pending) {
                                db.set_acix_pending(job_id, &encoded).await.ok();
                            }
                        }
                    }
                }
            }
            persist_side_effects(db, job_id, &payload, stage, &job.encode_warnings).await;
            if let Err(error) = persist_job_drive_upload(job, &payload, stage).await {
                eprintln!(
                    "[drive-delete] failed to retain deletion capability for job {}: {}",
                    job_id, error
                );
            }
            persist_smartcode_drive_upload(job, &payload, stage).await;
            render(job, payload).await;
        }
        let terminal = queue
            .get(pos)
            .map(|job| matches!(job.ready, Stage::Uploaded | Stage::Failed | Stage::Cancelled))
            .unwrap_or(false);
        if terminal {
            finish_link_job(db, queue, job_id).await;
            return;
        }
    }
}

// A node reported a terminal outcome without a payload that carried it — its result POST was
// retried after the reports had already been drained, or a build skew meant its final message
// could not be rendered here. The job still has to end, and it has to end as what the node said.
//
// The outcome is the node's own word and is believed. Collapsing everything but `Cancelled` into
// `Failed` here is what used to report a published episode as a failed encode, with its links
// nowhere: the release existed, and the only thing missing was the message announcing it.
async fn settle_link_terminal(
    db: &JobDb,
    queue: &mut Vec<Job>,
    job_id: u64,
    node: &str,
    outcome: crate::pnworker::link::spec::LinkOutcome,
    reason: Option<String>,
) {
    use crate::pnworker::link::spec::LinkOutcome;

    let Some(pos) = link_job_position(queue, job_id, node) else {
        return;
    };
    let worker = crate::pnworker::link::coordinator::worker_label(node);
    let (stage, payload) = match outcome {
        LinkOutcome::Cancelled => (
            Stage::Cancelled,
            MessagePayload::Static(crate::pnworker::messages::JOB_CANCELLED),
        ),
        // The node published it. The links travelled in the payload that did not arrive, and the
        // logs it shipped as it worked are where they can still be read.
        LinkOutcome::Uploaded => (
            Stage::Uploaded,
            MessagePayload::Progress(
                crate::pnworker::messages::LINK_RESULT_LOST,
                vec![worker],
            ),
        ),
        _ => (
            Stage::Failed,
            MessagePayload::Progress(
                crate::pnworker::messages::LINK_NODE_FAILED,
                vec![reason.unwrap_or_else(|| format!("node {node} reported no outcome"))],
            ),
        ),
    };
    queue[pos].ready = stage;
    db.update_stage(job_id, stage).await.ok();
    // The node's own final payload never arrived, so the branch in `apply_link_reports` that
    // records a keep did not run. A keyword left reserved and never resolved is one an operator
    // waits on for ever; a keyword recorded as held by a node that has just failed the job is
    // worse. Both cases here are "it did not land", so the reservation is released.
    if let Some(keep) = queue[pos].keep.clone() {
        if stage != Stage::Uploaded {
            mark_output_failed(&scope(queue[pos].server_id), &keep).await.ok();
        } else if let Err(e) =
            crate::pnworker::keep::mark_output_remote(&scope(queue[pos].server_id), &keep, node).await
        {
            eprintln!("[link] {node} | job {job_id} keep could not be recorded: {e}");
        }
    }
    render(&mut queue[pos], payload).await;
    finish_link_job(db, queue, job_id).await;
}

// A node has streamed its finished encode into this job's work directory. Clearing `link_node`
// hands the job back to the local pipeline, which picks it up at `Encoded` and dispatches the
// upload exactly as it would for something encoded here.
async fn resume_returned_job(db: &JobDb, queue: &mut Vec<Job>, job_id: u64, node: &str) {
    crate::pnworker::link::board::release(job_id);
    let Some(pos) = link_job_position(queue, job_id, node) else {
        return;
    };
    let output = queue[pos].directory.join("work").join("output.mp4");
    let delivered = tokio::fs::metadata(&output)
        .await
        .map(|meta| meta.is_file() && meta.len() > 0)
        .unwrap_or(false);
    if !delivered {
        // The node said it sent the output and there is nothing there. Requeueing would re-run the
        // whole encode on a machine that has just proved it cannot deliver, so this ends here.
        eprintln!("[link] {node} | job {job_id} reported a returned output that is not on disk");
        queue[pos].ready = Stage::Failed;
        db.update_stage(job_id, Stage::Failed).await.ok();
        let payload = MessagePayload::Progress(
            crate::pnworker::messages::ENCODE_FAIL,
            vec![format!("node {node} returned no output")],
        );
        render(&mut queue[pos], payload).await;
        finish_link_job(db, queue, job_id).await;
        return;
    }
    let job = &mut queue[pos];
    job.link_node = None;
    job.link_return_output = false;
    job.ready = Stage::Encoded;
    job.worker = "upl-pending".to_string();
    db.update_stage(job_id, Stage::Encoded).await.ok();
    db.update_worker(job_id, &job.worker).await.ok();
    println!("[link] {node} | job {job_id} output received; publishing here");
}

// Hands a finished probe back to the local queue without ending it. Clearing `link_node` is what
// lets `do_probe_timeout_things` own the rest of its life, and releasing the lease is what stops
// the watchdog from reclaiming a job that was never lost.
async fn release_probed_job(db: &JobDb, queue: &mut Vec<Job>, job_id: u64, node: &str) {
    crate::pnworker::link::board::release(job_id);
    let Some(pos) = link_job_position(queue, job_id, node) else {
        return;
    };
    // A successful probe must have delivered its file list before the lease ends. Without it,
    // marking the row Probed leaves the previous download percentage on screen and offers no file
    // to select (or promote to an encode). Do not report a green success for a lost final payload.
    let has_file_list = db.get_job(job_id).await.ok().flatten()
        .and_then(|row| row.progress)
        .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok())
        .is_some_and(|progress| {
            progress.get("type").and_then(|value| value.as_str()) == Some("probe")
                && progress.get("files").and_then(|files| files.as_array()).is_some_and(|files| !files.is_empty())
        });
    if !has_file_list {
        eprintln!("[link] {node} | job {job_id} reported a completed probe without its file list");
        queue[pos].ready = Stage::Failed;
        db.update_stage(job_id, Stage::Failed).await.ok();
        render(&mut queue[pos], MessagePayload::Static(crate::pnworker::messages::PROBE_FAIL)).await;
        finish_link_job(db, queue, job_id).await;
        return;
    }
    queue[pos].link_node = None;
    queue[pos].ready = Stage::Probed;
    db.update_stage(job_id, Stage::Probed).await.ok();
    println!("[link] {node} | job {job_id} probed; waiting on a file selection here");
}

async fn finish_link_job(db: &JobDb, queue: &mut Vec<Job>, job_id: u64) {
    crate::pnworker::link::board::release(job_id);
    let Some(pos) = queue.iter().position(|job| job.job_id == job_id) else {
        return;
    };
    let directory = queue[pos].directory.clone();
    let frontend = queue[pos].frontend.clone();
    let batch_parent = queue[pos].batch_parent;
    let final_stage = queue[pos].ready;
    // A batch child shares its parent's probe with every sibling, so it is never the one to end it.
    // A leased child carries that probe id precisely so it has somewhere to come back to if the
    // node loses it, which makes this filter the thing that keeps the siblings' torrent alive.
    let probe_job_id = queue[pos].probe_job_id.filter(|_| batch_parent.is_none());
    if let Some(probe_id) = probe_job_id {
        if let Some(probe_pos) = queue.iter().position(|job| job.job_id == probe_id) {
            let probe_directory = queue[probe_pos].directory.clone();
            cleanup_job(
                &probe_directory,
                &PathBuf::from("DB").join("saved_data").join(probe_id.to_string()),
            )
            .await;
            db.archive_job(probe_id).await.ok();
            queue.remove(probe_pos);
        }
    }
    db.archive_job(job_id).await.ok();
    cleanup_job(
        &directory,
        &PathBuf::from("DB").join("saved_data").join(job_id.to_string()),
    )
    .await;
    queue.retain(|job| job.job_id != job_id);
    // A leased episode reports through the link rather than through the worker channel, so this is
    // the one place its outcome reaches the batch it belongs to. Without it the parent counts a
    // child that finished perfectly as still running, and the batch never ends.
    if let Some(parent_id) = batch_parent {
        update_batch_parent(db, queue, parent_id, job_id, final_stage).await;
    }
    frontend.set_presence(presence_from_queue(queue)).await;
}

// A job whose node was lost, or which the node refused. It goes back through the ordinary local
// queue path — the source is a link and the subtitle is bytes, so nothing about a remote job is
// unreproducible, and requeueing is always cheaper than trying to recover it.
async fn requeue_link_job(
    db: &JobDb,
    queue: &mut Vec<Job>,
    shrine: &mut TypedShrine<WorkerMsg>,
    job_id: u64,
    spend_attempt: bool,
) {
    crate::pnworker::link::board::release(job_id);
    let Some(pos) = queue.iter().position(|job| job.job_id == job_id && job.link_node.is_some())
    else {
        return;
    };
    // `must_offload` asks about the job's shape, and a `.torrent` this machine can hand over is
    // part of that shape. It is read here, once, rather than inside the branch below, because the
    // job is about to be moved out of the queue.
    let has_source_file = crate::pnworker::link::coordinator::is_orchestrator()
        && link_source_file(queue, pos).await.is_some();
    // Somebody cancelled this while the node had it, and the node never came back to say so. The
    // lease expiring is not a reason to start the work again — it is the same request, still
    // outstanding, and requeueing would finish exactly what was asked to stop.
    if queue[pos].link_cancelled {
        queue[pos].ready = Stage::Cancelled;
        db.update_stage(job_id, Stage::Cancelled).await.ok();
        render(
            &mut queue[pos],
            MessagePayload::Static(crate::pnworker::messages::JOB_CANCELLED),
        )
        .await;
        println!("[link] job {job_id} was cancelled before its node came back; ending it here");
        finish_link_job(db, queue, job_id).await;
        return;
    }
    let mut job = queue.remove(pos);
    job.link_node = None;
    if spend_attempt {
        job.link_attempts = job.link_attempts.saturating_add(1);
    }
    job.ready = Stage::Queued;
    job.encode_dispatched = false;
    job.encode_dispatch_order = None;
    job.encode_dispatched_at = None;
    job.encode_last_frame_at = None;
    job.opportunistic_encode = false;
    // A retried probe answers again from scratch, so its selection window starts again with it.
    job.probed_at = None;
    db.update_stage(job_id, Stage::Queued).await.ok();
    // A coordinator that runs no encodes has nowhere to requeue *to*. The job goes back into the
    // waiting pool instead, which `do_link_waiting_things` owns on the very next pass — including
    // the decision to fail it if this was the attempt that spent its budget. Running it here
    // because a node lost it would be the one thing this mode exists to prevent, and it would
    // happen exactly when the cluster is already unhealthy.
    if crate::pnworker::link::coordinator::must_offload(&job, has_source_file) {
        println!(
            "[link] job {job_id} is waiting for another node (attempt {})",
            job.link_attempts
        );
        job.link_waiting = true;
        job.worker = LINK_WAITING_WORKER.to_string();
        db.update_worker(job_id, &job.worker).await.ok();
        queue.push(job);
        return;
    }
    println!("[link] job {job_id} requeued locally (attempt {})", job.link_attempts);
    job.link_waiting = false;
    job.link_wait_reason = None;
    let batch_parent = job.batch_parent;
    if !queue_new_job(db, queue, shrine, &mut job).await {
        queue.push(job);
        return;
    }
    // The local path refused it outright, so nothing else will ever report this episode. A batch
    // whose child vanished here would wait for it forever.
    if let Some(parent_id) = batch_parent {
        update_batch_parent(db, queue, parent_id, job_id, job.ready).await;
    }
}

// The file indices a finished listing offered. Read back from the job's stored progress because
// that is the one place both kinds of probe leave it: a local probe and one a node answered each
// go through `persist_side_effects`, and only the local one ever has the payload in hand here.
async fn listed_file_indices(db: &JobDb, job_id: u64) -> Option<Vec<u64>> {
    let row = db.get_job(job_id).await.ok()??;
    let value: serde_json::Value = serde_json::from_str(row.progress.as_deref()?).ok()?;
    if value.get("type").and_then(|kind| kind.as_str()) != Some("probe") {
        return None;
    }
    Some(
        value
            .get("files")?
            .as_array()?
            .iter()
            .filter_map(|file| file.get("index").and_then(|index| index.as_u64()))
            .collect(),
    )
}

// What the chosen file is called in the torrent — or the only file, when nothing had to be chosen.
// The listing is the one moment a coordinator that leases its downloads to a node ever sees the
// name, so it is taken from here as well as from the downloader.
async fn listed_file_name(db: &JobDb, job_id: u64, index: Option<u64>) -> Option<String> {
    let row = db.get_job(job_id).await.ok()??;
    let value: serde_json::Value = serde_json::from_str(row.progress.as_deref()?).ok()?;
    let files = value.get("files")?.as_array()?;
    let file = match index {
        Some(index) => files
            .iter()
            .find(|file| file.get("index").and_then(|i| i.as_u64()) == Some(index))?,
        None if files.len() == 1 => &files[0],
        None => return None,
    };
    file.get("name")
        .and_then(|name| name.as_str())
        .map(source_file_name)
        .filter(|name| !name.is_empty())
}

// Read the episode before admission replaces the listing's progress with encode progress.
async fn listed_file_episode(db: &JobDb, job_id: u64, index: u64) -> Option<String> {
    let row = db.get_job(job_id).await.ok()??;
    let progress: serde_json::Value = serde_json::from_str(row.progress.as_deref()?).ok()?;
    selected_file_episode(progress.get("files")?.as_array()?, index)
}

// A torrent lists its files by path; the name worth showing somebody is the last component.
pub fn source_file_name(path: &str) -> String {
    path.rsplit(['/', '\\']).next().unwrap_or(path).trim().to_string()
}

// An encode that listed its source first has its answer. One video means there was never a
// question, so the job carries on as the encode it was submitted as, downloading exactly what it
// would have without the listing. More than one leaves the list on screen and records what it
// offered, which is what `handle_pick` checks a number typed in chat against.
async fn do_pick_things(db: &JobDb, queue: &mut Vec<Job>, shrine: &mut TypedShrine<WorkerMsg>) {
    let listed: Vec<u64> = queue
        .iter()
        .filter(|job| {
            job.pick_then.is_some()
                && job.pick_files.is_none()
                && job.ready == Stage::Probed
                // A node's lease on the listing is released a moment after its report lands.
                && job.link_node.is_none()
        })
        .map(|job| job.job_id)
        .collect();
    for job_id in listed {
        let files = listed_file_indices(db, job_id).await.unwrap_or_default();
        if files.len() > 1 {
            if let Some(job) = queue.iter_mut().find(|job| job.job_id == job_id) {
                job.pick_files = Some(files);
            }
            continue;
        }
        // A listing that cannot be read back is treated as a single video too: the unselected
        // download is what this command always did, and it is a better answer than a prompt
        // offering nothing to choose from.
        promote_picked_job(db, queue, shrine, job_id, None).await;
    }
}

// A number typed in chat, matched against what is waiting. It selects only for the person who
// asked for the encode, only in the channel they asked in, and only when it is an index the
// listing actually offered — anything else is somebody typing a number, and is left alone. The
// newest waiting job wins, since that is the list the person is looking at.
async fn handle_pick(
    db: &JobDb,
    queue: &mut Vec<Job>,
    shrine: &mut TypedShrine<WorkerMsg>,
    request: PickRequest,
) -> bool {
    let Some(job_id) = pick_target(queue, &request) else {
        return false;
    };
    // Off the queue loop: a delete is a round trip to Discord, and nothing here waits on it.
    let answered = request.frontend.clone();
    tokio::spawn(async move { answered.delete().await });
    promote_picked_job(db, queue, shrine, job_id, Some(request.index)).await
}

fn pick_target(queue: &[Job], request: &PickRequest) -> Option<u64> {
    queue
        .iter()
        .rev()
        .find(|job| {
            job.author == request.author
                && job.channel_id == request.channel_id
                && job.ready == Stage::Probed
                && job.pick_then.is_some()
                && job
                    .pick_files
                    .as_ref()
                    .is_some_and(|files| files.contains(&request.index))
        })
        .map(|job| job.job_id)
}

// Turns the listing back into the job it was submitted as and admits it a second time, on the same
// message and under the same id. The work directory carries over, so a `.torrent` the listing
// fetched is the one the download selects against — the index means what the list said it meant.
async fn promote_picked_job(
    db: &JobDb,
    queue: &mut Vec<Job>,
    shrine: &mut TypedShrine<WorkerMsg>,
    job_id: u64,
    index: Option<u64>,
) -> bool {
    let Some(pos) = queue.iter().position(|job| job.job_id == job_id) else {
        return false;
    };
    let Some(job_type) = queue[pos].pick_then else {
        return false;
    };
    // Read before the job is re-admitted: admission rewrites the progress the list lives in.
    if let Some(name) = listed_file_name(db, job_id, index).await {
        db.set_source_name(job_id, &name).await.ok();
    }
    let episode = match index {
        Some(index) => listed_file_episode(db, job_id, index).await,
        None => None,
    };
    let mut job = queue.remove(pos);
    job.job_type = job_type;
    job.pick_then = None;
    job.pick_files = None;
    job.keep = job.pick_keep.take();
    job.probe_file_index = index;
    // Taken either way: a torrent with one video asked nothing, and dropping the sender is how
    // whoever is listening learns there is no answer to remember.
    let pick_answer = job.pick_answer.take();
    if let Some(index) = index {
        if let Some(pick_answer) = pick_answer {
            let _ = pick_answer.send(index);
        }
        job.display_link = Some(format!(
            "{} • file #{}{}",
            crate::lib::p2p::nyaaise::display_source_link(&job.torrent.get()),
            index,
            episode.map(|episode| format!(" • {}", episode)).unwrap_or_default()
        ));
    }
    job.ready = Stage::Queued;
    job.probed_at = None;
    admit_job(db, queue, shrine, job).await
}

// How long a file list stays on screen waiting for somebody to pick an episode out of it.
const PROBE_SELECTION_TIMEOUT: Duration = Duration::from_secs(180);

async fn do_probe_timeout_things(db: &JobDb, queue: &mut Vec<Job>) {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or(Duration::from_secs(0));
    // The window runs from when the file list appeared, not from when the job was submitted.
    // Measured from `requested_at`, a probe that took longer than the window to *answer* had its
    // answer deleted the instant it arrived — the message a person was waiting for, gone before
    // they could read it, with nothing anywhere saying why. That was always reachable behind a
    // long queue; on a coordinator that leases its probes it is ordinary, because the job spends
    // the wait held for a node.
    //
    // Stamped here rather than at each transition into `Probed`, because this pass already runs
    // twenty times a second and is the only thing that reads it: there is no second place to keep
    // in step.
    for job in queue.iter_mut() {
        if job.ready == Stage::Probed && job.probed_at.is_none() {
            job.probed_at = Some(now);
        }
    }
    let timed_out: Vec<u64> = queue
        .iter()
        .filter(|j| j.ready == Stage::Probed)
        .filter(|j| {
            now.saturating_sub(j.probed_at.unwrap_or(j.requested_at)) > PROBE_SELECTION_TIMEOUT
        })
        .map(|j| j.job_id)
        .collect();
    for id in timed_out {
        if let Some(pos) = queue.iter().position(|j| j.job_id == id) {
            let directory = queue[pos].directory.clone();
            let frontend = queue[pos].frontend.clone();

            // A bare probe's list is only a lookup — the API's, or a command's own listing, neither
            // of which has a message — and removing it is all its timeout ever meant.
            // An encode waiting on an index is a request somebody made: deleting that would leave
            // them with a command that ran and a channel with no trace of what became of it.
            if queue[pos].pick_then.is_some() {
                queue[pos].ready = Stage::Cancelled;
                db.update_stage(id, Stage::Cancelled).await.ok();
                render(
                    &mut queue[pos],
                    MessagePayload::Static(crate::pnworker::messages::PICK_TIMEOUT),
                )
                .await;
            } else {
                frontend.delete().await;
            }

            cleanup_job(
                &directory,
                &PathBuf::from("DB").join("saved_data").join(id.to_string()),
            )
            .await;
            db.archive_job(id).await.ok();
            queue.remove(pos);
            frontend.set_presence(presence_from_queue(queue)).await;
        }
    }
}

// A dispatched encode that has gone this long without a progress frame is not slow, it is wedged:
// the layer took the message and stopped talking. The heartbeat watchdog reboots such a layer and
// `reset_encode_dispatches_after_reboot` hands the job straight back to the new one, so on its own
// that pair retries a poisoned job forever — silently, with no terminal state and no message. This
// is the thing that turns one stuck job into a bot that looks frozen.
const ENCODE_STALL_TIMEOUT: Duration = Duration::from_secs(20 * 60);

// How long a tool gets to notice its job's `CANCEL` marker before it is killed. Every tool checks
// at least every few seconds while it is healthy, so a minute is only ever reached by one that is
// stuck — and a cancel nobody can make take effect is a job somebody has to restart Pandora to end.
const CANCEL_GRACE: Duration = Duration::from_secs(60);

// Whether a marker cancel has gone unanswered long enough to force. Leased jobs are excluded: their
// cancel is the node's to carry out, and it runs this same check on its own copy of the job.
fn cancel_overdue(job: &Job, now: Duration) -> bool {
    !job.cancel_escalated
        && job.link_node.is_none()
        && job
            .cancel_requested_at
            .is_some_and(|at| now.saturating_sub(at) >= CANCEL_GRACE)
}

// The second half of a cancel, for a tool that never read its marker. Killing it makes `run_tool`
// return `Cancel`, so the job still ends through its worker's ordinary cancelled report rather
// than being torn down here underneath a worker that may still be running.
fn do_cancel_deadline_things(queue: &mut [Job]) {
    let now = unix_now();
    for job in queue.iter_mut().filter(|job| cancel_overdue(job, now)) {
        job.cancel_escalated = true;
        let stopped = crate::pnworker::util::force_stop_job_tools(job.job_id);
        eprintln!(
            "[Pandora] job {} did not answer its cancel within {}s; force-stopped {} tool(s)",
            job.job_id,
            CANCEL_GRACE.as_secs(),
            stopped
        );
    }
}

fn encode_stalled(job: &Job, now: Duration) -> bool {
    if job.forward_parent.is_some()
        || !is_encode_job_type(job.job_type)
        || !job.encode_dispatched
        || !matches!(job.ready, Stage::Downloaded | Stage::Encoding)
    {
        return false;
    }
    // Before the first frame the dispatch itself is the clock; after it, every frame resets it.
    let last = job
        .encode_last_frame_at
        .or(job.encode_dispatched_at)
        .unwrap_or(job.requested_at);
    now.saturating_sub(last) > ENCODE_STALL_TIMEOUT
}

async fn do_encode_stall_things(
    db: &JobDb,
    queue: &mut Vec<Job>,
    shrine: &mut TypedShrine<WorkerMsg>,
) {
    let now = unix_now();
    let stalled: Vec<u64> = queue
        .iter()
        .filter(|job| encode_stalled(job, now))
        .map(|job| job.job_id)
        .collect();
    if stalled.is_empty() {
        return;
    }
    // The worker is what is stuck, not only this job, so restart it before anything else is
    // dispatched into the same silent task. `kill_on_drop` in `run_tool` takes its tool down with it.
    eprintln!("[Pandora] encode stall detected — rebooting the Encode layer");
    shrine.force_reboot(&Worker::Encode).await;
    let minutes = (ENCODE_STALL_TIMEOUT.as_secs() / 60).to_string();
    for job_id in stalled {
        let Some(pos) = queue.iter().position(|job| job.job_id == job_id) else {
            continue;
        };
        eprintln!(
            "[Pandora] job {} made no encode progress for {} minutes — failing it",
            job_id, minutes
        );
        let payload = MessagePayload::Progress(ENCODE_STALLED, vec![minutes.clone()]);
        queue[pos].ready = Stage::Failed;
        queue[pos].encode_dispatched = false;
        queue[pos].encode_dispatch_order = None;
        queue[pos].opportunistic_encode = false;
        db.update_stage(job_id, Stage::Failed).await.ok();
        if let Some(keep) = &queue[pos].keep {
            mark_output_failed(&scope(queue[pos].server_id), keep).await.ok();
        }
        persist_side_effects(
            db,
            job_id,
            &payload,
            Some(Stage::Failed),
            &queue[pos].encode_warnings,
        )
        .await;
        render(&mut queue[pos], payload.clone()).await;
        let parent_worker = forwarded_worker_for(&queue[pos].worker);
        sync_forwarded_jobs(db, queue, job_id, Some(Stage::Failed), &payload, &parent_worker).await;
        let Some(pos) = queue.iter().position(|job| job.job_id == job_id) else {
            continue;
        };
        let directory = queue[pos].directory.clone();
        let frontend = queue[pos].frontend.clone();
        if let Some(parent_id) = queue[pos].batch_parent {
            update_batch_parent(db, queue, parent_id, job_id, Stage::Failed).await;
        }
        db.archive_job(job_id).await.ok();
        cleanup_job(
            &directory,
            &PathBuf::from("DB")
                .join("saved_data")
                .join(job_id.to_string()),
        )
        .await;
        queue.retain(|job| job.job_id != job_id);
        frontend.set_presence(presence_from_queue(queue)).await;
    }
}

async fn do_worker_message_things(
    db: &JobDb,
    queue: &mut Vec<Job>,
    shrine: &mut TypedShrine<WorkerMsg>,
) -> bool {
    let Some((_, commdata)) = shrine.receive(100).await else {
        return false;
    };
    let mut finished_fe: Option<Frontend> = None;
    if let Some(pos) = queue.iter().position(|j| j.job_id == commdata.0) {
        if let MessagePayload::Progress(id, args) = &commdata.1 {
            if *id == WORKER_ASSIGN {
                if let Some(worker) = args.get(0) {
                    let job_id = queue[pos].job_id;
                    let worker = worker.clone();
                    queue[pos].worker = worker.clone();
                    db.update_worker(job_id, &worker).await.ok();
                    let forwarded_worker = forwarded_worker_for(&worker);
                    sync_forwarded_state(db, queue, job_id, None, Some(&forwarded_worker)).await;
                }
                return true;
            }
            if *id == ENCODE_WARNING {
                if let Some(warning) = args.get(0) {
                    let warning = warning.clone();
                    if !queue[pos].encode_warnings.iter().any(|w| w == &warning) {
                        queue[pos].encode_warnings.push(warning.clone());
                    }
                    let parent_id = queue[pos].job_id;
                    for child in queue
                        .iter_mut()
                        .filter(|j| j.forward_parent == Some(parent_id))
                    {
                        if !child.encode_warnings.iter().any(|w| w == &warning) {
                            child.encode_warnings.push(warning.clone());
                        }
                    }
                }
                return true;
            }
            if *id == ENCODE_PROG {
                queue[pos].encode_frame = args.get(1).and_then(|s| s.parse().ok());
                queue[pos].encode_total = args.get(2).and_then(|s| s.parse().ok());
                queue[pos].encode_fps = args.get(3).and_then(|s| s.parse().ok());
                queue[pos].encode_last_frame_at = Some(unix_now());
            }
            // Not frames of the encode, but the encode is moving: keep the stall clock from running.
            if *id == ENCODE_AUDIO_PROG || *id == ENCODE_MUX_PROG {
                queue[pos].encode_last_frame_at = Some(unix_now());
            }
            if *id == ENCODE_CONCAT_PROG {
                queue[pos].encode_frame = args.get(0).and_then(|s| s.parse().ok());
                queue[pos].encode_total = args.get(1).and_then(|s| s.parse().ok());
                queue[pos].encode_fps = args.get(2).and_then(|s| s.parse().ok());
                queue[pos].encode_last_frame_at = Some(unix_now());
            }
            if *id == TORRENT_FILE_DONE {
                let index = args.get(0).and_then(|value| value.parse::<u64>().ok());
                let relative = args.get(1).cloned().unwrap_or_default();
                if let Some(index) = index {
                    spawn_batch_child(db, queue, pos, index, &relative).await;
                }
                return true;
            }
            if *id == TORRENT_DUPLICATE_WAIT {
                if let Some(path) = args.get(0) {
                    queue[pos].duplicate_source = Some(duplicate_path_to_container(path));
                }
                let v = serde_json::json!({ "type": "download", "waiting": "cache" });
                db.update_progress(queue[pos].job_id, &v.to_string())
                    .await
                    .ok();
                let payload = commdata.1;
                render(&mut queue[pos], payload).await;
                return true;
            }
        }

        let payload = commdata.1.clone();
        let stage = commdata.2;
        let mut finished_job: Option<(u64, Option<u64>, PathBuf)> = None;
        let queue_total = queue.len();

        {
            let i = &mut queue[pos];
            if let Some(a) = stage {
                let previous_ready = i.ready;
                i.ready = a;
                db.update_stage(i.job_id, i.ready).await.ok();
                if a == Stage::Encoding {
                    i.frontend
                        .set_presence(Presence::Encoding {
                            idx: pos,
                            total: queue_total,
                        })
                        .await;
                } else {
                    i.encode_dispatched = false;
                    i.encode_dispatch_order = None;
                    i.opportunistic_encode = false;
                }
                if a == Stage::Uploaded && previous_ready != Stage::Uploaded {
                    i.frontend.ghost_ping(i.author).await;
                }
                if a == Stage::Encoded {
                    let source_key = crate::pnworker::cache::input_source_keys(i).into_iter().next().unwrap_or_default();
                    crate::pnworker::research::keep_for_verification(i.job_id, i.directory.clone(), source_key).await;
                }
                if a == Stage::Encoded
                    || (a == Stage::Downloaded && i.job_type == JobType::Preview)
                    || (a == Stage::Cancelled && past_downloaded(previous_ready))
                {
                    cache_encode_input(i).await;
                }
                if matches!(a, Stage::Failed | Stage::Cancelled) {
                    if let Some(keep) = &i.keep {
                        mark_output_failed(&scope(i.server_id), keep).await.ok();
                    }
                }
            }
            if stage == Some(Stage::Uploaded) {
                if let Some(acix) = i.acix.clone() {
                    if let Some(drive) = drive_link_from_payload(&payload) {
                        if drive.starts_with("http") {
                            let pending = crate::pnworker::acix::AcixPending::new(acix, drive);
                            if let Ok(j) = serde_json::to_string(&pending) {
                                db.set_acix_pending(i.job_id, &j).await.ok();
                            }
                        }
                    }
                }
            }
            persist_side_effects(db, i.job_id, &payload, stage, &i.encode_warnings).await;
            if let Err(error) = persist_job_drive_upload(i, &payload, stage).await {
                eprintln!(
                    "[drive-delete] failed to retain deletion capability for job {}: {}",
                    i.job_id, error
                );
            }
            persist_smartcode_drive_upload(i, &payload, stage).await;
            // PREVIEW_DONE attaches files from the work dir here; cleanup below must remain after render.
            render(i, payload.clone()).await;

            let finished = matches!(i.ready, Stage::Uploaded | Stage::Failed | Stage::Cancelled);
            if finished {
                finished_fe = Some(i.frontend.clone());
                // A batch child never ends its parent's probe: every sibling still needs the
                // `.torrent` it saved, and the first episode to finish would take it from them.
                let probe = i.probe_job_id.filter(|_| i.batch_parent.is_none());
                finished_job = Some((i.job_id, probe, i.directory.clone()));
            }
        }

        if let (Some(parent_id), Some(stage)) = (queue[pos].batch_parent, stage) {
            let child_id = queue[pos].job_id;
            update_batch_parent(db, queue, parent_id, child_id, stage).await;
        }

        let parent_worker = queue
            .iter()
            .find(|job| job.job_id == commdata.0)
            .map(|job| job.worker.clone())
            .unwrap_or_else(|| "enc-forward".to_string());
        sync_forwarded_jobs(db, queue, commdata.0, stage, &payload, &parent_worker).await;

        if let Some((job_id, probe_job_id, directory)) = finished_job {
            if let Some(probe_id) = probe_job_id {
                if let Some(probe_pos) = queue.iter().position(|j| j.job_id == probe_id) {
                    let probe = &queue[probe_pos];
                    cleanup_job(
                        &probe.directory.clone(),
                        &PathBuf::from("DB")
                            .join("saved_data")
                            .join(probe_id.to_string()),
                    )
                    .await;
                    db.archive_job(probe_id).await.ok();
                    queue.remove(probe_pos);
                }
            }
            db.archive_job(job_id).await.ok();
            // PREVIEW_DONE attachments are uploaded during render above before this removes the work dir.
            cleanup_job(
                &directory,
                &PathBuf::from("DB")
                    .join("saved_data")
                    .join(job_id.to_string()),
            )
            .await;
            queue.retain(|j| j.job_id != job_id);
        }
    }
    if let Some(fe) = finished_fe {
        fe.set_presence(presence_from_queue(queue)).await;
    }
    false
}

// One file of a batch has landed. It becomes an encode job right away rather than waiting for the
// rest of the torrent, which is the whole point of downloading the selection in one process.
async fn spawn_batch_child(
    db: &JobDb,
    queue: &mut Vec<Job>,
    pos: usize,
    file_index: u64,
    relative: &str,
) {
    let parent = queue[pos].clone();
    let Some(batch) = parent.batch.clone() else {
        return;
    };
    let Some(entry) = batch.entry_for(file_index).cloned() else {
        return;
    };
    if entry.job_id.is_some() {
        return;
    }
    // The batch was cancelled and its download is on the way down. pnp2p reads the marker every
    // 250 ms, and completions already in its pipe still arrive after that, so an episode built from
    // one of them would carry no marker of its own and be encoded and uploaded in full.
    if job_cancelled(&parent.directory) {
        return;
    }
    // A local child encodes the file the parent just downloaded, which is the one thing a
    // coordinator that runs no encodes cannot do. `do_batch_lease_things` claims every entry on an
    // orchestrator whether or not a node is free, so this only ever runs for an episode that is
    // already somebody's — and if it somehow is not, leaving it unclaimed here is right: the
    // leasing pass owns it, and building a child that can never be dispatched would hold the batch
    // open on a job nothing would ever move.
    if crate::pnworker::link::coordinator::is_orchestrator() {
        return;
    }
    let source = parent
        .directory
        .join("contents")
        .join("torrent")
        .join(relative);
    let Some(mut child) = build_batch_child(&parent, &entry, &source).await else {
        if let Some(batch) = queue[pos].batch.as_mut() {
            batch.failed += 1;
        }
        persist_batch_progress(db, &queue[pos]).await;
        render_batch_parent(&mut queue[pos]).await;
        return;
    };
    // With an output page the batch speaks through one message; without one, every episode needs
    // somewhere of its own to report.
    if !batch_page_available() {
        child.frontend = parent.frontend.spawn_child_message("...").await;
    }
    if let Err(e) = db.insert_job(&child).await {
        eprintln!("[Pandora Batch] child {} insert failed: {}", child.job_id, e);
        remove_dir_all(&child.directory).await.ok();
        if let Some(batch) = queue[pos].batch.as_mut() {
            batch.failed += 1;
        }
        persist_batch_progress(db, &queue[pos]).await;
        render_batch_parent(&mut queue[pos]).await;
        return;
    }
    let child_id = child.job_id;
    render(
        &mut child,
        MessagePayload::Progress(
            crate::pnworker::messages::BATCH_EPISODE,
            vec![parent.job_id.to_string(), entry.file_label.clone()],
        ),
    )
    .await;
    if let Some(batch) = queue[pos].batch.as_mut() {
        if let Some(entry) = batch
            .entries
            .iter_mut()
            .find(|entry| entry.file_index == file_index)
        {
            entry.job_id = Some(child_id);
        }
        batch.current = entry.file_label.clone();
    }
    persist_batch_progress(db, &queue[pos]).await;
    render_batch_parent(&mut queue[pos]).await;
    queue.push(child);
}

async fn render_batch_parent(job: &mut Job) {
    let Some(batch) = job.batch.clone() else {
        return;
    };
    let current = if batch.current.is_empty() {
        "-".to_string()
    } else {
        batch.current.clone()
    };
    render(
        job,
        MessagePayload::Progress(
            crate::pnworker::messages::BATCH_PROG,
            vec![
                (batch.finished + batch.failed).to_string(),
                batch.total().to_string(),
                current,
            ],
        ),
    )
    .await;
}

// A child's stage change is the parent's only progress signal, so the parent is re-rendered on the
// transitions worth a message edit rather than on every encode progress tick.
async fn update_batch_parent(
    db: &JobDb,
    queue: &mut Vec<Job>,
    parent_id: u64,
    child_id: u64,
    stage: Stage,
) {
    let Some(pos) = queue.iter().position(|job| job.job_id == parent_id) else {
        return;
    };
    let Some(batch) = queue[pos].batch.as_mut() else {
        return;
    };
    let label = batch.label_for_job(child_id);
    match stage {
        Stage::Uploaded => batch.finished += 1,
        Stage::Failed | Stage::Cancelled | Stage::Declined => batch.failed += 1,
        _ => {}
    }
    if !label.is_empty() && matches!(stage, Stage::Encoding | Stage::Uploading) {
        batch.current = label;
    }
    persist_batch_progress(db, &queue[pos]).await;
    render_batch_parent(&mut queue[pos]).await;
}

// Offers batch episodes to nodes, one file index at a time, for as long as the cluster has room.
//
// A child is offered *before* the parent has downloaded its file, which is the only moment leasing
// it is worth anything: after that the bytes are already here. The parent keeps its whole selection
// — `FileSelection` is turned into a piece bitmap when the session opens and there is no way to
// narrow a running download — so a leased episode is fetched twice, once by the node that encodes
// it and once by a parent that will not use it. That is the trade this makes: the coordinator's
// bandwidth for the cluster's encoders, on the reasoning that a batch is bounded by encoding rather
// than by the download it already had to do.
//
// Claiming `entry.job_id` is what keeps the two paths from both taking an episode: `spawn_batch_child`
// returns early on a claimed entry when the parent's own copy lands, and `settle_download` counts
// only unclaimed entries as never delivered.
async fn do_batch_lease_things(db: &JobDb, queue: &mut Vec<Job>) {
    if !crate::pnworker::link::board::settings().enabled {
        return;
    }
    let parents: Vec<u64> = queue
        .iter()
        .filter(|job| {
            job.batch
                .as_ref()
                .is_some_and(|batch| batch.entries.iter().any(|entry| entry.job_id.is_none()))
        })
        .map(|job| job.job_id)
        .collect();
    for parent_id in parents {
        loop {
            let Some(pos) = queue.iter().position(|job| job.job_id == parent_id) else {
                break;
            };
            let parent = queue[pos].clone();
            let Some(batch) = parent.batch.clone() else {
                break;
            };
            let Some(entry) = batch.entries.iter().find(|entry| entry.job_id.is_none()).cloned()
            else {
                break;
            };
            let mut child = crate::pnworker::batch::leased_batch_child(&parent, &entry);
            // Asked before anything is read or written, because the answer is usually "no node is
            // free" and that has to cost nothing: this runs twenty times a second for as long as a
            // batch has an unclaimed episode. Reading the metainfo first meant a parent whose
            // source arrived as a `.torrent` file re-read it off disk on every one of those passes.
            //
            // `true` here is the optimistic answer to "could a source travel with it": if there
            // turns out to be no file and the child has no link either, `try_link_offload` finds
            // that out below and keeps the episode local, which is where it was going anyway.
            //
            // An orchestrator does not stop at a full cluster. There is no local path for an
            // episode to fall back to, so every entry is claimed into a waiting child now and
            // offered as nodes free — which is also what keeps `settle_download` from counting a
            // still-unclaimed episode as one the torrent never delivered.
            let orchestrator = crate::pnworker::link::coordinator::is_orchestrator();
            if !orchestrator && crate::pnworker::link::coordinator::choose_node(&child, true).is_err()
            {
                break;
            }
            // The parent holds both halves a child cannot: the probe that produced the file list,
            // and the metainfo itself when it arrived as a file rather than a link.
            let source_extras = crate::pnworker::link::coordinator::LeaseSource {
                torrent_file: read_job_torrent_file(&parent).await,
                probe_job_id: Some(batch.probe_job_id),
            };
            let child_id = child.job_id;
            let outcome = try_link_offload(db, &mut child, source_extras).await;
            match outcome {
                LinkOffload::Offered | LinkOffload::Waiting => {
                    if let Err(e) = db.insert_job(&child).await {
                        eprintln!("[Pandora Batch] leased child {child_id} insert failed: {e}");
                        crate::pnworker::link::board::release(child_id);
                        remove_dir_all(&child.directory).await.ok();
                        break;
                    }
                    if matches!(outcome, LinkOffload::Waiting) {
                        render_link_waiting(&mut child).await;
                    }
                    let Some(pos) = queue.iter().position(|job| job.job_id == parent_id) else {
                        break;
                    };
                    if let Some(batch) = queue[pos].batch.as_mut() {
                        if let Some(claimed) = batch
                            .entries
                            .iter_mut()
                            .find(|candidate| candidate.file_index == entry.file_index)
                        {
                            claimed.job_id = Some(child_id);
                        }
                        batch.current = entry.file_label.clone();
                    }
                    persist_batch_progress(db, &queue[pos]).await;
                    render_batch_parent(&mut queue[pos]).await;
                    queue.push(child);
                }
                // Two ways an episode does not leave: setup refused it — an unusable subtitle,
                // which would refuse it locally too — or it has no source a node could fetch. Both
                // leave the entry unclaimed on an ordinary coordinator, on purpose: the parent's
                // own download still produces a child that reports the same thing where the batch
                // can see it.
                //
                // On an orchestrator there is no such child — `spawn_batch_child` never builds
                // one — so an unclaimed entry is one this loop meets again on the next pass,
                // refuses again, and `break`s on again, holding every later episode of the batch
                // behind it for as long as the batch lives. The refusal is claimed and counted
                // against the batch instead, which is exactly where the parent's own child would
                // have reported it, and the loop moves on to the next episode.
                LinkOffload::Declined | LinkOffload::Local => {
                    remove_dir_all(&child.directory).await.ok();
                    if !orchestrator {
                        break;
                    }
                    if matches!(outcome, LinkOffload::Local) {
                        eprintln!(
                            "[Pandora Batch] episode {} carries no source a node could fetch, and this coordinator runs no encodes",
                            entry.file_label
                        );
                    }
                    let Some(pos) = queue.iter().position(|job| job.job_id == parent_id) else {
                        break;
                    };
                    if let Some(batch) = queue[pos].batch.as_mut() {
                        if let Some(claimed) = batch
                            .entries
                            .iter_mut()
                            .find(|candidate| candidate.file_index == entry.file_index)
                        {
                            claimed.job_id = Some(child_id);
                        }
                    }
                    update_batch_parent(db, queue, parent_id, child_id, Stage::Declined).await;
                    continue;
                }
            }
        }
    }
}

// The parent outlives its download: it stays in the queue reporting the children until the last
// episode is terminal, then reports the batch as a whole.
async fn do_batch_parent_things(db: &JobDb, queue: &mut Vec<Job>) {
    let settled: Vec<u64> = queue
        .iter()
        .filter(|job| {
            job.ready == Stage::Downloaded
                && job
                    .batch
                    .as_ref()
                    .is_some_and(|batch| !batch.download_settled)
        })
        .map(|job| job.job_id)
        .collect();
    for job_id in settled {
        let Some(pos) = queue.iter().position(|job| job.job_id == job_id) else {
            continue;
        };
        if queue[pos]
            .batch
            .as_mut()
            .is_some_and(|batch| batch.settle_download())
        {
            persist_batch_progress(db, &queue[pos]).await;
        }
    }
    let complete: Vec<u64> = queue
        .iter()
        .filter(|job| {
            job.batch
                .as_ref()
                .is_some_and(|batch| batch.complete() && !batch.entries.is_empty())
                // A cancelled parent whose download is still stopping can see its last episodes
                // counted (they were cancelled with it); it ends as cancelled when the downloader
                // reports, not as a finished batch.
                && !job_cancelled(&job.directory)
                // `Queued` is a parent whose download was never dispatched: an orchestrator's,
                // which leases every episode instead of fetching them. A parent that merely has
                // not started downloading yet cannot reach here, because nothing has finished for
                // it and `complete()` is false while `finished + failed` is zero.
                && matches!(job.ready, Stage::Queued | Stage::Downloaded | Stage::Downloading)
        })
        .map(|job| job.job_id)
        .collect();
    for job_id in complete {
        let Some(pos) = queue.iter().position(|job| job.job_id == job_id) else {
            continue;
        };
        let Some(batch) = queue[pos].batch.clone() else {
            continue;
        };
        queue[pos].ready = Stage::Uploaded;
        queue[pos].worker = "que-main".to_string();
        db.update_stage(job_id, Stage::Uploaded).await.ok();
        db.update_worker(job_id, "que-main").await.ok();
        persist_batch_progress(db, &queue[pos]).await;
        render(
            &mut queue[pos],
            MessagePayload::Progress(
                crate::pnworker::messages::BATCH_DONE,
                vec![batch.finished.to_string(), batch.total().to_string()],
            ),
        )
        .await;
        let directory = queue[pos].directory.clone();
        let frontend = queue[pos].frontend.clone();
        db.archive_job(job_id).await.ok();
        cleanup_job(
            &directory,
            &PathBuf::from("DB").join("saved_data").join(job_id.to_string()),
        )
        .await;
        queue.retain(|job| job.job_id != job_id);
        frontend.set_presence(presence_from_queue(queue)).await;
    }
}

async fn requeue_duplicate_waiter(db: &JobDb, job: &mut Job) {
    job.duplicate_source = None;
    job.ready = Stage::Queued;
    job.worker = "dwl-pending".to_string();
    db.update_stage(job.job_id, Stage::Queued).await.ok();
    db.update_worker(job.job_id, &job.worker).await.ok();
}

async fn do_duplicate_waiting_things(db: &JobDb, queue: &mut Vec<Job>) {
    let duplicate_waiting: Vec<u64> = queue
        .iter()
        .filter(|j| {
            j.forward_parent.is_none()
                && j.ready == Stage::Downloading
                && j.duplicate_source.is_some()
        })
        .map(|j| j.job_id)
        .collect();
    for id in duplicate_waiting {
        if let Some(pos) = queue.iter().position(|j| j.job_id == id) {
            if use_cached_input(&mut queue[pos]).await {
                db.update_stage(queue[pos].job_id, Stage::Downloaded)
                    .await
                    .ok();
                render(
                    &mut queue[pos],
                    MessagePayload::Static(crate::pnworker::messages::TORRENT_DONE),
                )
                .await;
                continue;
            }
            let Some(source_dir) = queue[pos].duplicate_source.clone() else {
                continue;
            };
            if let Some(owner) = duplicate_source_owner(queue, &source_dir) {
                if owner.job_id != queue[pos].job_id && !jobs_share_input(&queue[pos], owner) {
                    if owner.ready == Stage::Downloading {
                        continue;
                    }
                    requeue_duplicate_waiter(db, &mut queue[pos]).await;
                    continue;
                }
            }
            if !duplicate_source_ready(queue, &source_dir) {
                if duplicate_source_orphaned(queue, &source_dir) {
                    eprintln!(
                        "[Pandora] duplicate source for {} vanished; requeueing for download",
                        id
                    );
                    // Duplicate waiters are only created for encode/pancode/backup downloads.
                    requeue_duplicate_waiter(db, &mut queue[pos]).await;
                }
                continue;
            }
            let source = duplicate_input_path(&source_dir);
            let target_dir = queue[pos].directory.join("contents").join("torrent");
            let target = target_dir.join("input.mkv");
            if let Err(e) = create_dir_all(&target_dir).await {
                eprintln!(
                    "[Pandora] duplicate cache target setup failed for {}: {}",
                    id, e
                );
                continue;
            }
            match tokio::fs::copy(&source, &target).await {
                Ok(bytes) => {
                    crate::pnworker::metrics::cache_hit(id, bytes);
                    queue[pos].duplicate_source = None;
                    queue[pos].ready = Stage::Downloaded;
                    db.update_stage(queue[pos].job_id, Stage::Downloaded)
                        .await
                        .ok();
                    let v =
                        serde_json::json!({ "type": "download", "percent": 100, "cached": true });
                    db.update_progress(queue[pos].job_id, &v.to_string())
                        .await
                        .ok();
                    render(
                        &mut queue[pos],
                        MessagePayload::Static(crate::pnworker::messages::TORRENT_DONE),
                    )
                    .await;
                }
                Err(e) => {
                    eprintln!("[Pandora] duplicate cache copy failed for {}: {}", id, e);
                }
            }
        }
    }
}

async fn do_queued_download_waiting_things(
    db: &JobDb,
    queue: &mut Vec<Job>,
    shrine: &mut TypedShrine<WorkerMsg>,
) {
    let waiting: Vec<u64> = queue
        .iter()
        .filter(|j| {
            j.forward_parent.is_none()
                && j.ready == Stage::Queued
                && j.worker == "dwl-pending"
                && matches!(
                    j.job_type,
                    JobType::Encode | JobType::Pancode | JobType::Backup | JobType::Distribute | JobType::Preview
                )
        })
        .map(|j| j.job_id)
        .collect();
    let mut dead = Vec::new();
    for id in waiting {
        let Some(pos) = queue.iter().position(|j| j.job_id == id) else {
            continue;
        };
        if active_torrent_download_source(&queue[pos], queue).is_some() {
            continue;
        }
        let snapshot = queue.clone();
        let file_index = queue[pos].probe_file_index;
        if queue_download_job(db, &snapshot, shrine, &mut queue[pos], file_index.into_iter().collect(), false).await {
            dead.push(id);
        }
    }
    queue.retain(|j| !dead.contains(&j.job_id));
}

async fn do_job_progression_things(
    db: &JobDb,
    queue: &mut Vec<Job>,
    shrine: &mut TypedShrine<WorkerMsg>,
    next_encode_dispatch_order: &mut u64,
    encodes_since_batch: &mut u64,
) {
    let qlen = queue.len();
    // A batch child holds the encoder alone, and only takes it once two ordinary encodes that were
    // ready to run have gone ahead of it.
    let mut batch_in_flight = queue.iter().any(|job| {
        job.batch_parent.is_some()
            && job.encode_dispatched
            && matches!(job.ready, Stage::Downloaded | Stage::Encoding)
    });
    let others_waiting = queue.iter().any(|job| {
        job.batch_parent.is_none()
            && job.batch.is_none()
            && job.forward_parent.is_none()
            && is_encode_job_type(job.job_type)
            && !job.encode_dispatched
            && (job.ready == Stage::Downloaded
                || (job.job_type == JobType::Keycode && job.ready == Stage::Queued))
    });
    let now = unix_now();
    // The jobs whose input has not arrived yet, by queue position. An encode further down the
    // queue that is ready now overtook every one of these, and runs gated rather than taking the
    // encoder away from them.
    let awaiting_input: Vec<usize> = queue
        .iter()
        .enumerate()
        .filter(|(_, job)| awaits_its_input(job))
        .map(|(idx, _)| idx)
        .collect();
    // An opportunistic encode this close to done is finished rather than stopped, so nothing is
    // dispatched to `enc-main` for the couple of minutes it has left.
    let hold_for_opportunistic = queue
        .iter()
        .any(|job| nearly_finished_encode(job, now));
    let mut dead: Vec<u64> = vec![];
    let mut cancelled: Vec<u64> = vec![];
    let mut forwarded_state_updates: Vec<(u64, Stage, String)> = vec![];
    let mut active_encode_sources: HashMap<String, PathBuf> = HashMap::new();
    let mut active_encode_parents: HashMap<String, (u64, Stage, String)> = HashMap::new();
    // Both maps answer one question — is somebody already encoding this? — and only a downloaded
    // job that has not been dispatched asks it. Filling them hashes each active job's torrent,
    // subtitle, watermark and logo, and this function runs several times a second for the whole
    // length of an encode, so they are built only on a pass that has someone to ask.
    let wants_encode_maps = queue
        .iter()
        .any(|j| j.ready == Stage::Downloaded && !j.encode_dispatched);
    if wants_encode_maps {
        for j in queue
            .iter()
            .filter(|j| {
                j.forward_parent.is_none()
                    // A leased job's input was downloaded on the node, so this machine's copy of its
                    // work directory is empty. Offering it as a duplicate source would hand another
                    // job a path with no video behind it — and a job merely *waiting* for a node has
                    // not downloaded anything anywhere yet, so it is emptier still.
                    && j.link_node.is_none()
                    && !j.link_waiting
                    && j.job_type != JobType::Preview
                    && (j.ready == Stage::Encoding
                        || (j.ready == Stage::Downloaded && j.encode_dispatched))
            })
        {
            for key in input_cache_keys(j) {
                active_encode_sources
                    .entry(key)
                    .or_insert_with(|| j.directory.join("contents").join("torrent"));
            }
        }
        for j in queue.iter().filter(|j| {
            j.forward_parent.is_none()
                && is_forwardable_encode(j)
                && (matches!(
                        j.ready,
                        Stage::Queued
                            | Stage::Downloading
                            | Stage::Encoding
                            | Stage::Encoded
                            | Stage::Uploading
                    )
                    || (j.ready == Stage::Downloaded && j.encode_dispatched)
                )
        }) {
            for key in encode_forward_keys(j) {
                active_encode_parents.entry(key).or_insert((
                    j.job_id,
                    j.ready,
                    forwarded_worker_for(&j.worker),
                ));
            }
        }
    }
    for (idx, job) in queue.iter_mut().enumerate() {
        if job.forward_parent.is_some() {
            continue;
        }
        // A leased job is executing on another machine. Every stage it reaches arrives through
        // `do_link_things`; dispatching anything for it here would put two encoders on one job.
        //
        // A waiting job is the same rule read forwards: it is held for a machine that has not been
        // chosen yet, and dispatching it here is precisely what an orchestrator must never do.
        // `do_link_waiting_things` is the only thing that moves it.
        if job.link_node.is_some() || job.link_waiting {
            continue;
        }
        // A batch parent never encodes anything itself; its download feeds the child jobs and
        // do_batch_parent_things owns the rest of its life.
        if job.batch.is_some() {
            continue;
        }
        if job.ready == Stage::Probed {
            continue;
        }
        if job.job_type == JobType::Keycode && job.ready == Stage::Queued && !job.encode_dispatched {
            if hold_for_opportunistic {
                continue;
            }
            match try_dispatch_keycode(db, shrine, job, next_encode_dispatch_order).await {
                KeycodeDispatch::Waiting => continue,
                KeycodeDispatch::Dispatched => {
                    continue;
                }
                KeycodeDispatch::Failed => {
                    dead.push(job.job_id);
                    continue;
                }
            }
        }

        if job.ready == Stage::Downloaded {
            if matches!(job.job_type, JobType::Subs | JobType::SubsMedia | JobType::Caramel) {
                job.worker = "prw-pending".to_string();
                db.update_worker(job.job_id, &job.worker).await.ok();
                let data = (job.directory.clone(), job.job_id);
                let msg = match job.job_type {
                    JobType::SubsMedia => WorkerMsg::SubsMedia(data),
                    JobType::Caramel => WorkerMsg::Caramel((data.0, data.1, job.caramel.clone().unwrap_or_default())),
                    _ => WorkerMsg::Subs(data),
                };
                if !dispatch_or_kill(
                    shrine,
                    &Worker::Probe,
                    msg,
                    job,
                    db,
                    false,
                )
                .await
                {
                    dead.push(job.job_id);
                    continue;
                }
                job.ready = Stage::Encoding;
                db.update_stage(job.job_id, Stage::Encoding).await.ok();
                job.frontend
                    .set_presence(Presence::Encoding { idx, total: qlen })
                    .await;
            } else if job.job_type == JobType::Preview {
                let Some(preview) = job.preview.clone() else {
                    job.ready = Stage::Failed;
                    db.update_stage(job.job_id, Stage::Failed).await.ok();
                    render(
                        job,
                        MessagePayload::Progress(
                            crate::pnworker::messages::PREVIEW_FAIL,
                            vec!["missing preview request".to_string()],
                        ),
                    )
                    .await;
                    dead.push(job.job_id);
                    continue;
                };
                job.worker = "prw-pending".to_string();
                db.update_worker(job.job_id, &job.worker).await.ok();
                if !dispatch_or_kill(
                    shrine,
                    &Worker::Probe,
                    WorkerMsg::Preview((
                        job.directory.clone(),
                        preview.shots,
                        preview.watermark_font,
                        preview.ranking_log,
                        job.job_id,
                        job.server_id,
                    )),
                    job,
                    db,
                    false,
                )
                .await
                {
                    dead.push(job.job_id);
                    continue;
                }
                job.ready = Stage::Encoding;
                db.update_stage(job.job_id, Stage::Encoding).await.ok();
                job.frontend
                    .set_presence(Presence::Encoding { idx, total: qlen })
                    .await;
            } else if matches!(job.job_type, JobType::Backup | JobType::Distribute) {
                if job.keep.is_some() {
                    if finish_keep_job(db, job, KeepKind::Backup).await {
                        dead.push(job.job_id);
                    }
                    continue;
                }
                let src = job
                    .directory
                    .join("contents")
                    .join("torrent")
                    .join("input.mkv");
                let dst = job.directory.join("work").join("output.mp4");
                let _ = tokio::fs::rename(&src, &dst).await;
                job.worker = "upl-pending".to_string();
                db.update_worker(job.job_id, &job.worker).await.ok();
                if !dispatch_or_kill(
                    shrine,
                    &Worker::Upload,
                    WorkerMsg::Upload((
                        job.directory.clone(),
                        format!(
                            "{}.mkv",
                            job.directory.file_name().unwrap_or_default().display()
                        ),
                        if job.job_type == JobType::Distribute {
                            UploadMode::Distribute
                        } else {
                            UploadMode::DriveOnly
                        },
                        job.job_id,
                        job.channel_id,
                        job.server_id,
                        None,
                        None,
                        None,
                        false,
                        job.link_drive_only,
                    )),
                    job,
                    db,
                    false,
                )
                .await
                {
                    dead.push(job.job_id);
                    continue;
                }
                job.ready = Stage::Uploading;
                db.update_stage(job.job_id, Stage::Uploading).await.ok();
                job.frontend
                    .set_presence(Presence::Uploading { idx, total: qlen })
                    .await;
            } else if job.job_type == JobType::BackupAll {
                job.worker = "upl-pending".to_string();
                db.update_worker(job.job_id, &job.worker).await.ok();
                if !dispatch_or_kill(
                    shrine,
                    &Worker::Upload,
                    WorkerMsg::UploadAll((job.directory.clone(), job.job_id, job.server_id)),
                    job,
                    db,
                    false,
                )
                .await
                {
                    dead.push(job.job_id);
                    continue;
                }
                job.ready = Stage::Uploading;
                db.update_stage(job.job_id, Stage::Uploading).await.ok();
                job.frontend
                    .set_presence(Presence::Uploading { idx, total: qlen })
                    .await;
            } else {
                if job.encode_dispatched {
                    continue;
                }
                // Marked but never handed to an encoder, so no worker will ever report it. It is
                // ended after this pass rather than skipped, which would leave it in the queue —
                // holding its input on disk and showing as active — until the next restart.
                if job_cancelled(&job.directory) {
                    cancelled.push(job.job_id);
                    continue;
                }
                if let Some((parent_id, parent_stage, forwarded_worker)) = encode_forward_keys(job)
                    .iter()
                    .find_map(|key| active_encode_parents.get(key).cloned())
                {
                    if parent_id != job.job_id {
                        mark_forwarded(job, parent_id, parent_stage, &forwarded_worker);
                        persist_forwarded_wait(db, job).await;
                        render(
                            job,
                            MessagePayload::Progress(
                                TORRENT_DUPLICATE_WAIT,
                                vec![parent_id.to_string()],
                            ),
                        )
                        .await;
                        continue;
                    }
                }
                let cache_keys = input_cache_keys(job);
                if let Some(source) = cache_keys
                    .iter()
                    .find_map(|key| active_encode_sources.get(key).cloned())
                {
                    job.duplicate_source = Some(source.clone());
                    job.ready = Stage::Downloading;
                    job.worker = "dwl-cache".to_string();
                    let v = serde_json::json!({ "type": "download", "waiting": "cache" });
                    db.update_stage(job.job_id, Stage::Downloading)
                        .await
                        .ok();
                    db.update_progress(job.job_id, &v.to_string()).await.ok();
                    db.update_worker(job.job_id, &job.worker).await.ok();
                    render(
                        job,
                        MessagePayload::Progress(
                            TORRENT_DUPLICATE_WAIT,
                            vec![source.display().to_string()],
                        ),
                    )
                    .await;
                    continue;
                }
                if job.batch_parent.is_some()
                    && !batch_child_may_dispatch(
                        batch_in_flight,
                        others_waiting,
                        *encodes_since_batch,
                    )
                {
                    continue;
                }
                // Which lane this encode runs in is the preset's own answer, resolved here rather
                // than kept in a table beside it: a preset file that declares itself background
                // work has to reach the coordinator, which never runs an encode itself and would
                // otherwise have no way to know.
                let idle_preset = job
                    .preset
                    .name()
                    .is_some_and(|name| crate::lib::mpeg::preset::idle_encode_for(&name));
                // The other way into the idle lane: this job's input arrived while a job asked for
                // before it is still fetching its own. Taking `enc-main` now would make that
                // earlier job wait out this entire encode the moment its download lands, and
                // leaving the encoder alone until then would waste the head start. So it runs on
                // the same gate a background preset uses — it encodes while nothing else does, and
                // stops when the job it overtook takes the marker.
                let overtakes = awaiting_input.iter().any(|&ahead| ahead < idx)
                    && job
                        .preset
                        .name()
                        .is_some_and(|name| crate::lib::mpeg::preset::gateable_encode_for(&name));
                let gated = idle_preset || overtakes;
                // Nothing takes the foreground while an opportunistic encode is finishing.
                if !gated && hold_for_opportunistic {
                    continue;
                }
                job.opportunistic_encode = overtakes && !idle_preset;
                job.worker = if gated {
                    IDLE_ENCODE_WORKER.to_string()
                } else {
                    FOREGROUND_ENCODE_WORKER.to_string()
                };
                let lane = if gated {
                    Worker::IdleEncode
                } else {
                    Worker::Encode
                };
                db.update_worker(job.job_id, &job.worker).await.ok();
                if !dispatch_or_kill(
                    shrine,
                    &lane,
                    WorkerMsg::Encode((
                        job.directory.clone(),
                        job.preset.clone(),
                        job.job_id,
                        job.server_id,
                        job.server_watermark.clone(),
                        job.smartcode_drive_name.is_some(),
                        // The same conditions the upload worker publishes HLS under, asked before
                        // the encode instead of after it: a kept job needs its MP4 on disk. A Dummy
                        // encode is included — HLS-only is the server's delivery policy, and it
                        // outranks the Drive-only upload a Dummy job gets everywhere else.
                        job.keep.is_none()
                            && crate::pnworker::server_config::server_hls_enabled(job.server_id)
                                .await,
                        gated,
                    )),
                    job,
                    db,
                    false,
                )
                .await
                {
                    dead.push(job.job_id);
                    continue;
                }
                mark_encode_dispatched(
                    job,
                    next_encode_dispatch_order,
                    shrine.reboot_epoch(&lane),
                );
                if job.batch_parent.is_some() {
                    batch_in_flight = true;
                    *encodes_since_batch = 0;
                } else {
                    *encodes_since_batch = encodes_since_batch.saturating_add(1);
                }
                for key in cache_keys {
                    active_encode_sources
                        .entry(key)
                        .or_insert_with(|| job.directory.join("contents").join("torrent"));
                }
                for key in encode_forward_keys(job) {
                    active_encode_parents.entry(key).or_insert((
                        job.job_id,
                        Stage::Downloaded,
                        forwarded_worker_for(&job.worker),
                    ));
                }
            }
        } else if job.ready == Stage::Encoded {
            if job.keep.is_some() {
                if finish_keep_job(db, job, KeepKind::Encode).await {
                    dead.push(job.job_id);
                }
                continue;
            }
            // A node encoding for an HLS-only server stops here: the output is the coordinator's
            // to publish, not this machine's to upload. The job waits until the link client has
            // handed the file over, and only then is its work directory allowed to go.
            if job.link_return_output {
                if crate::pnworker::link::client::output_returned(job.job_id) {
                    db.update_stage(job.job_id, Stage::Uploaded).await.ok();
                    db.archive_job(job.job_id).await.ok();
                    cleanup_job(
                        &job.directory,
                        &PathBuf::from("DB")
                            .join("saved_data")
                            .join(job.job_id.to_string()),
                    )
                    .await;
                    dead.push(job.job_id);
                }
                continue;
            }
            job.worker = "upl-pending".to_string();
            db.update_worker(job.job_id, &job.worker).await.ok();
            if !dispatch_or_kill(
                shrine,
                &Worker::Upload,
                WorkerMsg::Upload((
                    job.directory.clone(),
                    format!(
                        "{}.mp4",
                        job.directory.file_name().unwrap_or_default().display()
                    ),
                    if matches!(job.job_type, JobType::Keycode | JobType::Studio) {
                        true
                    } else {
                        match job.preset {
                            // A Dummy encode goes to Drive alone, except on an HLS-only server:
                            // there it is published as HLS like any other release, since that
                            // policy replaces Drive rather than adding to it. A Studio preview is
                            // a scratch file and stays a plain Drive upload.
                            Preset::Dummy(_) => {
                                !matches!(job.job_type, JobType::StudioPreview)
                                    && crate::pnworker::server_config::server_hls_enabled(
                                        job.server_id,
                                    )
                                    .await
                            }
                            _ => true,
                        }
                    }.into(),
                    job.job_id,
                    job.channel_id,
                    job.server_id,
                    job.gdrive_folder_global.clone(),
                    job.gdrive_folder_local.clone(),
                    job.smartcode_drive_name.clone(),
                    drive_deletable_job_type(job.job_type),
                    job.link_drive_only,
                )),
                job,
                db,
                false,
            )
            .await
            {
                dead.push(job.job_id);
                continue;
            }
            job.ready = Stage::Uploading;
            db.update_stage(job.job_id, Stage::Uploading).await.ok();
            forwarded_state_updates.push((
                job.job_id,
                Stage::Uploading,
                forwarded_worker_for(&job.worker),
            ));
            job.frontend
                .set_presence(Presence::Uploading { idx, total: qlen })
                .await;
        }
    }
    for (parent_id, stage, worker) in forwarded_state_updates {
        sync_forwarded_state(db, queue, parent_id, Some(stage), Some(&worker)).await;
    }
    queue.retain(|j| !dead.contains(&j.job_id));
    for job_id in cancelled {
        if let Some(pos) = queue.iter().position(|job| job.job_id == job_id) {
            finalize_cancelled_job(db, queue, pos).await;
        }
    }
}

fn mark_encode_dispatched(job: &mut Job, next_encode_dispatch_order: &mut u64, epoch: u32) {
    job.encode_dispatched = true;
    job.encode_dispatch_order = Some(*next_encode_dispatch_order);
    job.encode_dispatched_at = Some(unix_now());
    job.encode_last_frame_at = None;
    job.encode_dispatch_epoch = epoch;
    *next_encode_dispatch_order = next_encode_dispatch_order.saturating_add(1);
}

fn unix_now() -> Duration {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or(Duration::from_secs(0))
}

async fn finish_keep_job(db: &JobDb, job: &mut Job, kind: KeepKind) -> bool {
    let Some(keep) = job.keep.clone() else {
        return false;
    };
    let source = match kind {
        KeepKind::Encode => job.directory.join("work").join("output.mp4"),
        KeepKind::Backup => job
            .directory
            .join("contents")
            .join("torrent")
            .join("input.mkv"),
    };
    let meta = match store_output(
        &scope(job.server_id),
        kind,
        &keep,
        source,
        if kind == KeepKind::Encode {
            Some(&job.preset)
        } else {
            None
        },
        job.job_id,
    )
    .await
    {
        Ok(meta) => meta,
        Err(e) => {
            eprintln!("[Pandora] keep store failed for {}: {}", job.job_id, e);
            job.ready = Stage::Failed;
            db.update_stage(job.job_id, Stage::Failed).await.ok();
            render(
                job,
                MessagePayload::Progress(crate::pnworker::messages::KEEP_FAIL, vec![e]),
            )
            .await;
            return true;
        }
    };
    let progress = serde_json::json!({
        "type": "keep",
        "keyword": meta.keyword,
        "parent_keyword": meta.parent_keyword,
        "kind": meta.kind.label(),
        "expires_at": meta.expires_at,
        "ready": true,
    });
    db.update_progress(job.job_id, &progress.to_string())
        .await
        .ok();
    job.ready = Stage::Uploaded;
    job.worker = "keep-done".to_string();
    db.update_worker(job.job_id, &job.worker).await.ok();
    db.update_stage(job.job_id, Stage::Uploaded).await.ok();
    render(
        job,
        MessagePayload::Progress(
            crate::pnworker::messages::KEEP_DONE,
            vec![
                meta.keyword.clone(),
                meta.parent_keyword.clone(),
                meta.kind.label().to_string(),
            ],
        ),
    )
    .await;
    db.archive_job(job.job_id).await.ok();
    cleanup_job(
        &job.directory,
        &PathBuf::from("DB")
            .join("saved_data")
            .join(job.job_id.to_string()),
    )
    .await;
    true
}

async fn dispatch_or_kill(
    shrine: &mut TypedShrine<WorkerMsg>,
    worker: &Worker,
    msg: WorkerMsg,
    job: &mut Job,
    db: &JobDb,
    needs_insert: bool,
) -> bool {
    if let Err(e) = shrine.send(worker, msg).await {
        eprintln!("[Pandora] job {} dispatch failed: {}", job.job_id, e);
        job.frontend.mark_failed().await;
        if needs_insert {
            let _ = db.insert_job(job).await;
        }
        let _ = db.update_stage(job.job_id, Stage::Failed).await;
        let _ = db.archive_job(job.job_id).await;
        cleanup_job(
            &job.directory,
            &PathBuf::from("DB")
                .join("saved_data")
                .join(job.job_id.to_string()),
        )
        .await;
        false
    } else {
        true
    }
}

// The concat folders a preset carries: the intro group's folder, stitched onto the front of the
// encode, and the outro group's, stitched onto the back. Both are the folder a group resolved to
// when the job was created rather than the group's name, because that is all the encoder needs —
// it is handed the folder and picks a stream-compatible variant out of it.
//
// One value rather than two parallel `Option<String>`s on every variant: a preset that carries only
// half of what a server configured is a release that ships without its outro, and the compiler
// cannot catch a missing field that was never added.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Concat {
    pub intro: Option<String>,
    pub outro: Option<String>,
}

impl Concat {
    pub const NONE: Concat = Concat { intro: None, outro: None };

    pub fn new(intro: Option<String>, outro: Option<String>) -> Self {
        Concat { intro, outro }
    }

    pub fn intro_only(intro: Option<String>) -> Self {
        Concat { intro, outro: None }
    }

    pub fn is_empty(&self) -> bool {
        self.intro.is_none() && self.outro.is_none()
    }
}

#[derive(Clone, Debug)]
pub enum Preset {
    PseudoLossless(Concat),
    Dummy(Concat),
    Standard(Concat),
    VerySlow(Concat),
    Gpu(Concat),
    Av1(Concat),
    // Standard x264 settings at a capped frame height. API-only: no /edit choice offers them.
    Hd720(Concat),
    Sd480(Concat),
    // A preset that exists only as a file in `DB/config/global/presets/`, named by its own file
    // stem. Every variant above is a table compiled into the binary that a file of the same name
    // may replace; this one is the case where there is no such table and the file is the whole
    // preset. It carries its name because nothing else knows it — the name is what `resolve` looks
    // the file up by, and what travels to a node.
    Named(String, Concat),
    Copy,
}

impl Preset {
    // The canonical preset name — the same one `preset_from_name` accepts, the file name under
    // `DB/config/global/presets/`, and what `pnmpeg --preset` is given. `Copy` has none: it is a
    // stream copy, not an encode, and there is no preset to look up for it.
    pub fn name(&self) -> Option<String> {
        Some(match self {
            Preset::PseudoLossless(_) => "pseudolossless".to_string(),
            Preset::Dummy(_) => "dummy".to_string(),
            Preset::Standard(_) => "standard".to_string(),
            Preset::VerySlow(_) => "veryslow".to_string(),
            Preset::Gpu(_) => "gpu".to_string(),
            Preset::Av1(_) => "av1".to_string(),
            Preset::Hd720(_) => "720p".to_string(),
            Preset::Sd480(_) => "480p".to_string(),
            Preset::Named(name, _) => name.clone(),
            Preset::Copy => return None,
        })
    }

    // The intro and outro folders this preset carries, whichever variant it is. `Copy` carries
    // none: it is a stream copy of an existing file, not an encode anything is stitched onto.
    pub fn concat(&self) -> &Concat {
        const NONE: &Concat = &Concat::NONE;
        match self {
            Preset::PseudoLossless(c)
            | Preset::Dummy(c)
            | Preset::Standard(c)
            | Preset::VerySlow(c)
            | Preset::Gpu(c)
            | Preset::Av1(c)
            | Preset::Hd720(c)
            | Preset::Sd480(c)
            | Preset::Named(_, c) => c,
            Preset::Copy => NONE,
        }
    }

    // The intro folder alone, which is what the callers that predate outros still ask for.
    pub fn candidates(&self) -> Option<&String> {
        self.concat().intro.as_ref()
    }
}

// What, if anything, the download worker should start encoding before the download finishes.
//
// This asks the resolved preset rather than matching on the variant, which is what lets a preset
// file decide it. The variant list this replaced was a third copy of the same table — pnmpeg had
// two of its own — and the copies could only ever agree about the built-ins: a preset file that
// turned encoding-ahead on got a coordinator that never started it, and one that turned it off got
// a speculative encode nothing would adopt.
pub fn download_aot_for(preset: &Preset) -> Option<DownloadAot> {
    let resolved = crate::lib::mpeg::preset::resolve(&preset.name()?)?;
    if resolved.wants_chunked_encode() {
        return Some(DownloadAot { preset: resolved.name, chunked: true });
    }
    resolved
        .wants_linear_aot()
        .then(|| DownloadAot { preset: resolved.name, chunked: false })
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum KeepKind {
    Encode,
    Backup,
}

impl KeepKind {
    pub fn label(self) -> &'static str {
        match self {
            KeepKind::Encode => "encode",
            KeepKind::Backup => "backup",
        }
    }
}

#[derive(Clone, Debug)]
pub struct KeepRequest {
    pub keyword: Option<String>,
    pub parent_keyword: Option<String>,
    pub output_keyword: Option<String>,
}

impl KeepRequest {
    pub fn new(keyword: Option<String>) -> Self {
        Self {
            keyword,
            parent_keyword: None,
            output_keyword: None,
        }
    }
}

#[derive(Clone, Debug)]
pub struct KeycodeRequest {
    pub keywords: Vec<String>,
}

#[derive(Clone, Debug)]
pub struct PreviewRequest {
    pub shots: Vec<(u64, String)>,
    pub watermark_font: Option<PathBuf>,
    pub ranking_log: String,
}

#[derive(Clone, Debug)]
pub struct StudioJobRequest {
    pub manifest: PathBuf,
}

#[derive(Copy, Clone, Debug, PartialEq)]
#[repr(u16)]
pub enum JobType {
    Encode = 001,
    Cancel = 002,
    Hearts = 003,
    Workers = 012,
    GitSync = 004,
    Probe = 005,
    Pancode = 006,
    Backup = 008,
    BackupAll = 009,
    Keycode = 010,
    GitQuery = 011,
    Preview = 013,
    Studio = 014,
    StudioPreview = 015,
    Batch = 016,
    Subs = 017,
    GitForce = 018,
    Restart = 019,
    SubsMedia = 020,
    Distribute = 021,
    Caramel = 022,
}

#[derive(Copy, Clone, Debug, PartialEq)]
pub enum Stage {
    Queued,
    Probing,
    Probed,
    Downloading,
    Downloaded,
    Encoding,
    Encoded,
    Uploading,
    Uploaded,
    Failed,
    Declined,
    Cancelled,
}

pub enum JobClass {
    Job(Job),
    HalfJob(HalfJob),
    DriveDelete(DriveDeleteRequest),
    Pick(PickRequest),
}

// A bare number somebody typed in a channel. It means something only if that person has an encode
// holding a file list open in that channel, which is for the queue to say: the Discord side sends
// every such message and knows nothing about what is waiting.
#[derive(Clone)]
pub struct PickRequest {
    pub author: u64,
    pub channel_id: u64,
    pub index: u64,
    // The message the number arrived in. Once it has selected a file it is an answer the job's own
    // embed already reflects, so it is removed to keep the channel to the job messages — where the
    // bot may manage messages; where it may not, the delete fails and the number simply stays.
    // Untouched when the number matched nothing, since then it was never an answer.
    pub frontend: Frontend,
}

#[derive(Clone, Debug)]
pub struct DriveDeleteRequest {
    pub author: u64,
    pub channel_id: u64,
    pub job_id: u64,
    pub is_witch: bool,
}

impl DriveDeleteRequest {
    pub fn new(author: u64, channel_id: u64, job_id: u64, is_witch: bool) -> Self {
        Self { author, channel_id, job_id, is_witch }
    }

    fn may_delete(&self, job_author: u64) -> bool {
        self.is_witch || self.author == job_author
    }
}

#[derive(Clone)]
pub struct HalfJob {
    pub author: u64,
    pub channel_id: u64,
    pub job_id: u64,
    pub job_type: JobType,
    pub frontend: Frontend,
    // A cancel normally has to come from the job's own author, which is what keeps one user's ❌
    // off another user's encode. A Witch's 🔪 is the deliberate exception: it retracts the bot's
    // message whoever asked for it, so it has to be able to stop the job behind it too. Read only
    // by JobType::Cancel.
    pub any_author: bool,
}

impl HalfJob {
    pub fn new_cancel(author: u64, channel_id: u64, job_id: u64) -> Self {
        Self {
            author,
            channel_id,
            job_id,
            job_type: JobType::Cancel,
            frontend: Frontend::None,
            any_author: false,
        }
    }
    // The Witch knife's cancel: same message id, without the author match that makes ❌ personal.
    pub fn new_cancel_any(author: u64, channel_id: u64, job_id: u64) -> Self {
        Self {
            any_author: true,
            ..Self::new_cancel(author, channel_id, job_id)
        }
    }
    // ❌ only stops the job its own author asked for, so one user's reaction cannot end another's
    // encode. A Witch's 🔪 is the one request allowed past that.
    pub fn may_cancel(&self, job_author: u64) -> bool {
        self.any_author || self.author == job_author
    }
    pub fn new_hearts(
        author: u64,
        channel_id: u64,
        job_id: u64,
        context: Context,
        msg: Message,
    ) -> Self {
        Self {
            author,
            channel_id,
            job_id,
            job_type: JobType::Hearts,
            frontend: Frontend::discord(context, msg),
            any_author: false,
        }
    }
    pub fn new_workers(
        author: u64,
        channel_id: u64,
        job_id: u64,
        context: Context,
        msg: Message,
    ) -> Self {
        Self {
            author,
            channel_id,
            job_id,
            job_type: JobType::Workers,
            frontend: Frontend::discord(context, msg),
            any_author: false,
        }
    }
    pub fn new_gitsync(
        author: u64,
        channel_id: u64,
        job_id: u64,
        context: Context,
        msg: Message,
    ) -> Self {
        Self {
            author,
            channel_id,
            job_id,
            job_type: JobType::GitSync,
            frontend: Frontend::discord(context, msg),
            any_author: false,
        }
    }
    // `/gitforce`. A separate job type rather than a flag on the gitsync one, because the two
    // differ in what they are allowed to destroy: this one resets a checkout and restarts a whole
    // cluster, and nothing should be able to reach it by passing the wrong boolean.
    pub fn new_gitforce(
        author: u64,
        channel_id: u64,
        job_id: u64,
        context: Context,
        msg: Message,
    ) -> Self {
        Self {
            author,
            channel_id,
            job_id,
            job_type: JobType::GitForce,
            frontend: Frontend::discord(context, msg),
            any_author: false,
        }
    }
    pub fn new_gitquery(
        author: u64,
        channel_id: u64,
        job_id: u64,
        context: Context,
        msg: Message,
    ) -> Self {
        Self {
            author,
            channel_id,
            job_id,
            job_type: JobType::GitQuery,
            frontend: Frontend::discord(context, msg),
            any_author: false,
        }
    }
    // `/restart`. The shutdown half of `/gitsync` with the git half left out: the shrine is
    // stopped, the work tree is cleared and the process exits into its restart loop, on the
    // checkout it already has. A separate job type because "restart" and "pull then restart"
    // must not be one command with a flag that decides whether the source moves.
    pub fn new_restart(
        author: u64,
        channel_id: u64,
        job_id: u64,
        context: Context,
        msg: Message,
    ) -> Self {
        Self {
            author,
            channel_id,
            job_id,
            job_type: JobType::Restart,
            frontend: Frontend::discord(context, msg),
            any_author: false,
        }
    }
    pub fn new_gitsync_api(author: u64, channel_id: u64) -> Self {
        Self {
            author,
            channel_id,
            job_id: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos() as u64)
                .unwrap_or(0),
            job_type: JobType::GitSync,
            frontend: Frontend::Web,
            any_author: false,
        }
    }
}

#[derive(Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct AcixCredits {
    pub tl: Option<String>,
    pub tlc: Option<String>,
    pub ts: Option<String>,
    pub qc: Option<String>,
}

impl AcixCredits {
    pub fn extra(&self) -> String {
        [&self.tl, &self.tlc, &self.ts, &self.qc]
            .into_iter()
            .filter_map(|credit| credit.as_deref())
            .map(str::trim)
            .filter(|credit| !credit.is_empty() && *credit != "---")
            .collect::<Vec<_>>()
            .join(" & ")
    }
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub struct AcixPublish {
    pub name: String,
    pub mal_id: i64,
    pub season_num: Option<i64>,
    pub episode_num: Option<i64>,
    pub template: i64,
    pub extra: String,
    #[serde(default)]
    pub credits: Option<AcixCredits>,
    // The AnimeciX title id, when it was already resolved by something the MyAnimeList id cannot
    // reach — `/publish` resolving a TMDB import because the two catalogs file the anime under
    // different MAL ids. Confirm uses it instead of searching, which would fail the same way again.
    // Absent on every record queued before this existed and on the ordinary MAL-resolvable path.
    #[serde(default)]
    pub acix_id: Option<i64>,
}

#[derive(Clone, Debug)]
pub struct SmartcodeDriveName {
    pub organisation: String,
    pub mal_name: String,
    pub episode: u32,
}

impl SmartcodeDriveName {
    pub fn new(owner_repo: &str, mal_name: &str, episode: u32) -> Self {
        let organisation = owner_repo
            .split('/')
            .next()
            .unwrap_or("")
            .trim();
        Self {
            organisation: upload_name_component(organisation),
            mal_name: upload_name_component(mal_name),
            episode,
        }
    }

    pub fn filename(&self, resolution: &str) -> String {
        format!(
            "[{}] {} - Bölüm {:02} [{}].mp4",
            fallback_component(&self.organisation, "Pandora"),
            fallback_component(&self.mal_name, "Anime"),
            self.episode,
            resolution,
        )
    }
}

fn upload_name_component(raw: &str) -> String {
    raw.replace(['/', '\\'], "-").trim().to_string()
}

fn fallback_component<'a>(value: &'a str, fallback: &'a str) -> &'a str {
    if value.trim().is_empty() {
        fallback
    } else {
        value
    }
}

#[derive(Clone)]
pub struct Job {
    pub author: u64,
    pub channel_id: u64,
    pub response_id: u64,
    pub requested_at: Duration,
    pub job_type: JobType,
    pub job_id: u64,
    pub preset: Preset,
    pub torrent: TorrentType,
    pub display_link: Option<String>,
    pub attachment: Vec<u8>,
    pub server_watermark: Option<Vec<u8>>,
    // The server's image watermark, snapshotted the same way and for the same reason: a logo an
    // operator changes mid-queue must not retroactively apply to jobs already waiting.
    pub server_logo: Option<ServerLogo>,
    pub frontend: Frontend,
    pub directory: PathBuf,
    pub ready: Stage,
    pub probe_job_id: Option<u64>,
    pub probe_file_index: Option<u64>,
    pub lang: String,
    pub server_id: Option<u64>,
    pub acix: Option<AcixPublish>,
    pub gdrive_folder_global: Option<String>,
    pub gdrive_folder_local: Option<String>,
    pub smartcode_drive_name: Option<SmartcodeDriveName>,
    pub worker: String,
    pub duplicate_source: Option<PathBuf>,
    pub forward_parent: Option<u64>,
    pub encode_warnings: Vec<String>,
    // Long-line warnings only describe a problem when the guild selected WrapStyle 2 (no
    // automatic wrapping). Snapshot it so an existing job does not change with live config.
    pub warn_long_lines: bool,
    pub encode_dispatched: bool,
    pub encode_dispatch_order: Option<u64>,
    // Unix time of the dispatch and of the last encoder progress frame, plus the Encode layer's
    // reboot count at dispatch. The first two are what the stall watchdog measures against; the
    // third is how a reboot tells apart the jobs that were lost with the old layer from the one
    // that was just handed to the new one.
    pub encode_dispatched_at: Option<Duration>,
    pub encode_last_frame_at: Option<Duration>,
    pub encode_dispatch_epoch: u32,
    pub encode_frame: Option<u64>,
    pub encode_total: Option<u64>,
    pub encode_fps: Option<f64>,
    // Set on an encode that was dispatched while a job asked for before it was still fetching its
    // own input. It runs in the idle lane, gated on the foreground marker, so the job it overtook
    // takes the encoder back the moment its download lands — see `do_job_progression_things`.
    pub opportunistic_encode: bool,
    pub keep: Option<KeepRequest>,
    pub keycode: Option<KeycodeRequest>,
    pub preview: Option<PreviewRequest>,
    pub studio: Option<StudioJobRequest>,
    // Set on a `Caramel` job: the preset it is anchored at and what else it was asked to do.
    pub caramel: Option<crate::pnworker::caramel::CaramelJobRequest>,
    // Set on the parent that owns the multi-file download; `batch_parent` is set on the per-episode
    // encodes it spawns. Exactly one of the two is ever populated.
    pub batch: Option<BatchRequest>,
    pub batch_parent: Option<u64>,
    // Set while a Pandora Mini node is executing this job. The row, the message and the DB stay
    // here; only the work is elsewhere, so a job with this set is skipped by every local dispatch
    // and progresses solely through `do_link_things`.
    pub link_node: Option<String>,
    // Nodes this job has already been lost on. A job that reliably kills whatever runs it must not
    // become an endless tour of the cluster, so past `LINK_MAX_ATTEMPTS` it stays local — or, on a
    // coordinator that runs no encodes, fails where somebody can see it.
    pub link_attempts: u32,
    // When this job's file list appeared, for a probe. The selection window is measured from here
    // rather than from `requested_at`, so a probe that spent a while waiting its turn — or waiting
    // for a node — does not have its answer archived the moment it arrives.
    pub probed_at: Option<Duration>,
    // Set on an orchestrator: this job is held for a node and is dispatched to nothing here. It is
    // the waiting counterpart of `link_node` and is skipped by exactly the same local paths, so a
    // job cannot be both waiting for a node and being encoded by this machine.
    pub link_waiting: bool,
    // Why no node has taken it yet, as `board::NoNode` described it. Kept so the reason is only
    // logged and rendered when it changes: a job waiting twenty times a second is not twenty
    // events, and a job whose reason moved from "every node is busy" to "every node is draining"
    // is the one worth saying out loud.
    pub link_wait_reason: Option<String>,
    // Nodes this job has already been turned away from: one that declined it outright — a preset
    // it does not have, a corpus it could not sync — and one that took it and then lost it.
    // Offering it straight back to either is what turns one unhealthy machine into a job that
    // never runs, so they are stepped over while another node is free.
    pub link_avoid_nodes: Vec<String>,
    // When that list was last added to. Every reason a node lands on it is one that gets fixed —
    // a corpus that would not sync, a box that was rebooting — so it is forgiven on a timer rather
    // than held for the life of the job, and an operator who fixes a node does not also have to
    // resubmit everything that met it while it was broken.
    pub link_avoid_since: Option<Instant>,
    // Somebody cancelled this job while a node was running it. The request rides the node's next
    // renew and the node normally reports back, so this is only ever read on the path where it
    // does not: a lease that expires instead. Without it the watchdog requeues the job and runs to
    // completion the very work that was asked to stop.
    pub link_cancelled: bool,
    // When a cancel was left to the job's worker as a marker, and whether the grace period ran out
    // and its tools were force-stopped. Read only by `do_cancel_deadline_things`.
    pub cancel_requested_at: Option<Duration>,
    pub cancel_escalated: bool,
    // Set on a leased job whose output belongs to the coordinator rather than to the node that
    // produced it: an HLS-only release is served for twelve hours from the machine that publishes
    // it, and a node has no public hostname to serve it from. The node encodes, holds at
    // `Encoded`, hands the file back, and the coordinator resumes the job from there.
    pub link_return_output: bool,
    // The originating server's Drive-only upload policy, resolved by the coordinator. A node holds
    // no `meta.pandora` for that guild, so without this it would publish to streaming hosts the
    // server had deliberately switched off. `None` on every local job, which reads the file.
    pub link_drive_only: Option<bool>,
    // What this job becomes once its source has been listed. A Discord encode of a torrent runs
    // as a probe first, because nothing but the file list says whether the source is one video or
    // a pack of them: one video carries straight on as the job named here, and a pack holds at
    // `Probed` with its list on screen until the requester answers with an index in chat. While it
    // is set the job *is* a probe to everything that moves it — the queue, the preview pool, a
    // node's lease — which is what lets the listing reuse that whole path unchanged.
    pub pick_then: Option<JobType>,
    // The file indices the listing offered, once it has been read. `None` until then, which is
    // also what stops the listing from being evaluated twice.
    pub pick_files: Option<Vec<u64>>,
    // The job's keep request, set aside while it is only a listing. A keyword is reserved the
    // moment a keep is admitted — locally or on its way to a node — and a listing that reserved it
    // would leave the encode it turns into refused its own keyword.
    pub pick_keep: Option<KeepRequest>,
    // Told which file was chosen, when a person chose one. The command that queued the job owns
    // the other end: `/smartcode` writes the answer into the episode's `SOURCE.md`, so the same
    // pack is asked about once and not on every re-encode. The worker knows nothing of repos.
    pub pick_answer: Option<tokio::sync::mpsc::UnboundedSender<u64>>,
}

impl Job {
    // Has this job list its source before it runs, so a pack of episodes becomes a question
    // instead of a guess. Every job that works on exactly one video qualifies — an encode, a
    // subtitle extraction, a backup or distribution. Only where there is somebody to ask and something to list: a
    // web submit has no chat to answer in, and a Drive or direct link is one file by construction
    // — the prober refuses them for that reason.
    pub fn pick_file_first(&mut self) {
        if !matches!(self.job_type, JobType::Encode | JobType::Subs | JobType::Caramel | JobType::Backup | JobType::Distribute)
            || self.pick_then.is_some()
            || !matches!(self.frontend, Frontend::Discord { .. })
            || !matches!(self.torrent, TorrentType::Link(_) | TorrentType::Magnet(_))
            || self.torrent.get().trim().is_empty()
        {
            return;
        }
        self.pick_then = Some(self.job_type);
        self.job_type = JobType::Probe;
    }
}

impl PartialEq for Job {
    fn eq(&self, other: &Self) -> bool {
        self.job_id == other.job_id
    }
}

impl Job {
    pub fn new(
        author: u64,
        channel_id: u64,
        response_id: u64,
        job_type: JobType,
        job_id: u64,
        torrent: TorrentType,
        attachment: Vec<u8>,
        context: Context,
        msg: Message,
        lang: String,
        server_id: Option<u64>,
    ) -> Self {
        let requested_at = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or(Duration::from_secs(0));
        let settings = load_server_settings(server_id);
        let preset = match job_type {
            JobType::Encode | JobType::Pancode | JobType::Batch => settings.preset.clone(),
            // A keycode join is an x264 encode whatever the server encodes releases with; only the
            // concat groups carry over.
            JobType::Keycode => Preset::Standard(settings.preset.concat().clone()),
            JobType::Studio => Preset::Copy,
            JobType::StudioPreview => Preset::Dummy(Concat::NONE),
            _ => Preset::Dummy(Concat::NONE),
        };
        Self {
            author,
            channel_id,
            response_id,
            job_type,
            job_id,
            preset,
            torrent,
            display_link: None,
            attachment,
            server_watermark: if matches!(
                job_type,
                JobType::Encode | JobType::Pancode | JobType::Batch
            ) {
                settings.watermark
            } else {
                None
            },
            server_logo: if matches!(
                job_type,
                JobType::Encode | JobType::Pancode | JobType::Batch
            ) {
                settings.logo
            } else {
                None
            },
            frontend: Frontend::discord(context, msg),
            directory: env::current_dir()
                .unwrap_or_else(|_| PathBuf::from("."))
                .join("DB")
                .join("work")
                .join(format!("{}", job_id)),
            requested_at,
            ready: Stage::Queued,
            probe_job_id: None,
            probe_file_index: None,
            lang,
            server_id,
            acix: None,
            gdrive_folder_global: None,
            gdrive_folder_local: None,
            smartcode_drive_name: None,
            worker: "que-main".to_string(),
            duplicate_source: None,
            forward_parent: None,
            encode_warnings: Vec::new(),
            warn_long_lines: settings.warn_long_lines,
            encode_dispatched: false,
            encode_dispatch_order: None,
            encode_dispatched_at: None,
            encode_last_frame_at: None,
            encode_dispatch_epoch: 0,
            encode_frame: None,
            encode_total: None,
            encode_fps: None,
            opportunistic_encode: false,
            keep: None,
            keycode: None,
            preview: None,
            caramel: None,
            studio: None,
            batch: None,
            batch_parent: None,
            link_node: None,
            link_attempts: 0,
            probed_at: None,
            link_waiting: false,
            link_wait_reason: None,
            link_avoid_nodes: Vec::new(),
            link_avoid_since: None,
            link_cancelled: false,
            cancel_requested_at: None,
            cancel_escalated: false,
            link_return_output: false,
            link_drive_only: None,
            pick_then: None,
            pick_files: None,
            pick_keep: None,
            pick_answer: None,
        }
    }

    pub fn new_api(
        author: u64,
        channel_id: u64,
        job_type: JobType,
        torrent: TorrentType,
        attachment: Vec<u8>,
        lang: String,
        server_id: Option<u64>,
    ) -> Self {
        let requested_at = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or(Duration::from_secs(0));
        let job_id = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0);
        let settings = load_server_settings(server_id);
        let preset = match job_type {
            JobType::Encode | JobType::Pancode | JobType::Batch => settings.preset.clone(),
            // A keycode join is an x264 encode whatever the server encodes releases with; only the
            // concat groups carry over.
            JobType::Keycode => Preset::Standard(settings.preset.concat().clone()),
            JobType::Studio => Preset::Copy,
            JobType::StudioPreview => Preset::Dummy(Concat::NONE),
            _ => Preset::Dummy(Concat::NONE),
        };
        Self {
            author,
            channel_id,
            response_id: 0,
            job_type,
            job_id,
            preset,
            torrent,
            display_link: None,
            attachment,
            server_watermark: if matches!(
                job_type,
                JobType::Encode | JobType::Pancode | JobType::Batch
            ) {
                settings.watermark
            } else {
                None
            },
            server_logo: if matches!(
                job_type,
                JobType::Encode | JobType::Pancode | JobType::Batch
            ) {
                settings.logo
            } else {
                None
            },
            frontend: Frontend::Web,
            directory: env::current_dir()
                .unwrap_or_else(|_| PathBuf::from("."))
                .join("DB")
                .join("work")
                .join(format!("{}", job_id)),
            requested_at,
            ready: Stage::Queued,
            probe_job_id: None,
            probe_file_index: None,
            lang,
            server_id,
            acix: None,
            gdrive_folder_global: None,
            gdrive_folder_local: None,
            smartcode_drive_name: None,
            worker: "que-main".to_string(),
            duplicate_source: None,
            forward_parent: None,
            encode_warnings: Vec::new(),
            warn_long_lines: settings.warn_long_lines,
            encode_dispatched: false,
            encode_dispatch_order: None,
            encode_dispatched_at: None,
            encode_last_frame_at: None,
            encode_dispatch_epoch: 0,
            encode_frame: None,
            encode_total: None,
            encode_fps: None,
            opportunistic_encode: false,
            keep: None,
            keycode: None,
            preview: None,
            caramel: None,
            studio: None,
            batch: None,
            batch_parent: None,
            link_node: None,
            link_attempts: 0,
            probed_at: None,
            link_waiting: false,
            link_wait_reason: None,
            link_avoid_nodes: Vec::new(),
            link_avoid_since: None,
            link_cancelled: false,
            cancel_requested_at: None,
            cancel_escalated: false,
            link_return_output: false,
            link_drive_only: None,
            pick_then: None,
            pick_files: None,
            pick_keep: None,
            pick_answer: None,
        }
    }
}

/*
let candidates = intros.resolve(&group_name);
let preset = Preset::Standard(candidates);

HashMap::from([
    ("INPUT",      PathValue::from(path_to_ffmpeg(...))),
    ("CANDIDATES", PathValue::from(candidates.clone())),
    ...
])
*/

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lib::p2p::nyaaise::TorrentType;

    // A backup picked out of a pack outlives the probe that listed it once the pick is recorded in
    // `SOURCE.md`; refusing it then meant `/episode-file` failed on every episode set more than a
    // few hours earlier, while the same pick encoded fine through `/smartcode`.
    #[test]
    fn probed_backup_refetches_only_a_torrent_source() {
        assert!(can_refetch_probed_source(&TorrentType::Link("https://nyaa.si/download/1369287.torrent".into())));
        assert!(can_refetch_probed_source(&TorrentType::Magnet("magnet:?xt=urn:btih:abc".into())));
        assert!(!can_refetch_probed_source(&TorrentType::Link("  ".into())));
        assert!(!can_refetch_probed_source(&TorrentType::GDrive("https://drive.google.com/file/d/x".into())));
        assert!(!can_refetch_probed_source(&TorrentType::Direct("https://example.com/a.mkv".into())));
    }

    // The download worker's speculation used to be chosen by matching on the `Preset` variant,
    // which meant a preset file could not reach it: an operator who turned encoding-ahead on for
    // their GPU preset got a coordinator that never started one. Every answer here comes from the
    // resolved preset instead, so it stays in step with what pnmpeg will actually do.
    #[test]
    fn the_download_worker_speculates_on_what_the_preset_asks_for() {
        let linear = |preset: Preset| {
            download_aot_for(&preset).map(|aot| (aot.preset, aot.chunked))
        };
        for (preset, name) in [
            (Preset::Standard(Concat::NONE), "standard"),
            (Preset::PseudoLossless(Concat::NONE), "pseudolossless"),
            (Preset::Dummy(Concat::NONE), "dummy"),
        ] {
            assert_eq!(linear(preset), Some((name.to_string(), false)), "{name}");
        }
        // VerySlow plans chunk boundaries instead of keeping one encoder alive.
        assert_eq!(
            linear(Preset::VerySlow(Concat::NONE)),
            Some(("veryslow".to_string(), true))
        );
        assert_eq!(
            linear(Preset::Av1(Concat::NONE)),
            Some(("av1".to_string(), false))
        );
        // Off by default, and a stream copy has no preset to speculate with at all.
        for preset in [Preset::Gpu(Concat::NONE), Preset::Hd720(Concat::NONE), Preset::Sd480(Concat::NONE), Preset::Copy] {
            assert_eq!(linear(preset.clone()), None, "{:?}", preset);
        }
        // Whatever it decides, it names a preset pnmpeg can look up — including its file.
        for preset in [
            Preset::Standard(Concat::NONE),
            Preset::VerySlow(Concat::NONE),
            Preset::Gpu(Concat::NONE),
            Preset::Av1(Concat::NONE),
        ] {
            let name = preset.name().unwrap();
            assert!(
                crate::lib::mpeg::preset::resolve(&name).is_some(),
                "{name} does not resolve"
            );
        }
    }

    #[test]
    fn drive_deletion_is_limited_to_the_job_author_or_a_witch() {
        let author = DriveDeleteRequest::new(7, 1, 99, false);
        assert!(author.may_delete(7));
        assert!(!author.may_delete(8));
        let witch = DriveDeleteRequest::new(7, 1, 99, true);
        assert!(witch.may_delete(8));
    }

    #[test]
    fn a_knife_cancel_reaches_a_job_its_sender_did_not_start() {
        let own = HalfJob::new_cancel(7, 1, 99);
        assert!(own.may_cancel(7));
        assert!(!own.may_cancel(8));
        let witch = HalfJob::new_cancel_any(7, 1, 99);
        assert!(witch.may_cancel(8));
        assert_eq!(witch.job_id, 99);
        assert!(matches!(witch.job_type, JobType::Cancel));
    }

    fn pending_download(ready: Stage) -> Job {
        let mut job = Job::new_api(
            1,
            100,
            JobType::Encode,
            TorrentType::Link("https://nyaa.si/view/1".to_string()),
            Vec::new(),
            "en".to_string(),
            None,
        );
        job.worker = "dwl-pending".to_string();
        job.ready = ready;
        job
    }

    // A download held here has nothing running and ends at once; one already sent to the
    // downloader must keep its marker, because the downloader is the only thing that can stop it.
    // A marker cancel is forced once its grace period passes, once, and never for a leased job,
    // whose node carries out the cancel itself.
    #[test]
    fn an_unanswered_cancel_is_forced_once_after_its_grace_period() {
        let mut job = pending_download(Stage::Downloading);
        let now = Duration::from_secs(10_000);
        assert!(!cancel_overdue(&job, now));
        job.cancel_requested_at = Some(now - CANCEL_GRACE + Duration::from_secs(1));
        assert!(!cancel_overdue(&job, now));
        job.cancel_requested_at = Some(now - CANCEL_GRACE);
        assert!(cancel_overdue(&job, now));
        let mut leased = job.clone();
        leased.link_node = Some("kagami".to_string());
        assert!(!cancel_overdue(&leased, now));
        job.cancel_escalated = true;
        assert!(!cancel_overdue(&job, now));
    }

    #[test]
    fn a_download_already_sent_to_the_downloader_is_cancelled_by_marker() {
        assert_eq!(
            cancel_disposition(&pending_download(Stage::Queued)),
            CancelDisposition::Immediate
        );
        assert_eq!(
            cancel_disposition(&pending_download(Stage::Downloading)),
            CancelDisposition::CancelFile
        );
    }

    // A batch episode waiting for its turn at the encoder has no worker to read a marker, so the
    // batch cancel has to end it outright; one that has been handed to an encoder is stopped there.
    #[test]
    fn a_waiting_batch_episode_is_ended_and_a_dispatched_one_is_marked() {
        let mut episode = pending_download(Stage::Downloaded);
        episode.worker = "que-main".to_string();
        episode.batch_parent = Some(7);
        assert_eq!(cancel_disposition(&episode), CancelDisposition::Immediate);
        episode.encode_dispatched = true;
        assert_eq!(cancel_disposition(&episode), CancelDisposition::CancelFile);
    }

    // An encode holding a pack's file list open, as `do_pick_things` leaves it.
    fn waiting_pick(job_id: u64, author: u64, channel_id: u64, files: &[u64]) -> Job {
        let mut job = Job::new_api(
            author,
            channel_id,
            JobType::Encode,
            TorrentType::Link("https://nyaa.si/view/1".to_string()),
            Vec::new(),
            "en".to_string(),
            None,
        );
        job.job_id = job_id;
        job.pick_then = Some(JobType::Encode);
        job.job_type = JobType::Probe;
        job.ready = Stage::Probed;
        job.pick_files = Some(files.to_vec());
        job
    }

    #[test]
    fn a_number_in_chat_selects_only_for_its_author_in_its_channel() {
        let queue = vec![waiting_pick(10, 1, 100, &[0, 3, 5])];
        let pick = |author, channel_id, index| PickRequest {
            author,
            channel_id,
            index,
            frontend: Frontend::None,
        };
        assert_eq!(pick_target(&queue, &pick(1, 100, 5)), Some(10));
        assert_eq!(pick_target(&queue, &pick(2, 100, 5)), None);
        assert_eq!(pick_target(&queue, &pick(1, 101, 5)), None);
        // A number the list never offered is somebody typing a number.
        assert_eq!(pick_target(&queue, &pick(1, 100, 4)), None);
    }

    #[test]
    fn a_number_answers_the_newest_list_and_nothing_that_is_not_asking() {
        let mut listing = waiting_pick(11, 1, 100, &[0, 1]);
        // Still being listed: there is no list on screen to answer yet.
        listing.pick_files = None;
        let mut plain_probe = waiting_pick(12, 1, 100, &[0, 1]);
        plain_probe.pick_then = None;
        let queue = vec![
            waiting_pick(10, 1, 100, &[0, 1]),
            waiting_pick(13, 1, 100, &[0, 1]),
            listing,
            plain_probe,
        ];
        let request = PickRequest {
            author: 1,
            channel_id: 100,
            index: 1,
            frontend: Frontend::None,
        };
        assert_eq!(pick_target(&queue, &request), Some(13));
    }

    #[test]
    fn an_encode_listing_its_source_still_counts_as_an_encode() {
        assert!(encode_jobs_active(&[waiting_pick(10, 1, 100, &[0, 1])]));
    }

    #[test]
    fn a_source_is_named_by_the_last_component_of_its_torrent_path() {
        assert_eq!(source_file_name("Season 1/[Group] Show - 05.mkv"), "[Group] Show - 05.mkv");
        assert_eq!(source_file_name("Pack\\Show - 05.mkv"), "Show - 05.mkv");
        assert_eq!(source_file_name("Show - 05.mkv"), "Show - 05.mkv");
    }

    #[test]
    fn only_a_discord_torrent_encode_lists_its_source_first() {
        // A web submit has no chat to answer in, so it keeps the unselected download it always had.
        let mut job = Job::new_api(
            1,
            100,
            JobType::Encode,
            TorrentType::Link("https://nyaa.si/view/1".to_string()),
            Vec::new(),
            "en".to_string(),
            None,
        );
        job.pick_file_first();
        assert_eq!(job.job_type, JobType::Encode);
        assert!(job.pick_then.is_none());
    }

    fn dispatched_encode(now: Duration) -> Job {
        let mut job = Job::new_api(
            0,
            0,
            JobType::Encode,
            TorrentType::Link("https://example.invalid/input.torrent".to_string()),
            Vec::new(),
            "EN".to_string(),
            None,
        );
        job.ready = Stage::Downloaded;
        job.encode_dispatched = true;
        job.encode_dispatched_at = Some(now);
        job.encode_dispatch_epoch = 1;
        job
    }

    #[test]
    fn a_dispatched_encode_stalls_only_after_the_timeout() {
        let dispatched_at = Duration::from_secs(10_000);
        let job = dispatched_encode(dispatched_at);
        assert!(!encode_stalled(&job, dispatched_at + ENCODE_STALL_TIMEOUT));
        assert!(encode_stalled(
            &job,
            dispatched_at + ENCODE_STALL_TIMEOUT + Duration::from_secs(1)
        ));
    }

    #[test]
    fn each_progress_frame_restarts_the_stall_clock() {
        let dispatched_at = Duration::from_secs(10_000);
        let mut job = dispatched_encode(dispatched_at);
        job.ready = Stage::Encoding;
        let long_after = dispatched_at + ENCODE_STALL_TIMEOUT * 4;
        job.encode_last_frame_at = Some(long_after);
        assert!(!encode_stalled(&job, long_after + Duration::from_secs(60)));
        assert!(encode_stalled(
            &job,
            long_after + ENCODE_STALL_TIMEOUT + Duration::from_secs(1)
        ));
    }

    #[test]
    fn an_undispatched_or_forwarded_job_never_counts_as_stalled() {
        let dispatched_at = Duration::from_secs(10_000);
        let now = dispatched_at + ENCODE_STALL_TIMEOUT * 2;

        let mut waiting = dispatched_encode(dispatched_at);
        waiting.encode_dispatched = false;
        assert!(!encode_stalled(&waiting, now));

        let mut forwarded = dispatched_encode(dispatched_at);
        forwarded.forward_parent = Some(7);
        assert!(!encode_stalled(&forwarded, now));

        // A finished job keeps its dispatch timestamp; only the live stages are watched.
        let mut uploading = dispatched_encode(dispatched_at);
        uploading.ready = Stage::Uploading;
        assert!(!encode_stalled(&uploading, now));
    }

    #[tokio::test]
    async fn gitsync_keeps_unfinished_job_logs_and_never_clobbers_archived_ones() {
        let root = std::env::temp_dir().join(format!("pandora-gitsync-logs-{}", std::process::id()));
        tokio::fs::remove_dir_all(&root).await.ok();
        let work = root.join("work");
        let saved_data = root.join("saved_data");

        // A running job with logs, an archived job that already moved its own, and scratch that is
        // not a job directory at all.
        tokio::fs::create_dir_all(work.join("111").join("log")).await.unwrap();
        tokio::fs::write(work.join("111").join("log").join("PNmpeg_Encode111.log"), b"live")
            .await
            .unwrap();
        tokio::fs::create_dir_all(work.join("222").join("log")).await.unwrap();
        tokio::fs::write(work.join("222").join("log").join("stale.log"), b"stale")
            .await
            .unwrap();
        tokio::fs::create_dir_all(saved_data.join("222").join("log")).await.unwrap();
        tokio::fs::write(saved_data.join("222").join("log").join("real.log"), b"archived")
            .await
            .unwrap();
        tokio::fs::create_dir_all(work.join("batch-pending").join("9").join("subs"))
            .await
            .unwrap();

        // The ids come back so the caller can name the jobs its wipe is about to break.
        assert_eq!(preserve_logs_from(&work, &saved_data).await, vec![111]);

        assert_eq!(
            tokio::fs::read_to_string(saved_data.join("111").join("log").join("PNmpeg_Encode111.log"))
                .await
                .unwrap(),
            "live"
        );
        assert_eq!(
            tokio::fs::read_to_string(saved_data.join("222").join("log").join("real.log"))
                .await
                .unwrap(),
            "archived"
        );
        assert!(!saved_data.join("222").join("log").join("stale.log").exists());
        assert!(!saved_data.join("batch-pending").exists());

        tokio::fs::remove_dir_all(root).await.ok();
    }

    #[test]
    fn a_reboot_resets_only_jobs_dispatched_into_the_previous_layer() {
        let now = Duration::from_secs(10_000);
        let mut lost = dispatched_encode(now);
        lost.job_id = 1;
        lost.encode_dispatch_epoch = 1;
        // Dispatched *during* the reboot that `shrine.send` performed on its way in.
        let mut fresh = dispatched_encode(now);
        fresh.job_id = 2;
        fresh.encode_dispatch_epoch = 2;
        let mut queue = vec![lost, fresh];

        reset_encode_dispatches_after_reboot(&mut queue, 2, false);

        assert!(!queue[0].encode_dispatched, "job from the dead layer must be re-sent");
        assert!(queue[1].encode_dispatched, "job just handed to the new layer must not be re-sent");
    }

    // The two lanes count their reboots separately, so a reset carries the lane it is for. Without
    // that, the idle lane rebooting past an `enc-main` job's epoch would hand that job back while
    // an encoder still held its work directory, and dispatch a second one onto it.
    #[test]
    fn a_reboot_in_one_lane_leaves_the_other_lanes_jobs_dispatched() {
        let now = Duration::from_secs(10_000);
        let mut foreground = dispatched_encode(now);
        foreground.job_id = 1;
        foreground.worker = FOREGROUND_ENCODE_WORKER.to_string();
        foreground.encode_dispatch_epoch = 0;
        let mut idle = dispatched_encode(now);
        idle.job_id = 2;
        idle.worker = IDLE_ENCODE_WORKER.to_string();
        idle.encode_dispatch_epoch = 0;
        let mut queue = vec![foreground, idle];

        reset_encode_dispatches_after_reboot(&mut queue, 1, true);

        assert!(
            queue[0].encode_dispatched,
            "the idle lane rebooting must not re-send an enc-main job"
        );
        assert!(!queue[1].encode_dispatched, "the idle lane's own job must be re-sent");
    }

    // What makes a job worth stepping aside for: it is going to want `enc-main`, and it has not
    // got its input yet. Everything that is waiting for something other than a download of its own
    // is already accounted for somewhere else in the loop, and holding the encoder for it would
    // stop an encode that could be running.
    #[test]
    fn only_a_job_still_fetching_its_own_input_is_overtaken() {
        let mut downloading = dispatched_encode(Duration::from_secs(0));
        downloading.ready = Stage::Downloading;
        downloading.encode_dispatched = false;
        assert!(awaits_its_input(&downloading));

        let mut queued = downloading.clone();
        queued.ready = Stage::Queued;
        assert!(awaits_its_input(&queued));

        // Already encoding, or waiting on a node rather than on a download.
        let mut encoding = downloading.clone();
        encoding.ready = Stage::Encoding;
        assert!(!awaits_its_input(&encoding));

        let mut leased = downloading.clone();
        leased.link_node = Some("kagami".to_string());
        assert!(!awaits_its_input(&leased));

        let mut waiting_for_a_node = downloading.clone();
        waiting_for_a_node.link_waiting = true;
        assert!(!awaits_its_input(&waiting_for_a_node));

        // A batch parent downloads a whole season; its children are born downloaded and are
        // deprioritized by rules of their own, so it is not something to hold the encoder for.
        let mut parent = downloading.clone();
        parent.job_type = JobType::Batch;
        assert!(!awaits_its_input(&parent));
    }

    // The question the overtaken job asks before it stops an opportunistic encode, which is about
    // time rather than about frames: how long it would have to wait for it to finish.
    #[test]
    fn an_opportunistic_encode_is_waited_out_only_when_it_is_minutes_from_done() {
        let now = Duration::from_secs(10_000);
        let mut job = dispatched_encode(now);
        job.ready = Stage::Encoding;
        job.opportunistic_encode = true;
        job.encode_last_frame_at = Some(now);
        job.encode_total = Some(100_000);
        job.encode_fps = Some(100.0);

        job.encode_frame = Some(40_000);
        assert!(!nearly_finished_encode(&job, now), "60_000 frames is ten minutes of waiting");
        job.encode_frame = Some(99_000);
        assert!(nearly_finished_encode(&job, now));

        // A paused encode reports no rate at all, and one that has stopped reporting is not slow,
        // it is silent. Neither is worth holding the encoder for.
        let mut paused = job.clone();
        paused.encode_fps = Some(0.0);
        assert!(!nearly_finished_encode(&paused, now));
        let mut silent = job.clone();
        silent.encode_last_frame_at = Some(now - OPPORTUNISTIC_PROGRESS_FRESH - Duration::from_secs(1));
        assert!(!nearly_finished_encode(&silent, now));

        // An ordinary foreground encode is never waited out; it already holds the encoder.
        let mut foreground = job.clone();
        foreground.opportunistic_encode = false;
        assert!(!nearly_finished_encode(&foreground, now));
    }
}
