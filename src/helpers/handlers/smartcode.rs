use super::*;
use pandora_toolchain::pnworker::core::PreviewRequest;
use pandora_toolchain::pnworker::preview::{
    DEFAULT_COOLDOWN_CS, select_shots_with_stamps_and_cooldown,
};

const MAX_PREVIEW_COOLDOWN_SECONDS: i64 = 3600;

pub async fn handle_smartcode(
    ctx: &Context,
    command: &serenity::all::CommandInteraction,
) -> Option<Job> {
    let mut response_msg = working_response(ctx, command, "Working…").await?;
    let encoder = credited_name(&command.user).await;
    let result =
        smartcode_merge_upload(ctx, command, &mut response_msg, "/smartcode", "smartcode", Some(encoder))
            .await?;

    let _ = response_msg.edit(ctx, EditMessage::new().content("...")).await;

    if let Err(error) = response_msg.react(ctx, '❌').await {
        // Not fatal — the job runs either way — but the ❌ is the only way to cancel it from
        // Discord, so silently not having one is worth a line.
        report_send_failure("cancel reaction", response_msg.channel_id.get(), &error);
    }

    let final_msg = match command.get_response(&ctx.http).await {
        Ok(m) => m,
        Err(_) => return None,
    };

    let mut job = Job::new(
        command.user.id.get(),
        command.channel_id.get(),
        final_msg.id.get(),
        JobType::Encode,
        final_msg.id.get(),
        nyaaise(&result.link),
        result.merged_bytes,
        ctx.clone(),
        final_msg,
        read_lang(command.guild_id),
        command.guild_id.map(|g| g.get()),
    );
    job.acix = build_acix_publish(ctx, command).await;
    // A season pack has no single "the" episode in it. When `/source` was given the pack and wrote down which
    // file this episode is, that file is encoded as a `Pancode` against the recorded probe — the
    // pack is named once and paged through. With nothing recorded the job lists the source itself
    // and asks in chat, which for a single-video torrent is no question at all.
    match result.probe {
        Some(probe) => {
            job.job_type = JobType::Pancode;
            job.probe_job_id = Some(probe.job_id);
            job.probe_file_index = Some(probe.file_index);
            job.display_link = Some(format!(
                "{} • file #{}",
                display_source_link(&result.link),
                probe.file_index
            ));
        }
        None => {
            job.pick_file_first();
            if job.pick_then.is_some() {
                job.pick_answer = Some(remember_picked_file(
                    result.fg,
                    result.owner_repo.clone(),
                    result.source_path.clone(),
                    result.link.clone(),
                    job.job_id,
                    "Smartcode source file",
                ));
            }
        }
    }
    job.smartcode_drive_name = Some(
        pandora_toolchain::pnworker::core::SmartcodeDriveName::new(
            &result.owner_repo,
            &result.gdrive_folder_local,
            result.episode,
        ),
    );
    job.gdrive_folder_global = Some(result.gdrive_folder_global);
    job.gdrive_folder_local = Some(result.gdrive_folder_local);
    Some(job)
}

// A pack named by `link:` is written into `SOURCE.md` before anyone knows which file of it the
// episode is, so the file the job then asks for has to be written back afterwards — otherwise
// every re-encode of the episode reads a bare link and asks the same question again. The job id
// goes in beside the index as it does for `/source`: while that job's work directory exists the
// next run adopts its `.torrent`, and once it is gone the link is fetched again.
//
// The wait ends by itself: the worker drops its end when the torrent turns out to hold one video,
// when nobody answers, and when the job is cancelled.
//
// `/episode-file` answers the same question about the same file, so it records its answer here too.
pub(super) fn remember_picked_file(
    fg: Forgejo,
    owner_repo: String,
    source_path: String,
    link: String,
    job_id: u64,
    commit_message: &'static str,
) -> tokio::sync::mpsc::UnboundedSender<u64> {
    let (answer, mut answered) = tokio::sync::mpsc::unbounded_channel::<u64>();
    tokio::spawn(async move {
        let Some(file_index) = answered.recv().await else {
            return;
        };
        let content = pandora_toolchain::lib::source_doc::compose(
            &display_source_link(&link),
            Some(ProbeRef { job_id, file_index }),
        );
        match fg
            .upsert_file(&owner_repo, &source_path, &base64_encode(&content), commit_message)
            .await
        {
            Ok(()) => println!("[smartcode] remembered file #{} in {}/{}", file_index, owner_repo, source_path),
            // The encode is already running on the right file; all a failure costs is being asked
            // again next time, so it is logged and nothing is shown.
            Err(e) => println!("[smartcode] could not remember file #{} in {}/{}: {}", file_index, owner_repo, source_path, e),
        }
    });
    answer
}

pub async fn handle_smartcode_preview(
    ctx: &Context,
    command: &serenity::all::CommandInteraction,
) -> Option<Job> {
    let mut response_msg = working_response(ctx, command, "Working…").await?;
    let result =
        smartcode_merge_upload(
            ctx,
            command,
            &mut response_msg,
            "/smartcode preview",
            "smartcode-preview",
            Some(credited_name(&command.user).await),
        )
            .await?;

    let tl = match load_preview_ass(response_msg.id.get(), "tl", &result.tl_bytes).await {
        Ok(script) => script,
        Err(e) => {
            let _ = response_msg
                .edit(
                    ctx,
                    EditMessage::new().content(format!("Failed to prepare TL preview file: {}", e)),
                )
                .await;
            return None;
        }
    };
    let ts = match result.ts_bytes.as_deref() {
        Some(bytes) => match load_preview_ass(response_msg.id.get(), "ts", bytes).await {
            Ok(script) => Some(script),
            Err(e) => {
                let _ = response_msg
                    .edit(
                        ctx,
                        EditMessage::new().content(format!("Failed to prepare TS preview file: {}", e)),
                    )
                    .await;
                return None;
            }
        },
        None => None,
    };
    let mut scripts = vec![&tl];
    if let Some(ts) = ts.as_ref() {
        scripts.push(ts);
    }
    let cooldown_seconds = match option_i64(command, "cooldown") {
        Some(seconds) if (0..=MAX_PREVIEW_COOLDOWN_SECONDS).contains(&seconds) => seconds as u64,
        Some(_) => {
            let _ = response_msg
                .edit(
                    ctx,
                    EditMessage::new().content(format!(
                        "Preview cooldown must be between 0 and {} seconds.",
                        MAX_PREVIEW_COOLDOWN_SECONDS
                    )),
                )
                .await;
            return None;
        }
        None => DEFAULT_COOLDOWN_CS / 100,
    };
    let selection = select_shots_with_stamps_and_cooldown(
        &scripts,
        ts.as_ref(),
        3,
        1000,
        cooldown_seconds * 100,
    );
    if selection.shots.is_empty() {
        let _ = response_msg
            .edit(
                ctx,
                EditMessage::new()
                    .content("Episode has no stamp marks and no typeset lines to preview."),
            )
            .await;
        return None;
    }

    let watermark_font = match command.guild_id {
        Some(guild_id) => resolve_preview_watermark_font_path(guild_id.get()).await,
        None => None,
    };

    let _ = response_msg
        .edit(ctx, EditMessage::new().content("..."))
        .await;
    if let Err(error) = response_msg.react(ctx, '❌').await {
        // Not fatal — the job runs either way — but the ❌ is the only way to cancel it from
        // Discord, so silently not having one is worth a line.
        report_send_failure("cancel reaction", response_msg.channel_id.get(), &error);
    }
    let final_msg = match command.get_response(&ctx.http).await {
        Ok(m) => m,
        Err(_) => return None,
    };

    let mut job = Job::new(
        command.user.id.get(),
        command.channel_id.get(),
        final_msg.id.get(),
        JobType::Preview,
        final_msg.id.get(),
        nyaaise(&result.link),
        result.merged_bytes,
        ctx.clone(),
        final_msg,
        read_lang(command.guild_id),
        command.guild_id.map(|g| g.get()),
    );
    job.preview = Some(PreviewRequest {
        shots: selection
            .shots
            .into_iter()
            .map(|shot| (shot.centiseconds, shot.label))
            .collect(),
        watermark_font,
        ranking_log: selection.ranking_log,
    });
    Some(job)
}

async fn load_preview_ass(job_id: u64, kind: &str, bytes: &[u8]) -> Result<SubstationAlpha, String> {
    let path = preview_temp_ass_path(job_id, kind);
    tokio::fs::write(&path, bytes)
        .await
        .map_err(|e| e.to_string())?;
    let script = SubstationAlpha::load(path.clone(), true).await;
    let _ = tokio::fs::remove_file(path).await;
    Ok(script)
}

fn preview_temp_ass_path(job_id: u64, kind: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    std::env::temp_dir().join(format!("pandora_preview_{}_{}_{}.ass", kind, job_id, nanos))
}

async fn build_acix_publish(
    ctx: &Context,
    command: &serenity::all::CommandInteraction,
) -> Option<pandora_toolchain::pnworker::core::AcixPublish> {
    let server_id = command.guild_id?.get();
    let channel_id = command.channel_id.get();
    let meta = read_channel_meta(server_id, channel_id);
    let template = read_server_acix_template(server_id)?;
    let name = meta.name.clone()?;
    let mal_id = meta.mal_id? as i64;
    let episode = positive_u32_option(ctx, command, "episode").await? as i64;
    let (season_num, episode_num) = if meta.kind.as_deref() == Some("Movie") {
        (None, None)
    } else {
        (Some(meta.season as i64), Some(episode))
    };
    let credits = pandora_toolchain::pnworker::core::AcixCredits {
        tl: acix_credit(&meta.tl),
        tlc: acix_credit(&meta.tlc),
        ts: acix_credit(&meta.ts),
        qc: acix_credit(&meta.qc),
    };
    Some(pandora_toolchain::pnworker::core::AcixPublish {
        name,
        mal_id,
        season_num,
        episode_num,
        template,
        extra: credits.extra(),
        credits: Some(credits),
        // Smartcode records the anime from AnimeciX's own catalog, so its MyAnimeList id resolves
        // there by definition and confirm keeps looking it up the way it always has.
        acix_id: None,
    })
}

fn acix_credit(value: &str) -> Option<String> {
    let value = value.trim();
    if value.is_empty() || value == "---" {
        None
    } else {
        Some(value.to_string())
    }
}
