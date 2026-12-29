use super::*;
use pandora_toolchain::lib::db::core::{stage_label, JobDb, JobRow};
use pandora_toolchain::lib::p2p::nyaaise::TorrentType;
use pandora_toolchain::lib::pnwatcher::{
    self, parse_denc, parse_host, parse_server_id, parse_target, parse_user_id, strip_prefix,
    Target, DENC_SUBTITLE,
};
use pandora_toolchain::pnworker::apcache::download_and_cache;
use pandora_toolchain::pnworker::cache::drop_cached_inputs;
use pandora_toolchain::pnworker::core::{HalfJob, Job, JobType};
use pandora_toolchain::pnworker::messages::COMMAND_WORKING;
use serenity::builder::CreateAttachment;
use tokio::sync::mpsc::Sender;

pub async fn handle_pnwatcher_message(
    ctx: &Context,
    msg: &Message,
    tx: &Sender<JobClass>,
) -> bool {
    let Some(rest) = strip_prefix(&msg.content) else {
        return false;
    };
    if msg.author.bot {
        return true;
    }
    let witch = has_level_at_least(msg.author.id.get(), level_rank("witch.pandora"));
    if !witch {
        return true;
    }
    let lightsout = pnwatcher::lightsout_enabled(msg.author.id.get());
    if lightsout {
        let _ = msg.delete(ctx).await;
    }
    let lang = "en";
    let mut parts = rest.split_whitespace();
    let Some(command) = parts.next() else {
        reply(ctx, msg, lightsout, &get_message(PNW_HELP, &lang)).await;
        return true;
    };
    let args: Vec<&str> = parts.collect();
    let command = command.to_ascii_lowercase();
    if command == "apcache" {
        cmd_apcache(ctx, msg, lightsout, &args, &lang).await;
        return true;
    }
    // `/nx/eq` waits for a job that is not here yet. The Discord message handler has to return
    // so that job can be admitted, and the reply goes out when the wait ends.
    if waits_for_next(&command, &args) {
        if let Some(error) = next_syntax_error(&command, &args, lang) {
            reply(ctx, msg, lightsout, &error).await;
            return true;
        }
        // Answer before the channel scan. The scan can take long enough for the next job to
        // arrive, and that job is still the one `/nx/eq` has to select.
        reply(ctx, msg, lightsout, &get_message(PNW_WAITING, lang)).await;
        let ctx = ctx.clone();
        let msg = msg.clone();
        let tx = tx.clone();
        let command = command.clone();
        let args: Vec<String> = args.iter().map(|arg| (*arg).to_string()).collect();
        tokio::spawn(async move {
            let args: Vec<&str> = args.iter().map(String::as_str).collect();
            let lang = "en";
            if command == "collect" {
                cmd_collect(&ctx, &msg, lightsout, &args, lang).await;
                return;
            }
            let text = match command.as_str() {
                "kill" => cmd_kill(&ctx, &msg, &tx, &args, lang).await,
                "benchmark" => cmd_benchmark(&ctx, &msg, &args, lang).await,
                "dld" => cmd_dld(&ctx, &msg, &args, lang).await,
                _ => get_message(PNW_BAD_TARGET, lang),
            };
            let lightsout_now = pnwatcher::lightsout_enabled(msg.author.id.get());
            reply(&ctx, &msg, lightsout_now, &text).await;
        });
        return true;
    }
    if command == "collect" {
        cmd_collect(ctx, msg, lightsout, &args, &lang).await;
        return true;
    }
    let text = match command.as_str() {
        "h" | "help" => get_message(PNW_HELP, &lang),
        "dlcache" => cmd_dlcache(&args, &lang).await,
        "kill" => cmd_kill(ctx, msg, tx, &args, &lang).await,
        "benchmark" => cmd_benchmark(ctx, msg, &args, &lang).await,
        "dld" => cmd_dld(ctx, msg, &args, &lang).await,
        "prohibit" => cmd_prohibit(&args, true, &lang),
        "allow" => cmd_prohibit(&args, false, &lang),
        "leave" => cmd_leave(ctx, msg, &args, &lang).await,
        "i" | "info" => cmd_info(ctx, msg, &args, &lang).await,
        "lightsout" => cmd_lightsout(msg, &lang),
        "denc" => cmd_denc(ctx, msg, tx, &args, &lang).await,
        _ => format_message(PNW_UNKNOWN, &lang, &[command.clone()]),
    };
    let lightsout_now = pnwatcher::lightsout_enabled(msg.author.id.get());
    if lightsout_now && !lightsout {
        let _ = msg.delete(ctx).await;
    }
    // A posted dummy encode is the job message. There is nothing else to say.
    if !text.is_empty() {
        reply(ctx, msg, lightsout_now, &text).await;
    }
    true
}

fn waits_for_next(command: &str, args: &[&str]) -> bool {
    matches!(command, "kill" | "benchmark" | "dld" | "collect")
        && args
            .first()
            .and_then(|token| parse_target(token))
            == Some(Target::Next)
}

fn next_syntax_error(command: &str, args: &[&str], lang: &str) -> Option<String> {
    let Some(target) = args.first().and_then(|token| parse_target(token)) else {
        return Some(get_message(PNW_BAD_TARGET, lang));
    };
    if matches!(target, Target::Nyaa(_)) {
        return Some(get_message(PNW_BAD_TARGET, lang));
    }
    if command == "dld" && args.get(1).and_then(|token| parse_host(token)).is_none() {
        return Some(get_message(PNW_HOST_BAD, lang));
    }
    None
}

async fn reply(ctx: &Context, msg: &Message, lightsout: bool, text: &str) {
    if lightsout {
        if let Ok(channel) = msg.author.create_dm_channel(ctx).await {
            let _ = channel.say(ctx, text).await;
            return;
        }
    }
    let _ = msg.channel_id.say(ctx, text).await;
}

// Posts a normal encode whose source is a generated black 1080p clip and whose subtitle has no
// dialogue. The server preset, watermark, and uploads are the same as `/encode do`.
async fn cmd_denc(
    ctx: &Context,
    msg: &Message,
    tx: &Sender<JobClass>,
    args: &[&str],
    lang: &str,
) -> String {
    let Some(length) = args.first().and_then(|token| parse_denc(token)) else {
        return get_message(PNW_DENC_BAD, lang);
    };
    if args.len() != 1 {
        return get_message(PNW_DENC_BAD, lang);
    }
    let job_lang = read_lang(msg.guild_id);
    let working = get_message(COMMAND_WORKING, &job_lang);
    let response = match msg
        .channel_id
        .send_message(ctx, CreateMessage::new().content(working))
        .await
    {
        Ok(message) => message,
        Err(_) => return get_message(PNW_DENC_FAIL, lang),
    };
    if let Err(error) = response.react(ctx, '❌').await {
        report_send_failure("cancel reaction", response.channel_id.get(), &error);
    }
    let mut job = Job::new(
        msg.author.id.get(),
        msg.channel_id.get(),
        response.id.get(),
        JobType::Encode,
        response.id.get(),
        TorrentType::Direct(length.source().to_string()),
        DENC_SUBTITLE.as_bytes().to_vec(),
        ctx.clone(),
        response,
        job_lang,
        msg.guild_id.map(|guild| guild.get()),
    );
    job.display_link = Some(length.label().to_string());
    if tx.send(JobClass::Job(job)).await.is_err() {
        return get_message(PNW_DENC_FAIL, lang);
    }
    String::new()
}

async fn cmd_dlcache(args: &[&str], lang: &str) -> String {
    let Some(target) = args.first().and_then(|token| parse_target(token)) else {
        return get_message(PNW_BAD_TARGET, lang);
    };
    if matches!(target, Target::Next | Target::Last) {
        return get_message(PNW_BAD_TARGET, lang);
    }
    let (link, nyaa, index) = match resolve_source(target, lang).await {
        Ok(value) => value,
        Err(error) => return error,
    };
    let removed = drop_cached_inputs(&link, nyaa, index).await;
    if removed == 0 {
        format_message(PNW_CACHE_NONE, lang, &[link])
    } else {
        format_message(PNW_CACHE_DROPPED, lang, &[removed.to_string(), link])
    }
}

async fn cmd_apcache(ctx: &Context, msg: &Message, lightsout: bool, args: &[&str], lang: &str) {
    let Some(target) = args.first().and_then(|token| parse_target(token)) else {
        reply(ctx, msg, lightsout, &get_message(PNW_BAD_TARGET, lang)).await;
        return;
    };
    if matches!(target, Target::Next | Target::Last) {
        reply(ctx, msg, lightsout, &get_message(PNW_BAD_TARGET, lang)).await;
        return;
    }
    let (link, _, index) = match resolve_source(target, lang).await {
        Ok(value) => value,
        Err(error) => {
            reply(ctx, msg, lightsout, &error).await;
            return;
        }
    };
    reply(ctx, msg, lightsout, &format_message(PNW_CACHE_STARTED, lang, &[link.clone()])).await;
    let ctx = ctx.clone();
    let msg = msg.clone();
    let lang = lang.to_string();
    tokio::spawn(async move {
        let text = match download_and_cache(&link, index).await {
            Ok(count) => format_message(PNW_CACHE_DONE, &lang, &[count.to_string(), link]),
            Err(error) => format_message(PNW_CACHE_FAIL, &lang, &[error]),
        };
        reply(&ctx, &msg, lightsout, &text).await;
    });
}

async fn cmd_kill(ctx: &Context, msg: &Message, tx: &Sender<JobClass>, args: &[&str], lang: &str) -> String {
    let Some(target) = args.first().and_then(|token| parse_target(token)) else {
        return get_message(PNW_BAD_TARGET, lang);
    };
    if matches!(target, Target::Nyaa(_)) {
        return get_message(PNW_BAD_TARGET, lang);
    }
    let job = match resolve_job(ctx, msg, target, true, lang).await {
        Ok(job) => job,
        Err(error) => return error,
    };
    if tx
        .send(JobClass::HalfJob(HalfJob::new_cancel_any(
            msg.author.id.get(),
            job.channel_id as u64,
            job.job_id as u64,
        )))
        .await
        .is_err()
    {
        return get_message(PNW_KILL_FAIL, lang);
    }
    format_message(PNW_KILLED, lang, &[job.job_id.to_string()])
}

async fn cmd_benchmark(ctx: &Context, msg: &Message, args: &[&str], lang: &str) -> String {
    let job = if let Some(target) = args.first().and_then(|token| parse_target(token)) {
        match resolve_job(ctx, msg, target, false, lang).await {
            Ok(job) => job,
            Err(error) => return error,
        }
    } else {
        match replied_job(ctx, msg, lang).await {
            Ok(job) => job,
            Err(error) => return error,
        }
    };
    format_benchmark(&job, lang)
}

async fn cmd_dld(ctx: &Context, msg: &Message, args: &[&str], lang: &str) -> String {
    let Some(target) = args.first().and_then(|token| parse_target(token)) else {
        return get_message(PNW_BAD_TARGET, lang);
    };
    let Some(host) = args.get(1).and_then(|token| parse_host(token)) else {
        return get_message(PNW_HOST_BAD, lang);
    };
    if matches!(target, Target::Nyaa(_)) {
        return get_message(PNW_BAD_TARGET, lang);
    }
    let job = match resolve_job(ctx, msg, target, true, lang).await {
        Ok(job) => job,
        Err(error) => return error,
    };
    if let Err(error) = skip_job_host(&job, host).await {
        return format_message(PNW_HOST_FAIL, lang, &[error]);
    }
    format_message(
        PNW_HOST_SKIPPED,
        lang,
        &[host.label().to_string(), job.job_id.to_string()],
    )
}

fn cmd_prohibit(args: &[&str], prohibit: bool, lang: &str) -> String {
    if let Some(user_id) = args.first().and_then(|token| parse_user_id(token)) {
        let result = if prohibit {
            pnwatcher::prohibit_user(user_id)
        } else {
            pnwatcher::allow_user(user_id)
        };
        return match result {
            Ok(_) if prohibit => format_message(PNW_PROHIBITED_USER, lang, &[user_id.to_string()]),
            Ok(_) => format_message(PNW_ALLOWED_USER, lang, &[user_id.to_string()]),
            Err(error) => format_message(PNW_STORE_FAIL, lang, &[error]),
        };
    }
    if let Some(server_id) = args.first().and_then(|token| parse_server_id(token)) {
        let result = if prohibit {
            pnwatcher::prohibit_server(server_id)
        } else {
            pnwatcher::allow_server(server_id)
        };
        return match result {
            Ok(_) if prohibit => format_message(PNW_PROHIBITED_SERVER, lang, &[server_id.to_string()]),
            Ok(_) => format_message(PNW_ALLOWED_SERVER, lang, &[server_id.to_string()]),
            Err(error) => format_message(PNW_STORE_FAIL, lang, &[error]),
        };
    }
    get_message(PNW_BAD_SUBJECT, lang)
}

async fn cmd_collect(ctx: &Context, msg: &Message, lightsout: bool, args: &[&str], lang: &str) {
    let Some(target) = args.first().and_then(|token| parse_target(token)) else {
        reply(ctx, msg, lightsout, &get_message(PNW_BAD_TARGET, lang)).await;
        return;
    };
    if matches!(target, Target::Nyaa(_)) {
        reply(ctx, msg, lightsout, &get_message(PNW_BAD_TARGET, lang)).await;
        return;
    }
    let job = match resolve_job(ctx, msg, target, false, lang).await {
        Ok(job) => job,
        Err(error) => {
            reply(ctx, msg, lightsout, &error).await;
            return;
        }
    };
    let candidates = [
        PathBuf::from("DB").join("work").join(job.job_id.to_string()).join("contents").join("subtitle.ass"),
        PathBuf::from("DB").join("saved_data").join(job.job_id.to_string()).join("subtitle.ass"),
    ];
    let Some(path) = candidates.into_iter().find(|path| path.exists()) else {
        reply(ctx, msg, lightsout, &format_message(PNW_COLLECT_MISSING, lang, &[job.job_id.to_string()])).await;
        return;
    };
    let Ok(bytes) = tokio::fs::read(&path).await else {
        reply(ctx, msg, lightsout, &format_message(PNW_COLLECT_MISSING, lang, &[job.job_id.to_string()])).await;
        return;
    };
    let filename = format!("subtitle-{}.ass", job.job_id);
    let attachment = CreateAttachment::bytes(bytes, filename);
    if lightsout {
        if let Ok(channel) = msg.author.create_dm_channel(ctx).await {
            let _ = channel
                .send_message(ctx, CreateMessage::new().add_file(attachment))
                .await;
            return;
        }
    }
    let _ = msg
        .channel_id
        .send_message(ctx, CreateMessage::new().add_file(attachment))
        .await;
}

async fn cmd_leave(ctx: &Context, msg: &Message, args: &[&str], lang: &str) -> String {
    let guild_id = if args.first().copied() == Some("/snx") {
        msg.guild_id.map(|id| id.get())
    } else {
        args.first().and_then(|token| parse_server_id(token))
    };
    let Some(guild_id) = guild_id else {
        return get_message(PNW_BAD_SERVER, lang);
    };
    match ctx.http.leave_guild(guild_id.into()).await {
        Ok(()) => format_message(PNW_LEFT, lang, &[guild_id.to_string()]),
        Err(error) => format_message(PNW_LEAVE_FAIL, lang, &[error.to_string()]),
    }
}

async fn cmd_info(ctx: &Context, msg: &Message, args: &[&str], lang: &str) -> String {
    let Some(kind) = args.first().copied() else {
        return get_message(PNW_BAD_INFO, lang);
    };
    if kind == "/b" {
        let encodes = match JobDb::new().await {
            Ok(db) => db.count_successful_encodes().await.unwrap_or(0),
            Err(_) => 0,
        };
        return format_message(
            PNW_INFO_BOT,
            lang,
            &[
                encodes.to_string(),
                format_uptime(pnwatcher::uptime_secs()),
            ],
        );
    }
    if kind == "/u" || kind.starts_with("/u/") {
        let user_id = parse_user_id(kind).unwrap_or(msg.author.id.get());
        let encodes = match JobDb::new().await {
            Ok(db) => db.count_encodes_by_author(user_id).await.unwrap_or(0),
            Err(_) => 0,
        };
        return format_message(
            PNW_INFO_USER,
            lang,
            &[
                user_id.to_string(),
                encodes.to_string(),
                permission_label(user_id),
            ],
        );
    }
    if kind == "/s" || kind.starts_with("/s/") {
        let Some(server_id) = parse_server_id(kind).or_else(|| msg.guild_id.map(|id| id.get())) else {
            return get_message(PNW_BAD_SERVER, lang);
        };
        let permitted = permitted_ids();
        let mut present = 0usize;
        for user_id in permitted {
            if ctx
                .http
                .get_member(server_id.into(), user_id.into())
                .await
                .is_ok()
            {
                present += 1;
            }
        }
        return format_message(
            PNW_INFO_SERVER,
            lang,
            &[server_id.to_string(), present.to_string()],
        );
    }
    get_message(PNW_BAD_INFO, lang)
}

fn cmd_lightsout(msg: &Message, lang: &str) -> String {
    match pnwatcher::toggle_lightsout(msg.author.id.get()) {
        Ok(true) => get_message(PNW_LIGHTS_ON, lang),
        Ok(false) => get_message(PNW_LIGHTS_OFF, lang),
        Err(error) => format_message(PNW_STORE_FAIL, lang, &[error]),
    }
}

async fn resolve_source(target: Target, lang: &str) -> Result<(String, Option<u64>, Option<u64>), String> {
    match target {
        Target::Nyaa(id) => Ok((pnwatcher::nyaa_download_link(id), Some(id), None)),
        Target::Job(id) => {
            let job = lookup_job(id, lang).await?;
            Ok((
                job.link.clone(),
                pnwatcher::nyaa_id_from_link(&job.link),
                snapshot_file_index(job.job_id as u64),
            ))
        }
        Target::Next | Target::Last => Err(get_message(PNW_BAD_TARGET, lang)),
    }
}

async fn resolve_job(
    ctx: &Context,
    msg: &Message,
    target: Target,
    ongoing_only: bool,
    lang: &str,
) -> Result<JobRow, String> {
    match target {
        Target::Job(id) => lookup_job(id, lang).await,
        Target::Nyaa(_) => Err(get_message(PNW_BAD_TARGET, lang)),
        Target::Next => wait_for_next_job(ctx, msg, ongoing_only, lang).await,
        Target::Last => resolve_last_job(ctx, msg, ongoing_only, lang).await,
    }
}

fn job_directory(job: &JobRow) -> PathBuf {
    if job.directory.trim().is_empty() {
        PathBuf::from("DB").join("work").join(job.job_id.to_string())
    } else {
        PathBuf::from(&job.directory)
    }
}

async fn skip_job_host(job: &JobRow, host: pnwatcher::Host) -> Result<(), String> {
    pnwatcher::write_skip_host(&job_directory(job), host).await?;
    let Some(snapshot) = pandora_toolchain::pnworker::snapshot::current() else {
        return Ok(());
    };
    let Some(queue) = snapshot.get("queue").and_then(|value| value.as_array()) else {
        return Ok(());
    };
    let parent = job.job_id.to_string();
    for child in queue {
        if child.get("batch_parent").and_then(|value| value.as_str()) != Some(parent.as_str()) {
            continue;
        }
        let Some(child_id) = child.get("job_id").and_then(|value| value.as_str()) else {
            continue;
        };
        pnwatcher::write_skip_host(
            &PathBuf::from("DB").join("work").join(child_id),
            host,
        )
        .await?;
    }
    Ok(())
}

async fn job_db() -> Result<JobDb, String> {
    let db = JobDb::new().await.map_err(|e| e.to_string())?;
    db.init_schema().await.map_err(|e| e.to_string())?;
    db.migrate().await.map_err(|e| e.to_string())?;
    Ok(db)
}

async fn thread_parent(ctx: &Context, channel_id: u64) -> Option<u64> {
    let channel = ctx.http.get_channel(channel_id.into()).await.ok()?;
    match channel {
        serenity::all::Channel::Guild(channel) if channel.thread_metadata.is_some() => {
            channel.parent_id.map(|id| id.get())
        }
        _ => None,
    }
}

const NEXT_JOB_WAIT: std::time::Duration = std::time::Duration::from_secs(180);
const NEXT_JOB_POLL: std::time::Duration = std::time::Duration::from_millis(500);

#[derive(Clone)]
struct ChannelScope {
    roots: Vec<u64>,
    scope: Vec<u64>,
}

// The command starts the wait. Jobs already in the channel are recorded, and the first job
// that shows up afterwards is the one `/nx/eq` selects.
//
// This channel's own rows are read on every poll. Asking Discord about recent jobs in other
// channels can take longer than a short encode, and `dld` or `kill` can no longer touch a job
// that has already finished.
async fn wait_for_next_job(
    ctx: &Context,
    msg: &Message,
    ongoing_only: bool,
    lang: &str,
) -> Result<JobRow, String> {
    let command_id = msg.id.get();
    let command_secs = pnwatcher::snowflake_secs(command_id);
    let channel_id = msg.channel_id.get();
    let mut scope = ChannelScope {
        roots: vec![channel_id],
        scope: vec![channel_id],
    };
    let mut db = job_db().await.ok();
    // Non-Discord ids are not ordered against the command message, so remember which of
    // those were already here. Discord jobs are ordered by their own message id instead.
    let mut seen = Vec::new();
    if let Some(db) = db.as_ref() {
        if let Ok(jobs) = channel_db_jobs(db, &scope).await {
            remember_prior_jobs(&mut seen, &jobs, command_id, command_secs);
        }
    }
    let deadline = tokio::time::Instant::now() + NEXT_JOB_WAIT;
    let mut polls = 0u32;
    let mut scope_ready = false;
    let mut wide_scan: Option<tokio::task::JoinHandle<Vec<JobRow>>> = None;
    loop {
        polls += 1;
        if db.is_none() {
            db = job_db().await.ok();
        }
        if let Some(db) = db.as_ref() {
            let mut jobs = channel_db_jobs(db, &scope).await.unwrap_or_default();
            merge_snapshot_jobs(db, &scope, &mut jobs).await;
            if let Some(job) = arrived_job(&jobs, ongoing_only, command_id, command_secs, &seen) {
                if let Some(scan) = wide_scan.take() {
                    scan.abort();
                }
                return Ok(job);
            }
        }
        // A finished wide scan can still name a thread job the active-thread list missed.
        // The scan runs beside this loop so it cannot delay the channel read above.
        if wide_scan.as_ref().is_some_and(|scan| scan.is_finished()) {
            if let Some(scan) = wide_scan.take() {
                if let Ok(jobs) = scan.await {
                    if let Some(job) = arrived_job(&jobs, ongoing_only, command_id, command_secs, &seen) {
                        return Ok(job);
                    }
                }
            }
        }
        // Thread and parent channels are added after the first look at this channel, and a
        // slow Discord reply is abandoned so it cannot hide a job already queued here.
        if !scope_ready || polls % 10 == 0 {
            if let Some(next) = refreshed_scope(ctx, msg).await {
                if let Some(db) = db.as_ref() {
                    if let Ok(jobs) = channel_db_jobs(db, &next).await {
                        remember_prior_jobs(&mut seen, &jobs, command_id, command_secs);
                    }
                }
                scope = next;
                scope_ready = true;
                if wide_scan.is_none() {
                    let ctx = ctx.clone();
                    let scope = scope.clone();
                    wide_scan = Some(tokio::spawn(async move {
                        let mut parents = std::collections::HashMap::new();
                        jobs_in_scope(&ctx, &scope, &mut parents).await.unwrap_or_default()
                    }));
                }
                continue;
            }
            scope_ready = true;
        }
        if tokio::time::Instant::now() >= deadline {
            if let Some(scan) = wide_scan.take() {
                scan.abort();
            }
            return Err(get_message(PNW_NO_CHANNEL_JOB, lang));
        }
        tokio::time::sleep(NEXT_JOB_POLL).await;
    }
}

// A Discord lookup that does not answer quickly is left for a later poll. The wait keeps
// reading the channels it already knows.
async fn refreshed_scope(ctx: &Context, msg: &Message) -> Option<ChannelScope> {
    tokio::time::timeout(std::time::Duration::from_secs(2), channel_scope(ctx, msg))
        .await
        .ok()
}

fn remember_prior_jobs(seen: &mut Vec<i64>, jobs: &[JobRow], command_id: u64, command_secs: i64) {
    for job in jobs {
        if job.response_id != 0 && job.job_id == job.response_id {
            continue;
        }
        if pnwatcher::job_sent_after(
            job.job_id,
            job.response_id,
            job.requested_at,
            command_id,
            command_secs,
            &[],
        ) {
            continue;
        }
        if !seen.contains(&job.job_id) {
            seen.push(job.job_id);
        }
    }
}

fn arrived_job(
    jobs: &[JobRow],
    ongoing_only: bool,
    command_id: u64,
    command_secs: i64,
    seen: &[i64],
) -> Option<JobRow> {
    let ids: Vec<i64> = jobs.iter().map(|job| job.job_id).collect();
    let eligible: Vec<bool> = jobs
        .iter()
        .map(|job| {
            next_job_ready(job, ongoing_only)
                && pnwatcher::job_sent_after(
                    job.job_id,
                    job.response_id,
                    job.requested_at,
                    command_id,
                    command_secs,
                    seen,
                )
        })
        .collect();
    let index = pnwatcher::pick_arrived(&ids, &[], &eligible)?;
    jobs.get(index).cloned()
}

// A job that arrived after the wait started. Batch episodes are spawned by a job that was
// already running, so they are not the next job somebody sent. A row with no Discord message
// waits until the live queue says whether it is one of those episodes.
fn next_job_ready(job: &JobRow, ongoing_only: bool) -> bool {
    if ongoing_only && !pnwatcher::job_open(job.archived, job.stage) {
        return false;
    }
    match batch_child(job.job_id as u64) {
        Some(true) => false,
        Some(false) => true,
        None if job.response_id == 0 && snapshot_live() => false,
        None => true,
    }
}

fn snapshot_live() -> bool {
    pandora_toolchain::pnworker::snapshot::current()
        .and_then(|snapshot| snapshot.get("queue").map(|queue| queue.is_array()))
        .unwrap_or(false)
}

fn batch_child(job_id: u64) -> Option<bool> {
    let snapshot = pandora_toolchain::pnworker::snapshot::current()?;
    let queue = snapshot.get("queue")?.as_array()?;
    let id = job_id.to_string();
    let item = queue.iter().find(|job| {
        job.get("job_id").and_then(|value| value.as_str()) == Some(id.as_str())
    })?;
    Some(
        item.get("batch_parent")
            .and_then(|value| value.as_str())
            .is_some(),
    )
}

// `/nx/pq` is the last job already in this channel. The channel's own rows are read before
// Discord is asked about threads or other channels: that lookup can outlast the upload, and
// `dld` or `kill` cannot touch a job that has already finished.
async fn resolve_last_job(
    ctx: &Context,
    msg: &Message,
    ongoing_only: bool,
    lang: &str,
) -> Result<JobRow, String> {
    let channel_id = msg.channel_id.get();
    let mut scope = ChannelScope {
        roots: vec![channel_id],
        scope: vec![channel_id],
    };
    let db = job_db().await?;
    let mut jobs = last_scope_jobs(&db, &scope).await?;
    if let Some(next) = refreshed_scope(ctx, msg).await {
        scope = next;
        if let Ok(wider) = last_scope_jobs(&db, &scope).await {
            jobs = wider;
        }
    }
    // A thread the active list missed. The wait is bounded so it cannot hide the job already
    // read from this channel.
    if let Some(wider) = bounded_scope_jobs(ctx, &scope).await {
        jobs = wider;
    }
    // The last job is the newest. kill and dld keep that to a job that is still open.
    if let Some(job) = pick_last_job(&jobs, ongoing_only) {
        return Ok(job);
    }
    if let Ok(job) = replied_job(ctx, msg, lang).await {
        let open = pnwatcher::job_open(job.archived, job.stage);
        if open || !ongoing_only {
            return Ok(job);
        }
    }
    Err(get_message(PNW_NO_CHANNEL_JOB, lang))
}

async fn last_scope_jobs(db: &JobDb, scope: &ChannelScope) -> Result<Vec<JobRow>, String> {
    let mut jobs = channel_db_jobs(db, scope).await?;
    merge_snapshot_jobs(db, scope, &mut jobs).await;
    jobs.sort_by(|left, right| {
        left.requested_at
            .cmp(&right.requested_at)
            .then(left.job_id.cmp(&right.job_id))
    });
    Ok(jobs)
}

fn pick_last_job(jobs: &[JobRow], ongoing_only: bool) -> Option<JobRow> {
    let flags: Vec<bool> = jobs
        .iter()
        .map(|job| pnwatcher::job_open(job.archived, job.stage))
        .collect();
    let index = pnwatcher::pick_last_index(&flags, ongoing_only)?;
    jobs.get(index).cloned()
}

// The wider scan asks Discord about recent jobs in other channels. A lookup that does not
// answer quickly is dropped, and the caller keeps the rows already read from this channel.
async fn bounded_scope_jobs(ctx: &Context, scope: &ChannelScope) -> Option<Vec<JobRow>> {
    let ctx = ctx.clone();
    let scope = scope.clone();
    tokio::time::timeout(std::time::Duration::from_secs(2), async move {
        let mut parents = std::collections::HashMap::new();
        jobs_in_scope(&ctx, &scope, &mut parents).await
    })
    .await
    .ok()
    .and_then(Result::ok)
}

async fn channel_scope(ctx: &Context, msg: &Message) -> ChannelScope {
    let channel_id = msg.channel_id.get();
    let mut roots = vec![channel_id];
    if let Some(parent) = thread_parent(ctx, channel_id).await {
        if !roots.contains(&parent) {
            roots.push(parent);
        }
    }
    let mut scope = roots.clone();
    if let Some(guild_id) = msg.guild_id {
        if let Ok(active) = ctx.http.get_guild_active_threads(guild_id).await {
            for thread in active.threads {
                let Some(parent) = thread.parent_id.map(|id| id.get()) else {
                    continue;
                };
                if roots.contains(&parent) && !scope.contains(&thread.id.get()) {
                    scope.push(thread.id.get());
                }
            }
        }
    }
    ChannelScope { roots, scope }
}

// Rows stored for the channels already in scope. This does not ask Discord, so `/nx/eq` can
// notice a job in the command channel while a wider lookup is still outstanding.
async fn channel_db_jobs(db: &JobDb, scope: &ChannelScope) -> Result<Vec<JobRow>, String> {
    let mut jobs = Vec::new();
    for id in &scope.scope {
        for job in db
            .get_channel_jobs(*id, false)
            .await
            .map_err(|e| e.to_string())?
        {
            push_job(&mut jobs, job);
        }
    }
    jobs.sort_by(|left, right| {
        left.requested_at
            .cmp(&right.requested_at)
            .then(left.job_id.cmp(&right.job_id))
    });
    Ok(jobs)
}

// A live queue row counts once the jobs table has it. Channels outside the known scope wait
// for the slower lookup; this path stays on the channels already named.
async fn merge_snapshot_jobs(db: &JobDb, scope: &ChannelScope, jobs: &mut Vec<JobRow>) {
    let Some(snapshot) = pandora_toolchain::pnworker::snapshot::current() else {
        return;
    };
    let Some(queue) = snapshot.get("queue").and_then(|value| value.as_array()) else {
        return;
    };
    for item in queue {
        let Some(job_id) = item
            .get("job_id")
            .and_then(|value| value.as_str())
            .and_then(|value| value.parse::<u64>().ok())
        else {
            continue;
        };
        if jobs.iter().any(|seen| seen.job_id as u64 == job_id) {
            continue;
        }
        let Some(job_channel) = item
            .get("channel_id")
            .and_then(|value| value.as_str())
            .and_then(|value| value.parse::<u64>().ok())
        else {
            continue;
        };
        if !scope.scope.contains(&job_channel) && !scope.roots.contains(&job_channel) {
            continue;
        }
        if let Ok(Some(job)) = db.get_job(job_id).await {
            push_job(jobs, job);
        }
    }
}

async fn jobs_in_scope(
    ctx: &Context,
    scope: &ChannelScope,
    parents: &mut std::collections::HashMap<u64, Option<u64>>,
) -> Result<Vec<JobRow>, String> {
    let db = job_db().await?;
    let mut jobs = channel_db_jobs(&db, scope).await?;
    // A thread the active-thread list missed still belongs here when its parent is this channel.
    for job in db.get_recent_jobs(200).await.map_err(|e| e.to_string())? {
        if job_in_scope(ctx, job.channel_id as u64, &scope.roots, &scope.scope, parents).await {
            push_job(&mut jobs, job);
        }
    }
    if let Some(snapshot) = pandora_toolchain::pnworker::snapshot::current() {
        if let Some(queue) = snapshot.get("queue").and_then(|value| value.as_array()) {
            for item in queue {
                let Some(job_id) = item.get("job_id").and_then(|value| value.as_str()).and_then(|value| value.parse::<u64>().ok()) else {
                    continue;
                };
                if jobs.iter().any(|seen| seen.job_id as u64 == job_id) {
                    continue;
                }
                let Some(job_channel) = item.get("channel_id").and_then(|value| value.as_str()).and_then(|value| value.parse::<u64>().ok()) else {
                    continue;
                };
                if !job_in_scope(ctx, job_channel, &scope.roots, &scope.scope, parents).await {
                    continue;
                }
                if let Some(job) = db.get_job(job_id).await.map_err(|e| e.to_string())? {
                    push_job(&mut jobs, job);
                }
            }
        }
    }
    jobs.sort_by(|left, right| left.requested_at.cmp(&right.requested_at).then(left.job_id.cmp(&right.job_id)));
    Ok(jobs)
}

fn push_job(jobs: &mut Vec<JobRow>, job: JobRow) {
    if !jobs.iter().any(|seen| seen.job_id == job.job_id) {
        jobs.push(job);
    }
}

async fn job_in_scope(
    ctx: &Context,
    channel_id: u64,
    roots: &[u64],
    scope: &[u64],
    parents: &mut std::collections::HashMap<u64, Option<u64>>,
) -> bool {
    if scope.contains(&channel_id) || roots.contains(&channel_id) {
        return true;
    }
    let parent = if let Some(parent) = parents.get(&channel_id) {
        *parent
    } else {
        let parent = thread_parent(ctx, channel_id).await;
        parents.insert(channel_id, parent);
        parent
    };
    parent.is_some_and(|parent| roots.contains(&parent))
}

async fn lookup_job(id: u64, lang: &str) -> Result<JobRow, String> {
    let db = job_db().await?;
    if let Some(job) = db.get_job(id).await.map_err(|e| e.to_string())? {
        return Ok(job);
    }
    db.get_job_by_response(id)
        .await
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format_message(PNW_NO_JOB, lang, &[id.to_string()]))
}

async fn replied_job(ctx: &Context, msg: &Message, lang: &str) -> Result<JobRow, String> {
    let referenced = if let Some(referenced) = msg.referenced_message.as_ref() {
        referenced.id.get()
    } else if let Some(reference) = msg.message_reference.as_ref() {
        reference.message_id.map(|id| id.get()).unwrap_or(0)
    } else {
        0
    };
    if referenced == 0 {
        return Err(get_message(PNW_BENCHMARK_NEED_REPLY, lang));
    }
    let _ = ctx;
    lookup_job(referenced, lang).await
}

fn snapshot_file_index(job_id: u64) -> Option<u64> {
    let snapshot = pandora_toolchain::pnworker::snapshot::current()?;
    snapshot
        .get("queue")?
        .as_array()?
        .iter()
        .find(|job| job.get("job_id").and_then(|v| v.as_str()) == Some(&job_id.to_string()))
        .and_then(|job| job.get("probe_file_index"))
        .and_then(|v| v.as_u64())
}

fn format_benchmark(job: &JobRow, lang: &str) -> String {
    let timings = job
        .timings
        .as_deref()
        .and_then(|raw| serde_json::from_str::<serde_json::Value>(raw).ok())
        .unwrap_or_else(|| serde_json::json!({}));
    let stamp = |name: &str| timings.get(name).and_then(|v| v.as_u64());
    let download = duration_between(stamp("Downloading").or(job.started_at.map(|v| v as u64)), stamp("Downloaded"));
    let encode = duration_between(stamp("Encoding"), stamp("Encoded"));
    let upload = duration_between(stamp("Uploading"), stamp("Uploaded").or(job.ended_at.map(|v| v as u64)));
    format_message(
        PNW_BENCHMARK,
        lang,
        &[
            job.job_id.to_string(),
            stage_label(job.stage).to_string(),
            download,
            encode,
            upload,
        ],
    )
}

fn duration_between(start: Option<u64>, end: Option<u64>) -> String {
    match (start, end) {
        (Some(start), Some(end)) if end >= start => format_uptime(end - start),
        (Some(start), None) => {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(start);
            format!("{}…", format_uptime(now.saturating_sub(start)))
        }
        _ => "—".to_string(),
    }
}

fn format_uptime(secs: u64) -> String {
    let hours = secs / 3600;
    let minutes = (secs % 3600) / 60;
    let seconds = secs % 60;
    if hours > 0 {
        format!("{hours}h {minutes}m {seconds}s")
    } else if minutes > 0 {
        format!("{minutes}m {seconds}s")
    } else {
        format!("{seconds}s")
    }
}

fn permission_label(user_id: u64) -> String {
    for (rank, name) in [
        (4, "Witch"),
        (3, "Upper"),
        (2, "Admin"),
        (1, "Fansubber"),
        (0, "Authorize"),
    ] {
        if has_level_at_least(user_id, rank) {
            return name.to_string();
        }
    }
    "none".to_string()
}

fn permitted_ids() -> Vec<u64> {
    let mut ids = Vec::new();
    for level in [
        "witch.pandora",
        "upper.pandora",
        "admin.pandora",
        "fansubber.pandora",
        "authorize.pandora",
    ] {
        for id in get_perm(perm_path(level)) {
            if let Ok(parsed) = id.trim().parse::<u64>() {
                if !ids.contains(&parsed) {
                    ids.push(parsed);
                }
            }
        }
    }
    ids
}

fn level_rank(name: &str) -> u8 {
    match name {
        "witch.pandora" => 4,
        "upper.pandora" => 3,
        "admin.pandora" => 2,
        "fansubber.pandora" => 1,
        "authorize.pandora" => 0,
        _ => u8::MAX,
    }
}
