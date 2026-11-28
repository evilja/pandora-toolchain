use std::path::PathBuf;

use crate::lib::db::core::JobDb;
use crate::lib::p2p::nyaaise::TorrentType;
use crate::lib::torrent::{magnet_info_hash, torrent_info_hash};
use crate::pnworker::core::{Concat, Job, JobType, Preset, Stage};
use crate::pnworker::drive_cleanup::persist_job_drive_upload;
use crate::pnworker::lifecycle::{cleanup_job, render};
use crate::pnworker::messages::{
    CTORRENT_DONE, FORWARD_PARENT_CANCELLED, MessagePayload, TORRENT_DONE, TORRENT_DUPLICATE_WAIT,
    TORRENT_PROG, TORRENT_PROG_SELECT,
};
use crate::pnworker::progress::persist_side_effects;

pub(crate) fn is_forwardable_encode(job: &Job) -> bool {
    job.job_type == JobType::Encode && job.keep.is_none()
}

pub(crate) fn queued_encode_parent(job: &Job, queue: &[Job]) -> Option<(u64, Stage, String)> {
    if !is_forwardable_encode(job) {
        return None;
    }
    let keys = encode_forward_keys(job);
    queue
        .iter()
        .filter(|other| other.job_id != job.job_id)
        .filter(|other| other.forward_parent.is_none())
        .filter(|other| is_forwardable_encode(other))
        .filter(|other| !is_terminal_stage(other.ready))
        .find(|other| {
            encode_forward_keys(other)
                .iter()
                .any(|key| keys.iter().any(|candidate| candidate == key))
        })
        .map(|other| (other.job_id, other.ready, forwarded_worker_for(&other.worker)))
}

pub(crate) fn mark_forwarded(job: &mut Job, parent_id: u64, parent_stage: Stage, worker: &str) {
    job.forward_parent = Some(parent_id);
    job.duplicate_source = None;
    job.ready = parent_stage;
    job.worker = worker.to_string();
}

pub(crate) fn forwarded_worker_for(parent_worker: &str) -> String {
    if parent_worker.starts_with("dwl-") {
        "dwl-forward".to_string()
    } else if parent_worker.starts_with("upl-") {
        "upl-forward".to_string()
    } else {
        "enc-forward".to_string()
    }
}

pub(crate) async fn persist_forwarded_wait(db: &JobDb, job: &Job) {
    db.update_stage(job.job_id, job.ready).await.ok();
    db.update_worker(job.job_id, &job.worker).await.ok();
    let v = serde_json::json!({
        "type": "forward",
        "parent_job_id": job.forward_parent.map(|id| id.to_string()),
    });
    db.update_progress(job.job_id, &v.to_string()).await.ok();
}

pub(crate) async fn sync_forwarded_jobs(
    db: &JobDb,
    queue: &mut Vec<Job>,
    parent_id: u64,
    stage: Option<Stage>,
    payload: &MessagePayload,
    parent_worker: &str,
) {
    // A cancel is one requester changing their mind, and a forwarded job belongs to somebody else
    // who asked for the same output. Mirroring it would let whoever submitted first end everyone
    // deduplicated onto them, which is exactly what `HalfJob::may_cancel` exists to prevent.
    if stage == Some(Stage::Cancelled) {
        release_forwarded_jobs(db, queue, parent_id).await;
        return;
    }
    let ids: Vec<u64> = queue
        .iter()
        .filter(|job| job.forward_parent == Some(parent_id))
        .map(|job| job.job_id)
        .collect();

    for id in ids {
        if let Some(pos) = queue.iter().position(|job| job.job_id == id) {
            let worker = forwarded_worker_for(parent_worker);
            if let Some(stage) = stage {
                let previous_ready = queue[pos].ready;
                queue[pos].ready = stage;
                db.update_stage(queue[pos].job_id, stage).await.ok();
                if stage == Stage::Uploaded && previous_ready != Stage::Uploaded {
                    queue[pos].frontend.ghost_ping(queue[pos].author).await;
                }
            }
            queue[pos].worker = worker.clone();
            db.update_worker(queue[pos].job_id, &worker).await.ok();
            if !is_forwarded_download_payload(payload) {
                persist_side_effects(db, queue[pos].job_id, payload, stage, &queue[pos].encode_warnings).await;
                if let Err(error) = persist_job_drive_upload(&queue[pos], payload, stage).await {
                    eprintln!(
                        "[drive-delete] failed to retain shared deletion capability for job {}: {}",
                        queue[pos].job_id, error
                    );
                }
                render(&mut queue[pos], payload.clone()).await;
            }
            if stage.map(is_terminal_stage).unwrap_or(false) {
                let directory = queue[pos].directory.clone();
                db.archive_job(id).await.ok();
                cleanup_job(
                    &directory,
                    &PathBuf::from("DB")
                        .join("saved_data")
                        .join(id.to_string()),
                )
                .await;
                queue.remove(pos);
            }
        }
    }
}

// The parent these jobs were sharing was cancelled. The oldest of them takes over as an ordinary
// job — from its own downloaded input when it has one, from the start otherwise — and the rest are
// forwarded onto it, so the work is still done once and nobody else's request ends with it.
pub(crate) async fn release_forwarded_jobs(db: &JobDb, queue: &mut Vec<Job>, parent_id: u64) {
    let ids: Vec<u64> = queue
        .iter()
        .filter(|job| job.forward_parent == Some(parent_id))
        .map(|job| job.job_id)
        .collect();
    let Some((&owner_id, rest)) = ids.split_first() else {
        return;
    };
    let Some(pos) = queue.iter().position(|job| job.job_id == owner_id) else {
        return;
    };
    let has_input = queue[pos]
        .directory
        .join("contents")
        .join("torrent")
        .join("input.mkv")
        .try_exists()
        .unwrap_or(false);
    let has_source_file = crate::pnworker::core::read_job_torrent_file(&queue[pos]).await.is_some();
    {
        let job = &mut queue[pos];
        job.forward_parent = None;
        job.duplicate_source = None;
        job.encode_dispatched = false;
        job.encode_dispatch_order = None;
        job.encode_dispatched_at = None;
        job.opportunistic_encode = false;
        release_route(job, has_input, has_source_file);
        db.update_stage(job.job_id, job.ready).await.ok();
        db.update_worker(job.job_id, &job.worker).await.ok();
        let v = serde_json::json!({
            "type": "forward_released",
            "parent_job_id": parent_id.to_string(),
        });
        db.update_progress(job.job_id, &v.to_string()).await.ok();
        render(
            job,
            MessagePayload::Progress(FORWARD_PARENT_CANCELLED, vec![parent_id.to_string()]),
        )
        .await;
        println!(
            "[Pandora] job {owner_id} released from cancelled job {parent_id} (stage {:?})",
            job.ready
        );
    }
    let (owner_stage, owner_worker) = (queue[pos].ready, forwarded_worker_for(&queue[pos].worker));
    for id in rest {
        let Some(pos) = queue.iter().position(|job| job.job_id == *id) else {
            continue;
        };
        mark_forwarded(&mut queue[pos], owner_id, owner_stage, &owner_worker);
        persist_forwarded_wait(db, &queue[pos]).await;
        render(
            &mut queue[pos],
            MessagePayload::Progress(TORRENT_DUPLICATE_WAIT, vec![owner_id.to_string()]),
        )
        .await;
    }
}

// Where a released job goes next. On an orchestrator nothing runs here, so it joins the pool
// waiting for a node exactly as a job a node gave back does; anywhere else it resumes from its own
// input when it already downloaded one, and queues for a download otherwise, which the queued
// download pass dispatches (or points at a duplicate already in flight).
fn release_route(job: &mut Job, has_input: bool, has_source_file: bool) {
    if crate::pnworker::link::coordinator::must_offload(job, has_source_file) {
        job.ready = Stage::Queued;
        job.link_waiting = true;
        job.worker = crate::pnworker::core::LINK_WAITING_WORKER.to_string();
    } else if has_input {
        job.ready = Stage::Downloaded;
        job.worker = "que-main".to_string();
    } else {
        job.ready = Stage::Queued;
        job.worker = "dwl-pending".to_string();
    }
}

fn is_forwarded_download_payload(payload: &MessagePayload) -> bool {
    match payload {
        MessagePayload::Progress(id, _) => *id == TORRENT_PROG || *id == TORRENT_PROG_SELECT,
        MessagePayload::Static(id) => *id == CTORRENT_DONE || *id == TORRENT_DONE,
    }
}

pub(crate) async fn sync_forwarded_state(
    db: &JobDb,
    queue: &mut Vec<Job>,
    parent_id: u64,
    stage: Option<Stage>,
    worker: Option<&str>,
) {
    let ids: Vec<u64> = queue
        .iter()
        .filter(|job| job.forward_parent == Some(parent_id))
        .map(|job| job.job_id)
        .collect();

    for id in ids {
        if let Some(pos) = queue.iter().position(|job| job.job_id == id) {
            if let Some(stage) = stage {
                queue[pos].ready = stage;
                db.update_stage(queue[pos].job_id, stage).await.ok();
            }
            if let Some(worker) = worker {
                queue[pos].worker = worker.to_string();
                db.update_worker(queue[pos].job_id, worker).await.ok();
            }
        }
    }
}

fn is_terminal_stage(stage: Stage) -> bool {
    matches!(
        stage,
        Stage::Uploaded | Stage::Failed | Stage::Declined | Stage::Cancelled
    )
}

pub(crate) fn encode_forward_keys(job: &Job) -> Vec<String> {
    encode_source_keys(job)
        .into_iter()
        .map(|source_key| encode_forward_key(job, source_key))
        .collect()
}

fn encode_forward_key(job: &Job, source_key: String) -> String {
    let payload = serde_json::json!([
        "v2",
        source_key,
        job.probe_file_index,
        preset_forward_key(&job.preset),
        format!("{:x}", md5::compute(&job.attachment)),
        job.server_watermark
            .as_deref()
            .map(|watermark| format!("{:x}", md5::compute(watermark))),
        // Both the picture and where it is drawn: two jobs that burn in the same logo in different
        // corners produce different videos, so they must not share one encode.
        logo_forward_key(job),
        job.server_id,
        job.gdrive_folder_global.as_deref(),
        job.gdrive_folder_local.as_deref(),
    ]);
    format!("{:x}", md5::compute(payload.to_string()))
}

fn logo_forward_key(job: &Job) -> serde_json::Value {
    let Some(logo) = job.server_logo.as_ref() else {
        return serde_json::Value::Null;
    };
    let placement = logo.placement.sanitized();
    serde_json::json!([
        format!("{:x}", md5::compute(&logo.bytes)),
        logo.extension,
        placement.position.name(),
        placement.margin,
        placement.opacity,
        placement.width_percent,
        placement.period.map(|period| period.label()),
    ])
}

// Two jobs share an output only if they encode at the same settings *and* stitch the same things
// onto the result, so both concat folders are part of the key. Keying on the intro alone would let
// a job with an outro adopt the output of one without.
fn preset_forward_key(preset: &Preset) -> serde_json::Value {
    let Concat { intro, outro } = preset.concat();
    let name = preset.name().unwrap_or_else(|| "copy".to_string());
    serde_json::json!([name, intro, outro])
}

fn encode_source_keys(job: &Job) -> Vec<String> {
    match &job.torrent {
        TorrentType::GDrive(link) => vec![format!("gdrive:{}", link)],
        TorrentType::Direct(link) => vec![format!("direct:{}", link)],
        TorrentType::Magnet(magnet) => magnet_info_hash(magnet)
            .map(|hash| vec![format!("torrent:{}", hash)])
            .unwrap_or_else(|| vec![format!("magnet:{:x}", md5::compute(magnet.as_bytes()))]),
        TorrentType::Link(link) => {
            let mut keys = vec![format!("link:{}", link)];
            let fetch = job.directory.join("contents").join("fetch.torrent");
            if let Ok(data) = std::fs::read(fetch) {
                if let Some(hash) = torrent_info_hash(&data) {
                    keys.push(format!("torrent:{}", hash));
                }
            }
            keys
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lib::mpeg::logo::{LogoPlacement, LogoPosition, ServerLogo};
    use crate::pnworker::frontend::Frontend;
    use std::path::PathBuf;
    use std::time::Duration;

    fn encode_job(local_folder: Option<&str>) -> Job {
        Job {
            author: 1,
            channel_id: 1,
            response_id: 1,
            requested_at: Duration::from_secs(1),
            job_type: JobType::Encode,
            job_id: 1,
            preset: Preset::Standard(Concat::NONE),
            torrent: TorrentType::Magnet("magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567".to_string()),
            display_link: None,
            attachment: b"ass".to_vec(),
            server_watermark: None,
            server_logo: None,
            frontend: Frontend::None,
            directory: PathBuf::from("DB/work/1"),
            ready: Stage::Queued,
            probe_job_id: None,
            probe_file_index: None,
            lang: "EN".to_string(),
            server_id: Some(1),
            acix: None,
            gdrive_folder_global: None,
            gdrive_folder_local: local_folder.map(|s| s.to_string()),
            smartcode_drive_name: None,
            worker: "que-main".to_string(),
            duplicate_source: None,
            forward_parent: None,
            encode_warnings: Vec::new(),
            warn_long_lines: false,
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

    // A job released from a cancelled parent resumes from its own input when it downloaded one
    // before being forwarded, and queues for a download when it never had to.
    #[test]
    fn a_released_job_resumes_from_its_own_input_or_queues_for_one() {
        let mut job = encode_job(None);
        job.forward_parent = None;
        release_route(&mut job, true, false);
        assert_eq!(job.ready, Stage::Downloaded);
        assert!(!job.link_waiting);
        release_route(&mut job, false, false);
        assert_eq!(job.ready, Stage::Queued);
        assert_eq!(job.worker, "dwl-pending");
    }

    #[test]
    fn smartcode_and_anonymous_jobs_do_not_share_forward_key() {
        let smartcode = encode_forward_keys(&encode_job(Some("pntools/anime")));
        let anonymous = encode_forward_keys(&encode_job(None));
        assert_ne!(smartcode, anonymous);
    }

    // A logo is burned into the picture, so two jobs that draw the same one in different corners
    // produce different videos. Sharing an encode between them would publish one of them with the
    // other's watermark placement.
    #[test]
    fn a_logos_placement_is_part_of_the_forward_key() {
        let logo = |position, bytes: &[u8]| ServerLogo {
            bytes: bytes.to_vec(),
            extension: "png".to_string(),
            placement: LogoPlacement {
                position,
                ..LogoPlacement::default()
            },
        };

        let mut none = encode_job(None);
        none.server_logo = None;
        let mut corner = encode_job(None);
        corner.server_logo = Some(logo(LogoPosition::TopRight, b"picture"));
        let mut other_corner = encode_job(None);
        other_corner.server_logo = Some(logo(LogoPosition::BottomLeft, b"picture"));
        let mut other_picture = encode_job(None);
        other_picture.server_logo = Some(logo(LogoPosition::TopRight, b"different"));

        let key = |job: &Job| encode_forward_keys(job);
        assert_ne!(key(&none), key(&corner), "a logo is not the same as no logo");
        assert_ne!(key(&corner), key(&other_corner), "the corner is part of the video");
        assert_ne!(key(&corner), key(&other_picture), "the picture is part of the video");

        // The same logo in the same place is still one encode, or nothing would ever be shared.
        let mut twin = encode_job(None);
        twin.server_logo = Some(logo(LogoPosition::TopRight, b"picture"));
        assert_eq!(key(&corner), key(&twin));
    }

    #[test]
    fn different_server_watermarks_do_not_share_forward_key() {
        let mut first = encode_job(None);
        let mut second = encode_job(None);
        first.server_watermark = Some(b"watermark-a".to_vec());
        second.server_watermark = Some(b"watermark-b".to_vec());
        assert_ne!(encode_forward_keys(&first), encode_forward_keys(&second));
    }
}
