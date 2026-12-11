use super::*;

pub async fn handle_job(ctx: &Context, command: &serenity::all::CommandInteraction) {
    let job_kind = match option_str(command, "type").and_then(parse_job_kind)
    {
        Some(k) => k,
        None => {
            command_error(ctx, command, "Error: `type` must be TL, TLC, or TS.").await;
            return;
        }
    };

    let episode = match positive_u32_option(ctx, command, "episode").await {
        Some(n) => n,
        None => return,
    };

    let attachment = match option_attachment(command, "subtitle") {
        Some(a) => a,
        None => {
            command_error(ctx, command, "Error: `subtitle` attachment is required.").await;
            return;
        }
    };

    let custom_commit = option_str(command, "commit").unwrap_or("").trim().to_string();
    let server_id = match command_server_id(ctx, command, "/job").await {
        Some(id) => id,
        None => return,
    };
    let (meta, owner_repo, repo_url) = match attached_repo(ctx, command, server_id, Some(episode)).await {
        Some(t) => t,
        None => return,
    };
    let name = meta.name.clone().unwrap_or_default();
    let owner = owner_repo.split('/').next().unwrap_or("").to_string();
    let (forgejo_base, api_key) = match forgejo_config(ctx, command, server_id).await {
        Some(t) => t,
        None => return,
    };
    let mut response_msg = match working_response(ctx, command, "Working…").await {
        Some(m) => m,
        None => return,
    };

    let attachment_bytes = match download_attachment(&attachment).await {
        Ok(b) => b,
        Err(e) => {
            edit_reply(ctx, &mut response_msg, EditMessage::new()
                .content(format!("Failed to download attachment: {}", e))).await;
            return;
        }
    };

    let job_id = response_msg.id.get();
    println!("[job] id={} kind={} episode={} attachment={} attachment_bytes={}",
        job_id,
        match job_kind { JobKind::TL => "TL", JobKind::TLC => "TLC", JobKind::TS => "TS" },
        episode,
        attachment.filename,
        attachment_bytes.len());
    let job_dir = format!("DB/saved_data/{}", job_id);
    if let Err(e) = tokio::fs::create_dir_all(&job_dir).await {
        edit_reply(ctx, &mut response_msg, EditMessage::new()
            .content(format!("Failed to create job dir: {}", e))).await;
        return;
    }
    let input_path = format!("{}/input.ass", job_dir);
    let output_path = format!("{}/output.ass", job_dir);

    let attachment_name = attachment.filename.to_lowercase();
    let (source_name, source_bytes) = if attachment_name.ends_with(".zip") {
        let extract_dir = format!("{}/extract", job_dir);
        if let Err(e) = tokio::fs::create_dir_all(&extract_dir).await {
            edit_reply(ctx, &mut response_msg, EditMessage::new()
                .content(format!("Failed to create extract dir: {}", e))).await;
            return;
        }
        match extract_zip_root_subtitle(&attachment_bytes, &PathBuf::from(&extract_dir), true).await {
            Ok(Some(src)) => {
                let name = src.file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("subtitle")
                    .to_string();
                match tokio::fs::read(&src).await {
                    Ok(b) => (name, b),
                    Err(e) => {
                        edit_reply(ctx, &mut response_msg, EditMessage::new()
                            .content(format!("Failed to read extracted subtitle: {}", e))).await;
                        return;
                    }
                }
            }
            Ok(None) => {
                edit_reply(ctx, &mut response_msg, EditMessage::new()
                    .content("Error: zip must contain exactly one subtitle file at the root.")).await;
                return;
            }
            Err(e) => {
                edit_reply(ctx, &mut response_msg, EditMessage::new()
                    .content(format!("Zip extraction failed: {}", e))).await;
                return;
            }
        }
    } else {
        (attachment.filename.clone(), attachment_bytes)
    };

    let mut warnings: Vec<String> = Vec::new();
    let ass_bytes = match ensure_ass(&source_name, &source_bytes).await {
        Ok(converted) => {
            if let Some(warning) = converted.warning {
                println!("[job] id={} converted={}", job_id, source_name);
                warnings.push(warning);
            }
            converted.bytes
        }
        Err(e) => {
            edit_reply(ctx, &mut response_msg, EditMessage::new()
                .content(format!("Error: {}", e))).await;
            return;
        }
    };
    if let Err(e) = tokio::fs::write(&input_path, &ass_bytes).await {
        edit_reply(ctx, &mut response_msg, EditMessage::new()
            .content(format!("Failed to write input: {}", e))).await;
        return;
    }
    println!("[job] id={} input_ass_bytes={}", job_id, ass_bytes.len());

    let title = if name.is_empty() { owner.clone() } else { format!("{} - {}", owner, name) };
    let wrap_style = server_wrap_style(server_id);
    let pnass_path = match get_pandora_env().get(PNASS) {
        Some(path) if !path.is_empty() => path.clone(),
        _ => {
            edit_reply(ctx, &mut response_msg, EditMessage::new()
                .content("Error: PNASS binary path is not set in DB/config/global/environment/env.pandora.")).await;
            return;
        }
    };
    let mut proto = Protocol::new(vec![1]);
    let result = run_tool(
        &pnass_path,
        PNASS_JOB,
        &HashMap::from([
            ("INPUT", PathValue::from(input_path.clone())),
            ("OUTPUT", PathValue::from(output_path.clone())),
            ("TITLE", PathValue::from(title)),
            ("WRAPSTYLE", PathValue::from(wrap_style)),
        ]),
        job_id,
        &mut proto,
        |data| {
            if data.get(0).and_then(|v| v.as_str()) == Some("4") {
                if let Some(line) = data.get(1).and_then(|v| v.as_str()) {
                    warnings.push(line.to_string());
                }
            }
            None
        },
    ).await;
    if !matches!(result, ToolResult::Success) {
        edit_reply(ctx, &mut response_msg, EditMessage::new()
            .content(format!("Failed to standardise ASS with pnass (warnings so far: {}).", warnings.len()))).await;
        return;
    }
    let output_bytes = match tokio::fs::read(&output_path).await {
        Ok(b) => b,
        Err(e) => {
            edit_reply(ctx, &mut response_msg, EditMessage::new()
                .content(format!("Failed to read output: {}", e))).await;
            return;
        }
    };
    println!("[job] id={} output_ass_bytes={} zip_threshold={}", job_id, output_bytes.len(), ASS_ZIP_THRESHOLD_BYTES);
    let (file_type_label, prefix, default_msg) = match job_kind {
        JobKind::TL  => ("TL",  "TL",  "Translation"),
        JobKind::TLC => ("TL",  "TLC", "Edit"),
        JobKind::TS  => ("TS",  "TS",  "Typeset"),
    };
    let commit_msg = if custom_commit.is_empty() {
        default_msg.to_string()
    } else {
        format!("[{}] {}", prefix, custom_commit)
    };
    let safe_name = name.replace('/', "-");
    let file_name = format!("{} - {} - E{:02}.ass",
        file_type_label, safe_name, episode);
    let folder = pad2(episode);
    let repo_path = format!("{}/{}", folder, file_name);

    let fg = match Forgejo::new(forgejo_base, api_key) {
        Ok(f) => f,
        Err(e) => {
            edit_reply(ctx, &mut response_msg, EditMessage::new()
                .content(format!("Forgejo init failed: {}", e))).await;
            return;
        }
    };
    match upsert_repo_ass(&fg, &owner_repo, &repo_path, &output_bytes, &commit_msg).await {
        Ok(uploaded_path) => {
            println!("[job] id={} uploaded_path={} raw_bytes={}", job_id, uploaded_path, output_bytes.len());
            let kind = match job_kind {
                JobKind::TL => "TL",
                JobKind::TLC => "TLC",
                JobKind::TS => "TS",
            };
            let embed = success_embed(command, COMMAND_JOB_COMPLETE)
                .description(format!("**{}** • {} `{:02}`", kind, command_message(command, FIELD_EPISODE), episode))
                .field(
                    command_message(command, FIELD_REPO),
                    format!("[{}]({})", owner_repo, repo_url),
                    true,
                )
                .field(
                    command_message(command, FIELD_PROVIDER),
                    JOB_PROVIDER,
                    true,
                )
                .field(
                    command_message(command, FIELD_FILE),
                    format!("`{}`", uploaded_path),
                    false,
                )
                .field(
                    command_message(command, FIELD_COMMIT),
                    format!("`{}`", commit_msg),
                    false,
                )
                .field(
                    command_message(command, FIELD_WARNINGS),
                    format_warnings_field(&warnings, command),
                    false,
                );
            edit_response_embed(ctx, &mut response_msg, embed).await;
        }
        Err(e) => {
            eprintln!("[job] id={} upload failed: {}", job_id, e);
            edit_reply(ctx, &mut response_msg, EditMessage::new()
                .content(fit_message(&format!("Upload failed: {}", e)))).await;
        }
    }
}
