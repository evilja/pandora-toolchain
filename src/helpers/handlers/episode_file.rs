use super::*;

// `/episode-file <episode>` — `/backup` with the link taken from the episode's `SOURCE.md` instead
// of typed out. The source is downloaded and uploaded to Drive untouched, and the job's embed ends
// on the Drive link as any backup's does.
//
// A pack is handled the way `/smartcode do` handles it: the file `/source` recorded is backed up
// straight away, and with none recorded the job lists the pack and asks in chat. That answer is
// written back into `SOURCE.md`, so neither command asks about the episode again.
pub async fn handle_episode_file(
    ctx: &Context,
    command: &serenity::all::CommandInteraction,
) -> Option<Job> {
    let episode = positive_u32_option(ctx, command, "episode").await?;
    let server_id = command_server_id(ctx, command, "/episode-file").await?;
    let (_meta, owner_repo, _repo_url) = attached_repo(ctx, command, server_id, Some(episode)).await?;
    let (forgejo_base, api_key) = forgejo_config(ctx, command, server_id).await?;
    let mut response_msg = working_response(ctx, command, "Working…").await?;

    let fg = match Forgejo::new(forgejo_base, api_key) {
        Ok(f) => f,
        Err(e) => {
            let _ = response_msg.edit(ctx, EditMessage::new()
                .content(format!("Repository connection failed: {}", e))).await;
            return None;
        }
    };
    let source_path = format!("{}/SOURCE.md", pad2(episode));
    let doc = match read_episode_source(&fg, &owner_repo, episode).await {
        Ok(Some(doc)) => doc,
        Ok(None) => {
            let _ = response_msg.edit(ctx, EditMessage::new()
                .content(format!("Episode {} has no source yet: `{}` does not exist. Set one with `/source`.",
                    episode, source_path))).await;
            return None;
        }
        Err(reason) => {
            let _ = response_msg.edit(ctx, EditMessage::new().content(reason)).await;
            return None;
        }
    };
    println!("[episode-file] episode {} of {} from {}", episode, owner_repo, display_source_link(&doc.link));

    let mut job = Job::new(
        command.user.id.get(),
        command.channel_id.get(),
        response_msg.id.get(),
        JobType::Backup,
        response_msg.id.get(),
        nyaaise(&doc.link),
        vec![],
        ctx.clone(),
        response_msg,
        read_lang(command.guild_id),
        command.guild_id.map(|g| g.get()),
    );
    match doc.probe {
        Some(probe) => {
            job.probe_job_id = Some(probe.job_id);
            job.probe_file_index = Some(probe.file_index);
            job.display_link = Some(format!(
                "{} • file #{}",
                display_source_link(&doc.link),
                probe.file_index
            ));
        }
        None => {
            job.pick_file_first();
            if job.pick_then.is_some() {
                job.pick_answer = Some(remember_picked_file(
                    fg,
                    owner_repo,
                    source_path,
                    doc.link.clone(),
                    job.job_id,
                    "Episode file source",
                ));
            }
        }
    }
    Some(job)
}
