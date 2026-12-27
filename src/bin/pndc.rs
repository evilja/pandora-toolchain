use serenity::{
    all::{ActivityData, ChannelType, CommandOptionType, ComponentInteraction, ComponentInteractionDataKind, Context, CreateEmbed, CreateMessage, EditInteractionResponse, EditMessage, GatewayIntents, Interaction, Message, OnlineStatus, Permissions, Ready},
    builder::{CreateActionRow, CreateCommand, CreateCommandOption, CreateInteractionResponse, CreateInteractionResponseMessage, CreateSelectMenu, CreateSelectMenuKind, CreateSelectMenuOption, EditChannel},
    prelude::*,
};
use pandora_toolchain::lib::p2p::nyaaise::{display_source_link, nyaaise, TorrentType};
use pandora_toolchain::pnworker::core::{
    DriveDeleteRequest, HalfJob, Job, JobClass, JobType, KeepRequest, KeycodeRequest, PickRequest,
};
use pandora_toolchain::pnworker::messages::{COMMAND_LIST, COMMAND_UPDATED, RESTART_PROGRESS};
use pandora_toolchain::pnworker::util::{CliParam, PathValue, ToolResult, run_tool};
use pandora_toolchain::pnworker::tools::PNASS_JOB;
use pandora_toolchain::pnworker::tools::PNASS_MERGE;
use pandora_toolchain::pnworker::tools::PNASS_MERGE_TL_ONLY;
use pandora_toolchain::pnworker::tools::PNASS_SPLIT_SIGNS;
use pandora_toolchain::lib::env::{
    core::{add_env, get_pandora_env, get_perm, remove_env, upsert_env},
    standard::{ENV_SEP, TOKEN, ANIMECIX},
};
use pandora_toolchain::lib::http::mal::{fetch_anime, AnimeMeta, AnimeKind};
use pandora_toolchain::lib::http::forgejo::{Forgejo, base64_encode, base64_encode_bytes};
use pandora_toolchain::lib::http::anisub::{AniSub, DEFAULT_FPS};
use pandora_toolchain::pnworker::core::pn_worker;
use pandora_toolchain::pnworker::keep::{
    configured_keyword_pool, normalize_pool_keyword, KEYWORD_POOL_PATH,
};
use pandora_toolchain::pnworker::worker_slots::{
    add_worker_slot, load_worker_slots, normalize_name, remove_worker_slot, WorkerSlotKind,
};
use pandora_toolchain::lib::env::standard::{PNASS, ANISUB, API_PORT, LINK_ENABLED};
use pandora_toolchain::libkagami::core::{SubstationAlpha, find_fonts_with_roots};
use pandora_toolchain::lib::protocol::core::Protocol;
use pandora_toolchain::lib::subs::{ensure_ass, is_subtitle_name};
use pandora_toolchain::lib::db::core::JobDb;
use tokio::io::AsyncWriteExt;
use tokio::sync::mpsc::{channel, Sender, Receiver};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use regex::Regex;
use reqwest;

#[path = "../helpers/pndc.rs"]
mod pndc_helpers;
use pndc_helpers::*;
#[path = "../helpers/handlers/mod.rs"]
mod handlers;
use handlers::*;

pub struct Handler {
    pub tx: Sender<JobClass>,
}

const ALL_LEVELS: &[&str] = &[
    "witch.pandora",
    "upper.pandora",
    "admin.pandora",
    "fansubber.pandora",
    "authorize.pandora",
];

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

fn has_level_at_least(id: u64, min_rank: u8) -> bool {
    ALL_LEVELS.iter().any(|lvl| {
        if level_rank(lvl) >= min_rank {
            let allowed = get_perm(perm_path(lvl));
            !allowed.is_empty() && allowed.contains(&id.to_string())
        } else {
            false
        }
    })
}

async fn keep_request_from_options(
    ctx: &Context,
    command: &serenity::all::CommandInteraction,
) -> Option<Option<KeepRequest>> {
    let keep = option_bool(command, "keep").unwrap_or(false);
    let keyword = option_trimmed(command, "keyword");
    if !keep && keyword.is_some() {
        command_error(ctx, command, "Error: `keyword` requires `keep:true`.").await;
        return None;
    }
    Some(if keep {
        Some(KeepRequest::new(keyword))
    } else {
        None
    })
}

async fn handle_encode_command(
    ctx: &Context,
    command: &serenity::all::CommandInteraction,
    tx: &Sender<JobClass>,
) {
    let Some((subcommand, _)) = subcommand_options(command) else {
        command_error(ctx, command, "Error: encode subcommand is required").await;
        return;
    };

    match subcommand {
        "do" | "keep" => {
            let torrent_url = match required_trimmed_option(ctx, command, "torrent", "Torrent URL").await {
                Some(url) => url,
                None => return,
            };
            // Several subtitles can only mean several episodes, so an archive is a batch whichever
            // subcommand it arrived through. A keep names one output and has no batch form.
            if subcommand == "do" && is_subtitle_archive(command) {
                handle_batch_link(ctx, command, tx, torrent_url).await;
                return;
            }
            if let Some(mut job) = handle_interaction(ctx, command, torrent_url).await {
                if subcommand == "keep" {
                    job.keep = Some(KeepRequest::new(option_trimmed(command, "keyword")));
                }
                // A torrent may be one episode or a pack of them, and only its file list says
                // which. The job lists it first and asks in chat when there is a choice to make.
                job.pick_file_first();
                tx.send(JobClass::Job(job)).await.unwrap();
            }
        }
        "link" => {
            let torrent_url = match required_trimmed_option(ctx, command, "torrent", "Torrent URL").await {
                Some(url) => url,
                None => return,
            };
            if let Some(mut job) = handle_gitcode(ctx, command, torrent_url).await {
                job.pick_file_first();
                tx.send(JobClass::Job(job)).await.unwrap();
            }
        }
        "key" => {
            let keywords_raw = match required_trimmed_option(ctx, command, "keywords", "keywords").await {
                Some(value) => value,
                None => return,
            };
            let keywords = keywords_raw
                .split(',')
                .map(|keyword| keyword.trim().to_string())
                .filter(|keyword| !keyword.is_empty())
                .collect::<Vec<_>>();
            if keywords.is_empty() {
                command_error(ctx, command, "Error: keywords must not be empty").await;
                return;
            }
            let attachment_bytes = match option_attachment(command, "subtitle") {
                Some(attachment) => match download_attachment(&attachment).await {
                    Ok(bytes) => bytes,
                    Err(e) => {
                        command_error(ctx, command, format!("Failed to download subtitle: {}", e)).await;
                        return;
                    }
                },
                None => Vec::new(),
            };
            let response_msg = match working_response(ctx, command, "...").await {
                Some(message) => message,
                None => return,
            };
            if let Err(error) = response_msg.react(ctx, '❌').await {
                report_send_failure("cancel reaction", response_msg.channel_id.get(), &error);
            }
            let mut job = Job::new(
                command.user.id.get(),
                command.channel_id.get(),
                response_msg.id.get(),
                JobType::Keycode,
                response_msg.id.get(),
                TorrentType::Link("keycode".to_string()),
                attachment_bytes,
                ctx.clone(),
                response_msg,
                read_lang(command.guild_id),
                command.guild_id.map(|guild| guild.get()),
            );
            job.keycode = Some(KeycodeRequest { keywords });
            tx.send(JobClass::Job(job)).await.unwrap();
        }
        other => command_error(ctx, command, format!("Unknown encode subcommand `{}`.", other)).await,
    }
}

async fn handle_lspool(ctx: &Context, command: &serenity::all::CommandInteraction) {
    let pool = configured_keyword_pool();
    let page_size = 20usize;
    let total_pages = (pool.len() + page_size - 1) / page_size;
    let requested = option_i64(command, "page").unwrap_or(1).max(1) as usize;
    let page = requested.min(total_pages).max(1);
    let start = (page - 1) * page_size;
    let lines = pool
        .iter()
        .enumerate()
        .skip(start)
        .take(page_size)
        .map(|(idx, keyword)| format!("`{}` `{}`", idx + 1, keyword))
        .collect::<Vec<_>>();
    let body = if lines.is_empty() {
        "Keyword pool is empty.".to_string()
    } else {
        format!("Keyword pool page {}/{}:\n{}", page, total_pages, lines.join("\n"))
    };
    command
        .create_response(
            ctx,
            CreateInteractionResponse::Message(
                CreateInteractionResponseMessage::new()
                    .embed(info_embed(command, COMMAND_LIST).description(body))
                    .ephemeral(true),
            ),
        )
        .await
        .ok();
}

async fn handle_touchpool(ctx: &Context, command: &serenity::all::CommandInteraction) {
    let keyword = match option_trimmed(command, "keyword").and_then(|s| normalize_pool_keyword(&s)) {
        Some(keyword) => keyword,
        None => {
            command_error(ctx, command, "Error: `keyword` must be 1-48 chars: letters, numbers, `_`, or `-`.").await;
            return;
        }
    };
    let mut pool = configured_keyword_pool();
    if pool.iter().any(|k| k == &keyword) {
        command_error(ctx, command, format!("`{}` is already in the keyword pool.", keyword)).await;
        return;
    }
    pool.push(keyword.clone());
    if let Err(e) = write_keyword_pool(&pool) {
        command_error(ctx, command, format!("Failed to write keyword pool: {}", e)).await;
        return;
    }
    command
        .create_response(
            ctx,
            CreateInteractionResponse::Message(
                CreateInteractionResponseMessage::new()
                    .embed(success_embed(command, COMMAND_UPDATED)
                        .description(format!("Added keyword pool entry `{}`.", keyword)))
                    .ephemeral(true),
            ),
        )
        .await
        .ok();
}

async fn handle_rmpool(ctx: &Context, command: &serenity::all::CommandInteraction) {
    let keyword = match option_trimmed(command, "keyword").and_then(|s| normalize_pool_keyword(&s)) {
        Some(keyword) => keyword,
        None => {
            command_error(ctx, command, "Error: `keyword` is required.").await;
            return;
        }
    };
    let mut pool = configured_keyword_pool();
    let before = pool.len();
    pool.retain(|k| k != &keyword);
    if pool.len() == before {
        command_error(ctx, command, format!("No keyword pool entry `{}` exists.", keyword)).await;
        return;
    }
    if let Err(e) = write_keyword_pool(&pool) {
        command_error(ctx, command, format!("Failed to write keyword pool: {}", e)).await;
        return;
    }
    command
        .create_response(
            ctx,
            CreateInteractionResponse::Message(
                CreateInteractionResponseMessage::new()
                    .embed(success_embed(command, COMMAND_UPDATED)
                        .description(format!("Removed keyword pool entry `{}`.", keyword)))
                    .ephemeral(true),
            ),
        )
        .await
        .ok();
}

async fn worker_slot_kind_from_command(
    ctx: &Context,
    command: &serenity::all::CommandInteraction,
) -> Option<WorkerSlotKind> {
    let raw = match option_trimmed(command, "type") {
        Some(raw) => raw,
        None => {
            command_error(ctx, command, "Error: `type` is required.").await;
            return None;
        }
    };
    match WorkerSlotKind::parse(&raw) {
        Some(kind) => Some(kind),
        None => {
            command_error(ctx, command, "Error: `type` must be `download`, `preview`, or `upload`.").await;
            None
        }
    }
}

async fn handle_lsworker(ctx: &Context, command: &serenity::all::CommandInteraction) {
    let cfg = load_worker_slots().await;
    let mut lines = Vec::new();
    for kind in [WorkerSlotKind::Download, WorkerSlotKind::Probe, WorkerSlotKind::Upload] {
        lines.push(format!("**{}**", kind.label()));
        for (idx, name) in cfg.slots(kind).iter().enumerate() {
            lines.push(format!(
                "`{}` `{}` (`{}-{}` / `pn-{}-{}`)",
                idx + 1,
                name,
                kind.worker_prefix(),
                name,
                kind.label(),
                name
            ));
        }
    }
    command
        .create_response(
            ctx,
            CreateInteractionResponse::Message(
                CreateInteractionResponseMessage::new()
                    .embed(info_embed(command, COMMAND_LIST).description(lines.join("\n")))
                    .ephemeral(true),
            ),
        )
        .await
        .ok();
}

// The boot section of `/lsnode`: every node that has a profile bound to it, whether it has
// registered or not. A node that has never come up appears nowhere else on this screen, and it is
// the one an operator most needs to see — a machine that was rented and never arrived is invisible
// in a roster built out of registrations.
//
// Nothing here is a second opinion: the blocking reasons come from the manager's own eligibility
// predicate, so what is printed is what the scheduler decided.
fn boot_lines() -> Vec<String> {
    use pandora_toolchain::pnworker::boot::{manager, profile};

    let states = manager::states();
    let broken: Vec<String> = profile::load_all()
        .into_iter()
        .filter_map(|loaded| loaded.err())
        .collect();
    if states.is_empty() && broken.is_empty() {
        return Vec::new();
    }
    let settings = manager::settings();
    let mut lines = vec![String::new(), "**Boot profiles**".to_string()];
    if !settings.enabled {
        // Every other symptom of this is a binding that simply never runs, which reads exactly like
        // a profile that does not work.
        lines.push(
            "⚠️ `link_boot_enabled` is off — bindings below are recorded but nothing is booted."
                .to_string(),
        );
    }
    for broken in broken {
        lines.push(format!("⚠️ a profile could not be read: {broken}"));
    }
    for state in states {
        let status = state
            .status
            .as_ref()
            .map(|s| s.label())
            .unwrap_or_else(|| "never booted".to_string());
        lines.push(format!(
            "🥾 `{}` → `{}`{} — {}",
            state.binding.node,
            state.binding.profile,
            if state.binding.expected_encoders.is_empty() {
                String::new()
            } else {
                format!(" ({})", state.binding.expected_encoders.join(", "))
            },
            status
        ));
        // Only reasons an operator can act on. "It is already registered" is the healthy case and
        // saying so under every working node would bury the ones that are stuck.
        if let Some(blocked) = &state.blocked {
            if !matches!(
                blocked,
                manager::Ineligible::AlreadyOnline | manager::Ineligible::AlreadyBooting
            ) {
                lines.push(format!(
                    "   ↳ will not boot: {}",
                    blocked.describe()
                ));
            }
        }
    }
    lines
}

async fn handle_lsnode(ctx: &Context, command: &serenity::all::CommandInteraction) {
    use pandora_toolchain::pnworker::link::board;

    let settings = board::settings();
    let roster = board::roster();
    let mut lines = Vec::new();
    if settings.orchestrator {
        // The single most important thing on this screen for such a deployment: on an ordinary
        // coordinator an empty or drained roster costs throughput, and here it stops everything.
        lines.push(
            "🎛️ Orchestrator mode — this coordinator downloads no video and runs no encodes; every job waits for a node."
                .to_string(),
        );
    }
    if !settings.enabled {
        lines.push("⚠️ `link_enabled` is off — nothing is offloaded.".to_string());
    }
    if let Some(only) = settings.only_node.as_deref() {
        lines.push(format!("⚠️ Offload is limited to `{}`.", only));
    }
    if roster.is_empty() {
        lines.push(if settings.orchestrator {
            "❗ No nodes have registered, so nothing can run at all.".to_string()
        } else {
            "No nodes have registered.".to_string()
        });
    }
    for (node, jobs) in roster {
        let alive = board::is_alive(&node, settings.lease_timeout_secs);
        let marker = if node.drain {
            "🚫"
        } else if alive {
            "✅"
        } else {
            "❌"
        };
        let held = if jobs.is_empty() {
            "idle".to_string()
        } else {
            jobs.iter()
                .map(|id| format!("`{}`", id))
                .collect::<Vec<_>>()
                .join(", ")
        };
        lines.push(format!(
            "{} `{}`{} — {}, {} thread(s), max `{}`, encoders `{}`, build `{}`, seen `{}s` ago, {}{}",
            marker,
            node.name,
            // The group is shown beside the node rather than instead of it: the whole point of
            // grouping is that the jobs read as one worker while the machines stay separate here.
            node.group
                .as_deref()
                .map(|group| format!(" → `lnk-{}`", group))
                .unwrap_or_default(),
            node.purpose.label(),
            node.threads,
            node.max_jobs,
            if node.encoders.is_empty() { "none".to_string() } else { node.encoders.join(",") },
            node.build,
            board::seconds_since_seen(&node),
            held,
            if node.drain { " • draining" } else { "" },
        ));
        // A reservation is invisible in every other symptom it produces — the node simply stops
        // being offered work and looks idle — so it is named here, beside the machine it applies
        // to, and marked when it belongs to a guild other than the one asking.
        if let Some(reserved) = node.reserved_for {
            let mine = command.guild_id.map(|guild| guild.get()) == Some(reserved);
            lines.push(format!(
                "🔒 `{}` — reserved for {}",
                node.name,
                if mine {
                    "this server".to_string()
                } else {
                    format!("server `{}`", reserved)
                }
            ));
        }
        // A drain the coordinator decided on rather than an operator. Without the reason beside
        // it, a node that took itself out of rotation reads exactly like one somebody drained
        // before a deploy and forgot about — and the fix for the two is not the same.
        if let Some(reason) = &node.drain_reason {
            lines.push(format!("🚫 `{}` — {}", node.name, reason));
        }
        // A node that could not run a migration still takes work and still looks healthy, so the
        // only place this surfaces at all is here. It is indented under its node rather than
        // collected at the bottom, because which machine failed is the whole of the information.
        if let Some(error) = &node.migration_error {
            lines.push(format!("⚠️ `{}` — migration failed: {}", node.name, error));
        }
    }
    lines.extend(boot_lines());
    // A node one build behind is mid-update and resolves itself; one that stays behind is stuck,
    // and the coordinator's own build is what an operator compares against to tell them apart.
    let release = board::local_release();
    lines.push(format!(
        "\nCoordinator: build `{}` @{}{}",
        release.build,
        pandora_toolchain::lib::release::short_commit(&release.commit, 8),
        if release.reset { " • forced (nodes reset onto it)" } else { "" },
    ));
    command
        .create_response(
            ctx,
            CreateInteractionResponse::Message(
                CreateInteractionResponseMessage::new()
                    .embed(info_embed(command, COMMAND_LIST).description(lines.join("\n")))
                    .ephemeral(true),
            ),
        )
        .await
        .ok();
}

async fn handle_drainnode(ctx: &Context, command: &serenity::all::CommandInteraction) {
    use pandora_toolchain::pnworker::link::board;

    let Some(name) = option_trimmed(command, "name") else {
        command_error(ctx, command, "Error: `name` is required.").await;
        return;
    };
    // Absent means "start draining"; the flag is there to undo it without a second command.
    let drain = option_bool(command, "drain").unwrap_or(true);
    if !board::set_drain(&name, drain) {
        command_error(ctx, command, format!("No node `{}` has registered.", name)).await;
        return;
    }
    let description = if drain {
        format!("`{}` is draining: it finishes what it holds and is offered nothing further.", name)
    } else {
        format!("`{}` is taking work again.", name)
    };
    command
        .create_response(
            ctx,
            CreateInteractionResponse::Message(
                CreateInteractionResponseMessage::new()
                    .embed(success_embed(command, COMMAND_UPDATED).description(description))
                    .ephemeral(true),
            ),
        )
        .await
        .ok();
}

// `/teenode` — several machines, one worker name. A farm of interchangeable nodes was previously
// as many worker names as there were boxes, so a job embed named a machine nobody had heard of and
// a console's worker column was a list of hostnames. Grouping renames only what the job reports:
// the roster, the leases, the purposes and the scheduler keep every node separate, which is what
// makes draining or removing one of them still mean one of them.
async fn handle_teenode(ctx: &Context, command: &serenity::all::CommandInteraction) {
    use pandora_toolchain::pnworker::link::board;

    let Some(name) = option_trimmed(command, "name") else {
        command_error(ctx, command, "Error: `name` is required.").await;
        return;
    };
    let group = option_trimmed(command, "group");
    let applied = match board::set_group(&name, group.as_deref()) {
        Ok(applied) => applied,
        Err(e) => {
            command_error(ctx, command, format!("Error: {}", e)).await;
            return;
        }
    };
    let description = match applied {
        Some(group) => {
            let members = board::roster()
                .into_iter()
                .filter(|(node, _)| node.group.as_deref() == Some(group.as_str()))
                .map(|(node, _)| format!("`{}`", node.name))
                .collect::<Vec<_>>();
            format!(
                "`{}` now reports its work as `lnk-{}`. The group is {}. They stay separate everywhere else — each holds its own leases and is drained, removed and scheduled on its own name.",
                name,
                group,
                members.join(", ")
            )
        }
        None => format!("`{}` is ungrouped: its work reports as `lnk-{}` again.", name, name),
    };
    command
        .create_response(
            ctx,
            CreateInteractionResponse::Message(
                CreateInteractionResponseMessage::new()
                    .embed(success_embed(command, COMMAND_UPDATED).description(description))
                    .ephemeral(true),
            ),
        )
        .await
        .ok();
}

// `/limit` — a node that works for one guild and nobody else. A machine somebody contributed for
// their own releases was, until now, part of one undifferentiated pool: the scheduler picked the
// freest box for whatever came next, and the only way to narrow that was `link_only_node`, which is
// cluster-wide and stops every other node taking anything. Reserving lives on the coordinator's roster
// rather than in the node's own config on purpose — a node cannot decide who it serves, or a box
// could be redirected by editing a file on it.
async fn handle_limit(ctx: &Context, command: &serenity::all::CommandInteraction) {
    use pandora_toolchain::pnworker::link::board;

    let Some(name) = option_trimmed(command, "name") else {
        command_error(ctx, command, "Error: `name` is required.").await;
        return;
    };
    let clear = command
        .data
        .options
        .iter()
        .find(|option| option.name == "clear")
        .and_then(|option| option.value.as_bool())
        .unwrap_or(false);
    // The guild the command was used in is the reservation; there is no field for naming another,
    // because an id typed by hand is one nobody can check and a node quietly reserved to the wrong
    // guild simply stops taking work with no error anywhere.
    let server = match (clear, command.guild_id) {
        (true, _) => None,
        (false, Some(guild)) => Some(guild.get()),
        (false, None) => {
            command_error(
                ctx,
                command,
                "Error: use this in the server the node should work for, or pass `clear: true`.",
            )
            .await;
            return;
        }
    };
    let applied = match board::set_reserved(&name, server) {
        Ok(applied) => applied,
        Err(e) => {
            command_error(ctx, command, format!("Error: {}", e)).await;
            return;
        }
    };
    let description = match applied {
        Some(guild) => format!(
            "`{}` now works for this server only (`{}`). Jobs from anywhere else will not be offered to it, and will run here or on another node exactly as they did before. This server keeps using every other free node as well — the reservation is one-way. Its running leases are unaffected.",
            name, guild
        ),
        None => format!(
            "`{}` is no longer reserved: it takes work from every server again.",
            name
        ),
    };
    command
        .create_response(
            ctx,
            CreateInteractionResponse::Message(
                CreateInteractionResponseMessage::new()
                    .embed(success_embed(command, COMMAND_UPDATED).description(description))
                    .ephemeral(true),
            ),
        )
        .await
        .ok();
}

async fn handle_rmnode(ctx: &Context, command: &serenity::all::CommandInteraction) {
    use pandora_toolchain::pnworker::link::board;

    let Some(name) = option_trimmed(command, "name") else {
        command_error(ctx, command, "Error: `name` is required.").await;
        return;
    };
    if !board::remove_node(&name) {
        command_error(ctx, command, format!("No node `{}` has registered.", name)).await;
        return;
    }
    command
        .create_response(
            ctx,
            CreateInteractionResponse::Message(
                CreateInteractionResponseMessage::new()
                    .embed(success_embed(command, COMMAND_UPDATED).description(format!(
                        "Removed `{}` from the roster. It registers again within half a minute unless its token is revoked with `/rmtoken`, which is the point — this clears a stale entry, it does not turn a node off. Use `/drainnode` for that. Any job it still holds is reclaimed when its lease expires.",
                        name
                    )))
                    .ephemeral(true),
            ),
        )
        .await
        .ok();
}

async fn handle_touchworker(ctx: &Context, command: &serenity::all::CommandInteraction) {
    let Some(kind) = worker_slot_kind_from_command(ctx, command).await else {
        return;
    };
    let name = match option_trimmed(command, "name") {
        Some(raw) => match normalize_name(&raw) {
            Ok(name) => name,
            Err(e) => {
                command_error(ctx, command, format!("Error: {}", e)).await;
                return;
            }
        },
        None => {
            command_error(ctx, command, "Error: `name` is required.").await;
            return;
        }
    };
    match add_worker_slot(kind, &name).await {
        Ok(count) => {
            command
                .create_response(
                    ctx,
                    CreateInteractionResponse::Message(
                        CreateInteractionResponseMessage::new()
                            .embed(success_embed(command, COMMAND_UPDATED).description(format!(
                                "Added {} worker `{}`. {} slot(s) configured.",
                                kind.label(),
                                name,
                                count
                            )))
                            .ephemeral(true),
                    ),
                )
                .await
                .ok();
        }
        Err(e) => command_error(ctx, command, format!("Error: {}", e)).await,
    }
}

async fn handle_rmworker(ctx: &Context, command: &serenity::all::CommandInteraction) {
    let Some(kind) = worker_slot_kind_from_command(ctx, command).await else {
        return;
    };
    let selector = match option_trimmed(command, "name") {
        Some(raw) => raw,
        None => {
            command_error(ctx, command, "Error: `name` is required.").await;
            return;
        }
    };
    match remove_worker_slot(kind, &selector).await {
        Ok(name) => {
            command
                .create_response(
                    ctx,
                    CreateInteractionResponse::Message(
                        CreateInteractionResponseMessage::new()
                            .embed(success_embed(command, COMMAND_UPDATED)
                                .description(format!("Removed {} worker `{}`.", kind.label(), name)))
                            .ephemeral(true),
                    ),
                )
                .await
                .ok();
        }
        Err(e) => command_error(ctx, command, format!("Error: {}", e)).await,
    }
}

fn write_keyword_pool(pool: &[String]) -> Result<(), String> {
    if let Some(parent) = Path::new(KEYWORD_POOL_PATH).parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let mut clean = pool
        .iter()
        .filter_map(|s| normalize_pool_keyword(s))
        .collect::<Vec<_>>();
    clean.sort();
    clean.dedup();
    let mut out = clean.join("\n");
    if !out.is_empty() {
        out.push('\n');
    }
    std::fs::write(KEYWORD_POOL_PATH, out).map_err(|e| e.to_string())
}

const COMMAND_RANKS_PATH: &str = "DB/config/global/environment/command_ranks.pandora";

const DEFAULT_COMMAND_RANKS: &[(&str, u8)] = &[
    ("encode", 0),
    ("studio", 0),
    ("subs", 0),
    ("caramel-analysis", 0),
    ("caramel-analysis-encode", 4),
    ("backup", 0),
    ("episode-file", 0),
    ("distribute", 0),
    ("backupall", 0),
    ("smartcode", 0),
    ("merge", 0),
    ("release", 0),
    ("source", 0),
    ("smartlist", 0),
    ("watch", 1),
    ("tutorial", 0),
    ("attribute", 0),
    ("alias", 0),
    ("get", 0),
    ("job", 0),
    ("!enc", 0),
    ("attach", 1),
    ("init", 1),
    ("detach", 1),
    ("link", 1),
    ("font", 1),
    ("cfont", 1),
    ("!ts", 1),
    ("destruct", 2),
    ("hearts", 2),
    ("workers", 2),
    ("configure", 2),
    ("edit", 2),
    ("touchwatermark", 2),
    ("touchlogo", 2),
    ("readmebase", 2),
    ("touchapi", 2),
    ("touchtranslation", 2),
    ("gettranslation", 2),
    ("touchtranslationall", 2),
    ("gettranslationall", 2),
    ("auth", 2),
    ("rm", 2),
    ("gitsync", 3),
    ("gitforce", 3),
    ("gitquery", 3),
    ("restart", 3),
    ("build-ffmpeg", 4),
    ("gentoken", 3),
    ("genwitchtoken", 4),
    ("signature", 4),
    ("exportdrive", 4),
    ("keyvault", 4),
    ("lstoken", 3),
    ("rmtoken", 3),
    ("touchflavor", 4),
    ("lsflavor", 4),
    ("rmflavor", 4),
    ("touchpool", 4),
    ("lspool", 4),
    ("rmpool", 4),
    ("lsnode", 4),
    ("drainnode", 4),
    ("rmnode", 4),
    ("teenode", 4),
    ("limit", 4),
    ("touchworker", 4),
    ("lsworker", 4),
    ("rmworker", 4),
    ("catlogs", 4),
    ("refreshcache", 2),
    ("lsauth", 3),
    ("acixconfirm", 4),
    ("acixunpublish", 4),
    ("akiraconfirm", 4),
    ("openanimeconfirm", 4),
    ("anizmconfirm", 4),
    ("publish", 4),
    ("touchintro", 4),
    ("touchoutro", 4),
    ("changerank", 4),
    ("fontcheck", 4),
];

fn public_command(part: &str) -> bool {
    matches!(part, "help" | "providers" | "tutorial")
}

fn parse_command_ranks(contents: &str) -> HashMap<String, u8> {
    let mut ranks = HashMap::new();
    for line in contents.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if let Some((key, value)) = line.split_once(ENV_SEP) {
            if let Ok(rank) = value.trim().parse::<u8>() {
                if rank <= 4 {
                    ranks.insert(key.trim().to_string(), rank);
                }
            }
        }
    }
    ranks
}

fn write_command_ranks(ranks: &HashMap<String, u8>) -> Result<(), String> {
    if let Some(parent) = Path::new(COMMAND_RANKS_PATH).parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let mut out = String::new();
    let mut written = HashSet::new();
    for (name, _) in DEFAULT_COMMAND_RANKS {
        if let Some(rank) = ranks.get(*name) {
            out.push_str(&format!("{}{}{}\n", name, ENV_SEP, rank));
            written.insert((*name).to_string());
        }
    }
    let mut extra = ranks.keys()
        .filter(|name| !written.contains(*name))
        .cloned()
        .collect::<Vec<_>>();
    extra.sort();
    for name in extra {
        if let Some(rank) = ranks.get(&name) {
            out.push_str(&format!("{}{}{}\n", name, ENV_SEP, rank));
        }
    }
    std::fs::write(COMMAND_RANKS_PATH, out).map_err(|e| e.to_string())
}

fn ensure_command_ranks_file() -> HashMap<String, u8> {
    let existing = std::fs::read_to_string(COMMAND_RANKS_PATH).unwrap_or_default();
    let mut ranks = parse_command_ranks(&existing);
    let mut changed = existing.is_empty();
    for (name, rank) in DEFAULT_COMMAND_RANKS {
        if !ranks.contains_key(*name) {
            ranks.insert((*name).to_string(), *rank);
            changed = true;
        }
    }
    if changed {
        if let Err(e) = write_command_ranks(&ranks) {
            eprintln!("Failed to write command rank file: {}", e);
        }
    }
    ranks
}

fn set_command_rank(name: &str, rank: u8) -> Result<(), String> {
    if rank > 4 {
        return Err("rank must be between 0 and 4".to_string());
    }
    if !DEFAULT_COMMAND_RANKS.iter().any(|(cmd, _)| *cmd == name) {
        return Err(format!("unknown ranked command `{}`", name));
    }
    let mut ranks = ensure_command_ranks_file();
    ranks.insert(name.to_string(), rank);
    write_command_ranks(&ranks)
}

fn min_rank_for_command(part: &str) -> u8 {
    ensure_command_ranks_file().get(part).copied().unwrap_or(u8::MAX)
}

fn is_authorized(part: &str, id: u64) -> bool {
    if public_command(part) { return true; }
    let min_rank = min_rank_for_command(part);
    if min_rank == u8::MAX { return false; }
    has_level_at_least(id, min_rank)
}

fn user_blocked_from_bot(user_id: u64, guild_id: Option<serenity::all::GuildId>) -> bool {
    pandora_toolchain::lib::pnwatcher::blocked(
        user_id,
        guild_id.map(|id| id.get()),
        has_level_at_least(user_id, level_rank("witch.pandora")),
    )
}

const SERVER_ADMIN_COMMANDS: &[&str] = &[
    "configure",
    "edit",
    "touchwatermark",
    "touchlogo",
    "readmebase",
    "font",
    "cfont",
];

fn requires_server_admin(part: &str) -> bool {
    SERVER_ADMIN_COMMANDS.contains(&part)
}

fn has_server_admin_access(command: &serenity::all::CommandInteraction) -> bool {
    has_level_at_least(command.user.id.get(), 4)
        || command.member.as_ref()
            .and_then(|member| member.permissions)
            .is_some_and(|permissions| permissions.contains(Permissions::ADMINISTRATOR))
}

struct HelpCommand {
    section: &'static str,
    name: &'static str,
    summary: &'static str,
    usage: &'static str,
    details: &'static str,
}

#[derive(Clone, Copy)]
struct HelpSection {
    slug: &'static str,
    title: &'static str,
    blurb: &'static str,
}

const HELP_SECTIONS: &[HelpSection] = &[
    HelpSection { slug: "encode", title: "Encode", blurb: "Encoding, probing, backup, and source selection commands." },
    HelpSection { slug: "repo", title: "Repo", blurb: "Attached anime repositories, episode files, and releases." },
    HelpSection { slug: "workers", title: "Workers", blurb: "Worker status, worker slots, and restart/sync commands." },
    HelpSection { slug: "admin", title: "Admin", blurb: "Server config, tokens, translations, auth, and ranks." },
    HelpSection { slug: "publish", title: "Publish", blurb: "AnimeciX and Akira publish confirmation commands." },
    HelpSection { slug: "fonts", title: "Fonts", blurb: "Font installation and font availability checks." },
    HelpSection { slug: "misc", title: "Misc", blurb: "Provider, flavor, pool, intro, outro, and general help commands." },
];

fn help_catalog() -> &'static [HelpCommand] {
    &[
        HelpCommand {
            section: "misc",
            name: "help",
            summary: "Show command help.",
            usage: "/help [section]",
            details: "Opens this private command guide. Pick a section, then a command, to see required inputs and workflow notes.",
        },
        HelpCommand {
            section: "misc",
            name: "providers",
            summary: "Show attached provider APIs.",
            usage: "/providers",
            details: "Shows built-in download and encode support plus the currently configured upload, distribution, and persistence providers for this server.",
        },
        HelpCommand {
            section: "encode",
            name: "encode",
            summary: "Encode, locally keep, or join video outputs.",
            usage: "/encode do|link|keep|key ... (preset, intro and outro come from /edit)",
            details: "`do` encodes with an attached ASS. When the torrent holds more than one video, `do`, `link` and `keep` show its file list first, paged, and wait three minutes for you to send the index you want as a plain number in the channel; a torrent with one video encodes straight away. Attach a `.zip` of several subtitles to `do` instead and it becomes a batch: the pack is listed, its files are paired with the subtitles in order, and every episode encodes after you confirm the pairing. When the pack holds more videos than the archive holds subtitles, it asks which files first: answer in the channel with their indexes, like `1,3,5-9`. `link` fetches the ASS from a URL; `keep` encodes an attachment and stores the output under a keyword; `key` joins kept keyword outputs.",
        },
        HelpCommand {
            section: "encode",
            name: "studio",
            summary: "Edit kept videos with mixed, replacement, or ducking audio tracks.",
            usage: "/studio create|details|switch|extend|keywords|insert|override|duck|edittrack|move|cut|remove|preview|timeline|done|disown|reown ...",
            details: "Create and retain multiple Studios from ordered comma-separated keep keywords, then use switch to select which one commands edit. Details shows source, video, track, collaborator, and expiry information. Extend permanently changes the selected Studio's active inactivity timeout from 24 hours to 7 days. Insert overlays audio; override mutes source audio for that track's interval. Duck mixes its input while fading every other audio source to a target percentage and back. Move accepts absolute or +/- relative seconds, MM:SS, HH:MM:SS, and frame offsets ending in f. Keywords atomically replaces the selected Studio's ordered source keeps. Edittrack changes a track's own volume (0-500%), type, and Duck settings. Cut cumulatively trims decimal seconds from the start, end, or both sides of a track. Preview takes a track, a start/middle/end position, or both, plus an optional duration in seconds; audio in any format ffmpeg can decode is accepted. Share the Studio ID so guild collaborators can reown it. A Studio with no collaborators expires after 30 minutes.",
        },
        HelpCommand {
            section: "encode",
            name: "subs",
            summary: "Extract the subtitle tracks embedded in a video.",
            usage: "/subs torrent:<link>",
            details: "Downloads the video and writes every text subtitle track it carries to a file, named by track ordinal, language, and title. One track comes back on its own; several come back as a zip. Image-based tracks (PGS, VobSub) are reported as skipped because they hold bitmaps rather than text. When the torrent holds more than one video, its file list is shown first and you pick one by sending its index as a plain number in the channel, exactly as `/encode do` asks.",
        },
        HelpCommand {
            section: "encode",
            name: "caramel-analysis",
            summary: "Give every scene of a source its own CRF, without encoding it.",
            usage: "/caramel-analysis source:<link> [preset:<name>] [anchor:<crf>] [verify:true] [verify_crfs:<list>]",
            details: "Downloads the video and runs Caramel Analysis on it: the source is split into scenes at its cuts, the opening frames of every scene are measured for grain, banding risk, line art, texture, motion and chroma detail, and each scene gets its own CRF as an offset from the preset's (the server's /edit preset unless `preset` is given; `anchor` overrides the CRF). This is what a preset with `crf_mode = \"caramel-analysis\"` encodes with. The embed shows the scene count, the CRF range and distribution and the factors that moved it, and the full JSON report — every scene, its CRF, and the x264 zones — is attached. `verify:true` also encodes the scenes moved furthest from the anchor, each at its own CRF and at the anchor (or at `verify_crfs`, e.g. `16,18`), and reports SSIM, PSNR and bitrate for both, which takes minutes rather than seconds. When the torrent holds more than one video, its file list is shown first and you pick one by sending its index as a plain number in the channel, exactly as `/encode do` asks.",
        },
        HelpCommand {
            section: "encode",
            name: "caramel-analysis-encode",
            summary: "Caramel Analysis after a fast encode of every scene, then the episode encoded at those CRFs and hosted (witch).",
            usage: "/caramel-analysis-encode source:<link> [preset:<name>] [anchor:<crf>] [verify:true] [verify_crfs:<list>]",
            details: "Runs /caramel-analysis with one difference: every scene is first encoded whole (up to 48 frames) at x264's veryfast preset and CRF 20 with the preset's settings, and its CRF is decided again from how that encode came out, by a model trained to read it. It asks the encoder how hard each scene is instead of guessing from the picture; since every frame is encoded as well as decoded, it takes several times as long as the plain analysis. Refused until this machine has such a model installed; scenes the encoder cannot measure at the source's size (a 10-bit or rescaled output) are decided as the built-in model decides them. Afterwards the whole episode is encoded at the scene CRFs with the preset's x264 settings (MP4, first audio track as AAC) and published as Lumiere HLS (12 hours) and to the global Drive; the finished embed gives its size, video bitrate and both links. Witch tier only while it is being tried.",
        },
        HelpCommand {
            section: "encode",
            name: "backup",
            summary: "Upload a downloaded source to Drive without release encoding.",
            usage: "/backup torrent:<link>",
            details: "Downloads a torrent, magnet, Google Drive or direct source and uploads it to Drive untouched. When the torrent holds more than one video, its file list is shown first and you pick one by sending its index as a plain number in the channel, exactly as `/encode do` asks; `/backupall` takes the whole pack.",
        },
        HelpCommand {
            section: "repo",
            name: "episode-file",
            summary: "Back up an attached episode's source file to Drive and link it.",
            usage: "/episode-file episode:<n>",
            details: "`/backup` for an attached episode: the link is read from the episode's SOURCE.md instead of typed, then the file is downloaded and uploaded to Drive untouched, and the finished message carries its Drive link. When SOURCE.md names a pack, the file `/source` recorded is used; with none recorded the pack's file list is shown and you pick one by sending its index in the channel, and that choice is saved to SOURCE.md so neither this command nor `/smartcode do` asks again.",
        },
        HelpCommand {
            section: "encode",
            name: "distribute",
            summary: "Download a source and upload it unchanged to all four hosts.",
            usage: "/distribute link:<link>",
            details: "Downloads a torrent, magnet, Google Drive or direct video link without encoding, then uploads to Google Drive, Byse, LuluStream and Voe. Always uses all four hosts, including on Drive-only or HLS-only servers. A torrent pack asks which file to distribute, just like `/backup`.",
        },
        HelpCommand {
            section: "encode",
            name: "backupall",
            summary: "Upload every MKV from a torrent to Drive.",
            usage: "/backupall torrent:<link>",
            details: "Downloads the torrent or magnet link and backs up all MKV outputs instead of selecting a single file.",
        },
        HelpCommand {
            section: "misc",
            name: "lspool",
            summary: "List keep keyword pool entries.",
            usage: "/lspool [page]",
            details: "Shows the keyword pool used when keep jobs need a new keyword. Rank 4 only.",
        },
        HelpCommand {
            section: "misc",
            name: "touchpool",
            summary: "Add a keep keyword pool entry.",
            usage: "/touchpool keyword:<keyword>",
            details: "Adds one keyword to the configurable keep keyword pool. Rank 4 only.",
        },
        HelpCommand {
            section: "misc",
            name: "rmpool",
            summary: "Remove a keep keyword pool entry.",
            usage: "/rmpool keyword:<keyword>",
            details: "Removes one keyword from the configurable keep keyword pool. Rank 4 only.",
        },
        HelpCommand {
            section: "workers",
            name: "lsnode",
            summary: "List registered Pandora Mini nodes.",
            usage: "/lsnode",
            details: "Shows every linked node, its thread count, how many jobs it may hold, how long ago it was last heard from, and what it is running. Also warns when link_enabled is off or offload is pinned to one node. Rank 4 only.",
        },
        HelpCommand {
            section: "workers",
            name: "drainnode",
            summary: "Stop offering work to a Pandora Mini node.",
            usage: "/drainnode name:<node> [drain:<true|false>]",
            details: "A draining node finishes what it holds and is offered nothing further; drain:false puts it back in rotation. The flag survives a restart, since draining before a deploy does not mean until the next one. Rank 4 only.",
        },
        HelpCommand {
            section: "workers",
            name: "rmnode",
            summary: "Remove a Pandora Mini node from the roster.",
            usage: "/rmnode name:<node>",
            details: "Forgets a node, along with its drain flag, its /teenode group and its /limit reservation. It registers again within half a minute unless its token is revoked with /rmtoken — this clears a stale roster entry, it does not turn a node off; /drainnode does that. Any job it still holds is reclaimed when its lease expires. Rank 4 only.",
        },
        HelpCommand {
            section: "workers",
            name: "lsworker",
            summary: "List configured download/preview/upload worker slots.",
            usage: "/lsworker",
            details: "Shows the worker slot names used by the download, preview, and upload worker pools. Rank 4 only.",
        },
        HelpCommand {
            section: "workers",
            name: "touchworker",
            summary: "Add a download, preview, or upload worker slot.",
            usage: "/touchworker type:<download|preview|upload> name:<slot>",
            details: "Adds a validated slot name to the configured worker pool. Running workers refresh this config automatically. Rank 4 only.",
        },
        HelpCommand {
            section: "workers",
            name: "rmworker",
            summary: "Remove a download, preview, or upload worker slot.",
            usage: "/rmworker type:<download|preview|upload> name:<slot|index>",
            details: "Removes a configured slot by its name or the 1-based index shown by `/lsworker`. At least one slot must remain for each worker type. Active removed slots finish their current job before disappearing. Rank 4 only.",
        },
        HelpCommand {
            section: "repo",
            name: "smartcode",
            summary: "Merge attached repo subtitles, then encode or preview an episode.",
            usage: "/smartcode do|keep episode:<n> [link] or /smartcode preview episode:<n> [link] [cooldown]",
            details: "Requires this channel to be attached to an anime repo. `do` reads TL/TS files, uploads the release ASS, then encodes using the source link or SOURCE.md. `keep` runs the same flow and retains the encode locally under a generated or supplied keyword. When the source is a pack, `do` and `keep` encode the file `/source` recorded in SOURCE.md; with none recorded they show the pack's file list and wait three minutes for you to send the index as a plain number in the channel. `preview` performs the merge/upload step, then renders up to three stamp-first, cluster-ranked previews. Cooldown defaults to 90 seconds; set it to 0 to disable cooldown.",
        },
        HelpCommand {
            section: "repo",
            name: "merge",
            summary: "Merge TL and TS subtitles for an attached episode.",
            usage: "/merge episode:<n> [link]",
            details: "Requires an attached anime repo. Produces and uploads the release ASS for the episode without starting an encode. With `/edit merge_release_only` on it answers with the release file itself; `/link set channel:<channel>` then sends that file to the linked channel instead, and the command's own reply stays here with a jump link to it.",
        },
        HelpCommand {
            section: "repo",
            name: "release",
            summary: "Upload release fonts for an attached episode.",
            usage: "/release episode:<n>",
            details: "Requires an attached anime repo and an existing release ASS. Reads the release ASS font list and uploads a font zip to Google Drive: local Drive uses the attached anime folder under fonts/, global Drive uses the default folder.",
        },
        HelpCommand {
            section: "repo",
            name: "source",
            summary: "Write SOURCE.md for an attached episode folder.",
            usage: "/source link:<source_link> [episode:<n>]",
            details: "Stores the episode source link in the attached GitHub repo. Source links can be torrent URLs, magnet links, or Google Drive links. When the link is a pack, its file list is shown and you pick the episode's file by sending its index as a plain number in the channel; the choice is recorded on a comment line beside the link, which is what `/smartcode do` reads back instead of asking again. Leave `episode` out and a pack is matched to every episode at once: each file's episode number is read from its name, the mapping is shown for you to confirm (or to correct by picking which file is episode 1), and then every episode's SOURCE.md is written with its own file.",
        },
        HelpCommand {
            section: "repo",
            name: "watch",
            summary: "Watch a release feed and set each new episode's source automatically.",
            usage: "/watch feed:<nyaa search|nyaa link|rss link> | /watch | /watch stop:true",
            details: "Requires an attached anime repo. Reads the feed, shows which episode each release would become, and waits for you to confirm the numbering. If a group numbers the whole franchise straight through (release 64 is this season's episode 1), the bot guesses that from MyAnimeList and you fix it by picking episode 1 from a list. Once confirmed it checks every 10 minutes and writes SOURCE.md for each new episode that has none, posting a line in the channel. A release that fits no episode, or a v2 of an episode that already has a source, is asked about with buttons. In a watching channel, /smartcode, /merge, /release, /source, /get, /job and /episode-file also accept the release number as the episode when it can only be one. `/watch` alone shows the watch; `stop:true` ends it.",
        },
        HelpCommand {
            section: "repo",
            name: "attribute",
            summary: "Styles and credit lines this channel's releases are built with.",
            usage: "/attribute set [file] [dialogue] | /attribute list | /attribute remove dialogue:<line> | /attribute clear [what]",
            details: "Requires an attached anime repo. `file` is an ASS file whose styles replace the merged script's at every /merge and /smartcode, resized onto the canvas that script declares — font sizes, outlines, shadows and margins are scaled, and no header is carried over. `dialogue` is a full ASS Dialogue line injected into the release, mostly credits: %name% %season% %episode% %tl% %tlc% %ts% %qc% and the rest of the /attach fields are substituted, and %enc% becomes the person who ran /smartcode — a /merge leaves it standing for the encode that follows. Injected lines are stamped PandoraIdentifier in the actor field, so re-merging replaces them instead of stacking a second copy. Dialogues submitted before are offered as autocomplete and are never stored twice.",
        },
        HelpCommand {
            section: "repo",
            name: "link",
            summary: "Send part of this channel's output to another channel.",
            usage: "/link set channel:<channel> [use] | /link list | /link clear [use]",
            details: "Requires an attached anime repo. Run it in the attached channel and name the channel that should take one kind of that channel's output; the work still happens here, only the output moves. `use` picks which output, and defaults to the only one there is today: the release ASS `/merge` sends when `/edit merge_release_only` is on. Pandora needs View Channel, Send Messages and Attach Files in the linked channel — without them the release is attached to the `/merge` reply here and the reason is printed with it. `clear` sends that output back here; a link outlives `/detach` the way this channel's `/attribute` styles do, so re-attaching finds it again.",
        },
        HelpCommand {
            section: "misc",
            name: "alias",
            summary: "The name you are credited under in releases.",
            usage: "/alias choose name:<name> | /alias force user:<user> name:<name>",
            details: "Sets what %enc% resolves to in an /attribute credit line. `choose` sets your own name and is open to everyone; `force` sets somebody else's and needs the admin tier. An alias is global — one name per person across every server — and `-` clears it, falling back to the Discord display name.",
        },
        HelpCommand {
            section: "misc",
            name: "tutorial",
            summary: "A beginner walkthrough in the server's language.",
            usage: "/tutorial 1 | /tutorial admin",
            details: "The beginner lesson covers /encode, picking a video out of a pack, and team workflows, including reusing saved episode links. The admin lesson explains guided /configure, every /edit field, /init prerequisites, permissions and branding.",
        },
        HelpCommand {
            section: "repo",
            name: "smartlist",
            summary: "List the uploaded episodes of the attached anime and their links.",
            usage: "/smartlist",
            details: "Requires an attached anime repo. Reads this channel's finished uploads from the job database and posts one plain-text block per episode, in episode order, carrying every host the episode was uploaded to. An episode encoded more than once lists only its newest upload.",
        },
        HelpCommand {
            section: "repo",
            name: "job",
            summary: "Upload one episode work file to the attached repo.",
            usage: "/job type:<TL|TLC|TS> episode:<n> subtitle:<subtitle_or_zip> [commit]",
            details: "Requires a channel attachment. Accepts ASS or any text subtitle ffmpeg can read (.srt, .ssa, .vtt, .sub, .smi, ...), directly or as a root-level zip entry; non-ASS uploads are converted to ASS and flagged as unstyled. Normalizes the result, then uploads it under the selected job type.",
        },
        HelpCommand {
            section: "repo",
            name: "get",
            summary: "Get a download link for an episode work file.",
            usage: "/get type:<Translation|Typeset> episode:<n>",
            details: "Returns a repo download link for the requested attached episode file.",
        },
        HelpCommand {
            section: "workers",
            name: "hearts",
            summary: "Show worker health.",
            usage: "/hearts",
            details: "Reports shrine worker liveness, heartbeat age, and reboot counts.",
        },
        HelpCommand {
            section: "workers",
            name: "workers",
            summary: "Show worker slots and active jobs.",
            usage: "/workers",
            details: "Reports the current download, encode, probe, and upload worker slots from the live orchestrator queue.",
        },
        HelpCommand {
            section: "workers",
            name: "catlogs",
            summary: "Download a job's worker logs.",
            usage: "/catlogs [job]",
            details: "Packs the job's active or archived log directory into one private ZIP attachment. Witch tier only.",
        },
        HelpCommand {
            section: "publish",
            name: "refreshcache",
            summary: "Refresh the cached fansub directories now.",
            usage: "/refreshcache",
            details: "Re-reads the AnimeciX, OpenAnime, and Anizm fansub directories from their providers and rewrites the persisted copies under `DB/cache/directories/`, instead of waiting for the automatic 12-hour refresh. Use it after creating a fansub that the `/edit` selectors do not offer yet. Every site is refreshed, and one that fails keeps its previous copy and is reported in the reply.",
        },
        HelpCommand {
            section: "workers",
            name: "gitsync",
            summary: "Fast-forward the bot repo and restart workers.",
            usage: "/gitsync",
            details: "Runs the configured git sync workflow, archives active work, stops the shrine, and exits for restart.",
        },
        HelpCommand {
            section: "workers",
            name: "gitforce",
            summary: "Hard-reset onto origin and push the build to every node.",
            usage: "/gitforce",
            details: "Like /gitsync, but resets the checkout onto origin's tip instead of fast-forwarding, and bumps the build whether or not anything moved. Every Pandora Mini node then drains, resets onto the same commit, and restarts. Use it when a node has diverged or when a rebuild has to reach the cluster without a new commit; ordinary deploys are /gitsync. Local changes to the working tree are discarded, here and on every node.",
        },
        HelpCommand {
            section: "workers",
            name: "gitquery",
            summary: "Sync git after current encodes finish.",
            usage: "/gitquery",
            details: "Disables new encode jobs immediately, waits for current encode jobs to finish, then runs the same git sync workflow as /gitsync.",
        },
        HelpCommand {
            section: "workers",
            name: "restart",
            summary: "Restart the bot without touching git.",
            usage: "/restart",
            details: "Stops the shrine, keeps unfinished jobs' logs, clears DB/work and exits into the restart loop on the checkout it already has — no pull, no build bump, no node update. Use it to pick up what only startup reads: a native ffmpeg from /build-ffmpeg, a preset file, an env.pandora edit. Rank 3.",
        },
        HelpCommand {
            section: "workers",
            name: "build-ffmpeg",
            summary: "Compile ffmpeg for this machine's CPU.",
            usage: "/build-ffmpeg [clean:<true|false>]",
            details: "Builds ffmpeg, x264, x265 and libass from source with -march=native into DB/bin, replacing the portable download. Runs in the background and edits its message when done; clean:true discards the previous work tree first. Encodes started afterwards use it at once; /restart makes sure nothing still holds the old one. Linux and macOS only. Rank 4 only.",
        },
        HelpCommand {
            section: "admin",
            name: "configure",
            summary: "Guided server setup with skippable settings and media uploads.",
            usage: "/configure",
            details: "Opens a private guided setup. Fill optional forms, skip fields, or finish early; completed steps save immediately. The wizard covers /edit settings and channel uploads for intros, outros, ASS watermarks and image logos. Upload installation keeps the corresponding /touch command permissions. Google Drive accounts are connected through Lumiere by the operator.",
        },
        HelpCommand {
            section: "admin",
            name: "edit",
            summary: "Edit individual server metadata fields, leaving the rest untouched.",
            usage: "/edit [language] [github] [api_key] [local_gdrive] [drive_only] [hls] [hls_name] [wrapstyle] [preset] [concat] [announcement_channel]",
            details: "Directly updates selected settings without opening the /configure wizard; omitted fields keep their current value. Pass `-` to clear a text field. local_gdrive selects whether Lumiere should prefer the deterministic guild Drive profile before the global profile. drive_only:true restricts future release uploads to Google Drive and suppresses Byse, LuluStream, and Voe; false restores all configured Lumiere providers. AV1 requires either drive_only:true or hls:true; HLS uses fMP4/CMAF. hls_name is the template every file in an HLS release is named after — `%uuid%` a fresh v4 UUID, `%random%` six random hex characters, `%res%` the published height as `720p` — defaulting to `%uuid%_%random%_%res%`; pass `-` to restore it. Active uploads are unchanged. Drive credentials and roots are managed only in Lumiere. wrapstyle can be dont_touch or 0-3. preset, concat and outro set server-wide encode defaults; type/search in concat and select a registered `/touchintro` group, or in outro a registered `/touchoutro` group, and select `Disable concat` to clear either. Each dropdown updates from its own global config as groups are added. An intro and an outro are independent: setting one does not require the other, and both are stitched on in one stream-copy pass after the encode. Set announcement_channel:true to point announcements at the current channel. Requires the server to already be configured.",
        },
        HelpCommand {
            section: "admin",
            name: "touchwatermark",
            summary: "Replace the server-scoped subtitle watermark.",
            usage: "/touchwatermark watermark:<file.ass>",
            details: "Replaces the watermark applied to future encodes. Dialogue Effect `[all]` spans the downloaded video; `[precise]` and other effects preserve the watermark event's own timing. Admin only.",
        },
        HelpCommand {
            section: "admin",
            name: "touchlogo",
            summary: "Replace the server-scoped image watermark.",
            usage: "/touchlogo [image] [position] [margin] [opacity] [width] [period] [clear:true]",
            details: "The image watermark, beside /touchwatermark's subtitle one — a PNG, JPEG, or WebP the encoder composites over every frame of future Encode, Pancode, and batch jobs. PNG is the one of the three that carries transparency. position is a nine-point anchor (default top-right), margin the pixels from the edges it is anchored to (default 24), opacity its alpha from 1 to 100, and width its size as a percentage of the output frame — 0 restores the image's own pixel size, which is the default. period makes the logo a recurring burst instead of a fixture, written as <every>:<visible> — 5m:20s shows it for twenty seconds every five minutes, fading in and out at each end; off draws it on every frame again. The placement options work on their own once a logo exists, so moving it needs no re-upload; clear:true removes it. The format is read from the file's own signature, not its name. The logo is burned in after any scaling the preset does, so one setting is right at every resolution, and jobs already queued keep the logo they were created with. Admin only.",
        },
        HelpCommand {
            section: "admin",
            name: "touchapi",
            summary: "Write or update a Pandora 4 Chiri environment token.",
            usage: "/touchapi key_name:<name> token:<value>",
            details: "Updates the global pntools environment file with the provided token value.",
        },
        HelpCommand {
            section: "admin",
            name: "gettranslation",
            summary: "Read a Pandora localization entry.",
            usage: "/gettranslation language:<en|tr|jp> key:<MESSAGE_KEY>",
            details: "Shows the current text and argument count for one localization key. Language files live at DB/config/en.toml, tr.toml, and jp.toml.",
        },
        HelpCommand {
            section: "admin",
            name: "touchtranslation",
            summary: "Add or update a Pandora localization entry.",
            usage: "/touchtranslation language:<en|tr|jp> key:<MESSAGE_KEY> text:<translation> [args]",
            details: "Updates one translation. Existing keys keep args unless provided; new keys infer args from `{}`.",
        },
        HelpCommand {
            section: "admin",
            name: "gettranslationall",
            summary: "Download a full Pandora localization TOML.",
            usage: "/gettranslationall language:<en|tr|jp>",
            details: "Uploads the selected language file as a TOML attachment.",
        },
        HelpCommand {
            section: "admin",
            name: "touchtranslationall",
            summary: "Replace a full Pandora localization TOML.",
            usage: "/touchtranslationall language:<en|tr|jp> file:<toml>",
            details: "Validates and replaces the selected language file from a TOML attachment.",
        },
        HelpCommand {
            section: "admin",
            name: "gentoken",
            summary: "Generate a new API bearer token.",
            usage: "/gentoken [label:<note>] [local:<true|false>] [link:<node>] [purpose:<cpu|gpu|both>] [boot:<profile>]",
            details: "Mints a random bearer token for the HTTP API and appends it to the token file. With local enabled, jobs submitted with the token prefer this server's Lumiere Drive profile when configured, falling back to the global Lumiere profile. With link set, it becomes a Pandora Mini node token bound to that node name, opening only the link routes. purpose marks what that node is for and is what decides which presets it is ever offered — a GPU preset never reaches a cpu node. It defaults to cpu, needs link, and is changed by minting a new token rather than by editing the file. boot names a file in DB/config/global/boot-profiles and binds it to that node, so the node is started when a job is waiting for it and no other node can take it — an offline node is not a trigger by itself, and there is no command that boots one by hand. The binding is written before the token, so a half-finished mint leaves nothing that can boot. The token is shown once, privately. Upper only.",
        },
        HelpCommand {
            section: "admin",
            name: "signature",
            summary: "Set or show the main node's video metadata signature.",
            usage: "/signature [text:<label>]",
            details: "Sets the deployment-wide label after SubstitutePandoraIdentifier - for videos produced on the main node. Omit text to show the current signature. Defaults to Evillja Cloud Solutions. Changes apply without a restart; Mini nodes always use their own link_node_name instead. Witch only.",
        },
        HelpCommand {
            section: "admin",
            name: "genwitchtoken",
            summary: "Generate a privileged API bearer token.",
            usage: "/genwitchtoken [label:<note>] [local:<true|false>]",
            details: "Mints a bearer token carrying the privilege field the API reads — the trailing `|witch` on its token line. A privileged token sees every job in the deployment, opens /workers, the job logs, gitsync and the Users page at /users, and can enrol a privileged console account. Privilege used to be inferred from a token labelled `PNwitch`, which a rename silently revoked and a coincidence silently granted; it is a field now, and minting is the only way to set it. With local enabled the token is server-bound as well, so the git and Studio routes accept it. The token is shown once, privately. Witch only."
        },
        HelpCommand {
            section: "admin",
            name: "teenode",
            summary: "Show several Pandora Mini nodes under one worker name.",
            usage: "/teenode name:<node> [group:<name>]",
            details: "Groups a node under a shared display name: every job leased to a grouped node reports its worker as `lnk-<group>` instead of `lnk-<node>`, so a farm of interchangeable machines reads as one worker in the job embed and on the console. Nothing else merges — the nodes stay separate in the roster, hold their own leases, keep their own purposes and encoders, and are scheduled, drained and removed individually. Omit group, or pass `-`, to ungroup. Witch only."
        },
        HelpCommand {
            section: "admin",
            name: "limit",
            summary: "Reserve a Pandora Mini node for one server.",
            usage: "/limit name:<node> [clear:true]",
            details: "Reserves a node for the server the command is used in: the scheduler offers it nothing from any other guild, and those jobs run on the coordinator or on another free node exactly as before. The reservation is one-way — this server still uses every other node it could use already. There is no field for naming a different guild, because a hand-typed id is one nobody can check and a node reserved to the wrong server simply stops taking work with no error to see. Pass `clear: true` to release it. Running leases are not interrupted, and the reservation survives the node re-registering and the coordinator restarting; `/lsnode` shows it. Witch only."
        },
        HelpCommand {
            section: "admin",
            name: "exportdrive",
            summary: "Export legacy Drive profiles encrypted for Lumiere migration.",
            usage: "/exportdrive recipient:<age1...>",
            details: "Builds the global and every complete guild Drive profile in memory, encrypts the Worker-ready JSON to the supplied age X25519 public recipient, and returns only an ephemeral ciphertext attachment. The private age identity must never be sent to Pandora or Discord. Witch rank only.",
        },
        HelpCommand {
            section: "admin",
            name: "keyvault",
            summary: "Back up VDS-readable credentials, then purge legacy upload secrets.",
            usage: "/keyvault prepare recipient:<age1...>; decrypt manifest.json; /keyvault confirm backup_id:<id> proof:<proof>",
            details: "Hard Witch-only two-phase operation. Prepare creates an age-encrypted ZIP containing known Pandora credential files, selected sensitive process variables, and a one-time proof; it purges nothing. Confirm verifies that proof, the retained ciphertext, and an unchanged source snapshot before blanking only legacy Google/streaming-provider values and removing historical gdrive_env.pandora files. Operational Discord, Lumiere, GitHub, distribution, session, and HTTP API credentials are backed up but retained. Cloudflare Worker bindings cannot be exported.",
        },
        HelpCommand {
            section: "misc",
            name: "touchflavor",
            summary: "Add an idle presence flavor.",
            usage: "/touchflavor text:<presence text>",
            details: "Adds a custom text that can be shown while the queue is empty instead of the default `No jobs in queue.`. Upper only.",
        },
        HelpCommand {
            section: "misc",
            name: "lsflavor",
            summary: "List idle presence flavors.",
            usage: "/lsflavor [page]",
            details: "Lists stored idle presence texts with their removal indexes.",
        },
        HelpCommand {
            section: "misc",
            name: "rmflavor",
            summary: "Remove an idle presence flavor.",
            usage: "/rmflavor index:<number>",
            details: "Removes one idle presence text by the index shown in `/lsflavor`.",
        },
        HelpCommand {
            section: "publish",
            name: "acixconfirm",
            summary: "Publish a finished encode to AnimeciX.",
            usage: "/acixconfirm [job] [tl] [tlc] [ts] [qc] [extra]",
            details: "Publishes Drive through multishare and all completed host links through multiple. Role overrides keep omitted credits and use `-` to clear; `extra` replaces the full field and cannot be combined with role fields. Default credits are joined with ` & `. Retries skip whichever publish half already succeeded.",
        },
        HelpCommand {
            section: "publish",
            name: "acixunpublish",
            summary: "Reset local AnimeciX publication state.",
            usage: "/acixunpublish job:<pick> scope:<multiple|multishare|both>",
            details: "Reopens the selected local publish half so `/acixconfirm` can send it again. It preserves credits and uploaded links and does not delete any existing AnimeciX videos, so republishing may create duplicates.",
        },
        HelpCommand {
            section: "publish",
            name: "akiraconfirm",
            summary: "Publish a finished encode to Akira.",
            usage: "/akiraconfirm episode:<number> name:<episode-title> [job] [slug:<akira-slug>] [folder:<index-folder>]",
            details: "Creates or updates the Akira episode from the uploaded job links. When the channel has a MAL id, an explicit or attached slug is accepted only when Akira records the same id; otherwise Akira's catalog is searched by the attached title and every candidate is verified by MAL id. Without a MAL id, slug falls back to the command option or attached channel slug. Drive links are converted to Akira index player URLs instead of publishing raw Google Drive links.",
        },
        HelpCommand {
            section: "publish",
            name: "openanimeconfirm",
            summary: "Publish a finished encode to OpenAnime.",
            usage: "/openanimeconfirm episode:<number> [job] [season:<number>] [slug:<openanime-slug>] [resolutions:<set>] [contributors:<text>]",
            details: "Publishes the job's uploaded links as OpenAnime episode sources under this server's `/edit openanime_fansub:` secure name. The catalog entry is accepted only when its malID equals the channel's MAL id, the season/episode must already exist, and upload hosts without a documented OpenAnime player adapter are reported as skipped instead of being published through a guessed adapter.",
        },
        HelpCommand {
            section: "publish",
            name: "anizmconfirm",
            summary: "Publish a finished encode to Anizm.",
            usage: "/anizmconfirm episode:<number> anime:<search> [job] [embed:<url>] [translator] [encoder] [type] [bluray] [create_episode]",
            details: "Adds the job's public streaming links as Anizm players under this server's `/edit anizm_fansub:` selection. Anizm exposes no MyAnimeList id, so the anime is selected from the staff panel's own option list and re-verified by id; the episode id must resolve to exactly one option unless `create_episode:true` is passed, and the fansub's translation relation is created when missing. Drive links are not published because Anizm players are website embeds.",
        },
        HelpCommand {
            section: "publish",
            name: "publish",
            summary: "Publish a finished encode to AnimeciX, OpenAnime and Anizm at once.",
            usage: "/publish [job] [anime:<search>] [season:<number>] [episode:<number>] [extra:<text>] [animecix_fansub] [openanime_fansub] [anizm_fansub]",
            details: "Runs the three site publishes from one command and reports each as published, skipped, or failed. A smartcode job already recorded its anime, season, and episode, so nothing else is needed — `job` itself defaults to the newest finished job in the channel; anything else takes `anime` from the OpenAnime search plus `season`/`episode`. OpenAnime is then addressed by the exact slug that was picked, and the MyAnimeList id read off that entry resolves AnimeciX by searching each of the entry's title aliases; Anizm is matched by title and skipped when that match is not unique. `extra` replaces the complete credit line on every site — AnimeciX's Extra, OpenAnime's contributors, and Anizm's translator — and `-` clears it; the TL/TLC/TS/QC role fields stay on `/acixconfirm`. Anizm's encoder is always `Pandora`. The three `*_fansub` options publish one site under a fansub other than this server's `/edit` selection, and naming any of them skips every site left unnamed — an override releases exactly the sites it lists.",
        },
        HelpCommand {
            section: "fonts",
            name: "font",
            summary: "Install a font zip for this server.",
            usage: "/font [file:<zip>] [link:<zip_url>]",
            details: "Accepts either an attached zip or an HTTP(S) zip link, extracts fonts to this server's fontconfig directory, and installs them into the Linux font folder when running on Linux.",
        },
        HelpCommand {
            section: "fonts",
            name: "cfont",
            summary: "Set the preview watermark font.",
            usage: "/cfont [font:<family>]",
            details: "Sets or shows the server's `/smartcode preview` watermark font. Typing in the `font` option live-searches the fonts installed in this server's and the global fontconfig directories and offers a dropdown of matches. The default requested font is Gandhi Sans Bold; install it with `/font` if you want that exact face. Rendering falls back to an embedded Liberation Mono font when no configured/default font is available.",
        },
        HelpCommand {
            section: "fonts",
            name: "fontcheck",
            summary: "Count usable unique fonts in the DB fontconfig directories.",
            usage: "/fontcheck",
            details: "Scans DB/fontconfig/global and DB/fontconfig/<server_id>, counts font files and extracts unique usable font names from their name tables.",
        },
        HelpCommand {
            section: "repo",
            name: "readmebase",
            summary: "Set the server README template.",
            usage: "/readmebase file:<base.md>",
            details: "Stores base.md for repo bootstrapping. /init and /attach can use it when creating or updating README.md.",
        },
        HelpCommand {
            section: "misc",
            name: "touchintro",
            summary: "Encode and register an intro group.",
            usage: "/touchintro name:<group> video:<attachment>",
            details: "Encodes the uploaded video into 44100/23.976, 44100/24, 48000/23.976, and 48000/24 libx264 MP4 variants, stores them in DB/concat/<serverid>/<group>, and points the intros.toml group at that folder. PNmpeg adds and reuses compatibility variants there when future encodes need another format.",
        },
        HelpCommand {
            section: "misc",
            name: "touchoutro",
            summary: "Encode and register an outro group.",
            usage: "/touchoutro name:<group> video:<attachment>",
            details: "The same encode as /touchintro for the other end of the episode: the uploaded video becomes 44100/23.976, 44100/24, 48000/23.976, and 48000/24 libx264 MP4 variants in DB/concat-outro/<serverid>/<group>, and the outros.toml group points at that folder. Intro and outro groups are separate registries, so the same name may be used for both. Select one with `/edit outro`.",
        },
        HelpCommand {
            section: "admin",
            name: "auth",
            summary: "Authorize a user for a permission level.",
            usage: "/auth user_id:<discord_id> [level]",
            details: "Adds a user id to an allowlist. If level is omitted, authorize.pandora is used.",
        },
        HelpCommand {
            section: "admin",
            name: "rm",
            summary: "Remove a user from a permission level.",
            usage: "/rm user_id:<discord_id> level:<allowlist>",
            details: "Removes a user id from the chosen allowlist.",
        },
        HelpCommand {
            section: "repo",
            name: "attach",
            summary: "Attach this channel to an existing GitHub anime repo.",
            usage: "/attach mal:<mal_url> repo:<github_repo> [season] [tl] [tlc] [ts] [qc]",
            details: "Fetches MAL metadata, writes channel metadata, and bootstraps episode folders plus repo helper files.",
        },
        HelpCommand {
            section: "repo",
            name: "init",
            summary: "Create and attach a new GitHub repo for an anime.",
            usage: "/init mal:<mal_url> [season] [tl] [tlc] [ts] [qc]",
            details: "Uses the configured GitHub org, creates a public repo from MAL metadata, bootstraps folders, and attaches this channel.",
        },
        HelpCommand {
            section: "repo",
            name: "destruct",
            summary: "Delete the attached GitHub repo and detach this channel.",
            usage: "/destruct",
            details: "Deletes the repo configured for this channel and removes the channel attachment.",
        },
        HelpCommand {
            section: "repo",
            name: "detach",
            summary: "Detach this channel without deleting the repo.",
            usage: "/detach",
            details: "Removes this channel's anime attachment metadata. The GitHub repo is left untouched.",
        },
        HelpCommand {
            section: "admin",
            name: "lstoken",
            summary: "List API bearer tokens.",
            usage: "/lstoken [page]",
            details: "Lists stored API tokens by first and last characters, label, and local binding state.",
        },
        HelpCommand {
            section: "admin",
            name: "rmtoken",
            summary: "Remove API bearer tokens by label or token mask.",
            usage: "/rmtoken [label:<label>] [token:<abc...xyz>]",
            details: "Removes every token whose stored label exactly matches the supplied label, or one token whose displayed mask matches token.",
        },
        HelpCommand {
            section: "admin",
            name: "lsauth",
            summary: "List authorized users in one rank.",
            usage: "/lsauth level:<rank>",
            details: "Lists users from the selected permission file as Discord mentions.",
        },
        HelpCommand {
            section: "admin",
            name: "changerank",
            summary: "Edit a command's required rank.",
            usage: "/changerank command:<name> rank:<0-4>",
            details: "Updates the command rank file for a known command. It cannot change its own rank.",
        },
    ]
}

fn user_help_commands(user_id: u64) -> Vec<&'static HelpCommand> {
    help_catalog().iter()
        .filter(|cmd| user_can_see_command(user_id, cmd))
        .collect()
}

fn help_command(name: &str) -> Option<&'static HelpCommand> {
    help_catalog().iter().find(|cmd| cmd.name == name)
}

fn help_section(slug: &str) -> Option<&'static HelpSection> {
    HELP_SECTIONS.iter().find(|section| section.slug == slug)
}

fn user_can_see_command(user_id: u64, cmd: &HelpCommand) -> bool {
    public_command(cmd.name) || has_level_at_least(user_id, min_rank_for_command(cmd.name))
}

fn user_section_commands(user_id: u64, slug: &str) -> Vec<&'static HelpCommand> {
    user_help_commands(user_id)
        .into_iter()
        .filter(|cmd| cmd.section == slug)
        .collect()
}

fn visible_sections(user_id: u64) -> Vec<&'static HelpSection> {
    HELP_SECTIONS
        .iter()
        .filter(|section| !user_section_commands(user_id, section.slug).is_empty())
        .collect()
}

fn help_rank_label(rank: u8) -> &'static str {
    match rank {
        0 => "Authorize",
        1 => "Fansubber",
        2 => "Admin",
        3 => "Upper",
        4 => "Witch",
        _ => "Unknown",
    }
}

fn help_message_components(user_id: u64, selected_section: Option<&str>, selected_cmd: Option<&str>) -> Vec<CreateActionRow> {
    let mut rows = vec![help_section_select(user_id, selected_section)];
    if let Some(section) = selected_section {
        rows.extend(help_command_select(user_id, section, selected_cmd));
    }
    rows
}

fn help_section_select(user_id: u64, selected_section: Option<&str>) -> CreateActionRow {
    let options = visible_sections(user_id)
        .into_iter()
        .map(|section| {
            let option = CreateSelectMenuOption::new(section.title, section.slug)
                .description(section.blurb);
            if Some(section.slug) == selected_section {
                option.default_selection(true)
            } else {
                option
            }
        })
        .collect();
    CreateActionRow::SelectMenu(
        CreateSelectMenu::new(
            format!("pnhelp:sec:{}", user_id),
            CreateSelectMenuKind::String { options },
        )
            .placeholder("Choose a help section")
            .min_values(1)
            .max_values(1)
    )
}

fn help_command_select(user_id: u64, section: &str, selected_cmd: Option<&str>) -> Vec<CreateActionRow> {
    let commands = user_section_commands(user_id, section);
    let total_chunks = (commands.len() + 24) / 25;
    commands.chunks(25).enumerate()
        .map(|(idx, chunk)| {
            let options = chunk.iter()
                .map(|cmd| {
                    let option = CreateSelectMenuOption::new(format!("/{}", cmd.name), cmd.name)
                        .description(cmd.summary);
                    if Some(cmd.name) == selected_cmd {
                        option.default_selection(true)
                    } else {
                        option
                    }
                })
                .collect();
            let placeholder = if total_chunks > 1 {
                format!("Choose a command ({}/{})", idx + 1, total_chunks)
            } else {
                "Choose a command".to_string()
            };
            CreateActionRow::SelectMenu(
                CreateSelectMenu::new(
                    format!("pnhelp:cmd:{}:{}:{}", user_id, section, idx),
                    CreateSelectMenuKind::String { options },
                )
                    .placeholder(placeholder)
                    .min_values(1)
                    .max_values(1)
            )
        })
        .collect()
}

fn help_overview_embed(user_id: u64) -> CreateEmbed {
    let mut embed = CreateEmbed::new()
        .title("Pandora command help")
        .description("Select a section below to see usage, required inputs, and workflow notes.");
    for section in visible_sections(user_id) {
        let command_list = user_section_commands(user_id, section.slug)
            .iter()
            .map(|cmd| format!("`/{}`", cmd.name))
            .collect::<Vec<_>>()
            .join(" ");
        embed = embed.field(section.title, command_list, false);
    }
    embed
}

fn help_section_embed(user_id: u64, slug: &str) -> CreateEmbed {
    let section = help_section(slug);
    let title = section.map(|section| section.title).unwrap_or("Unknown");
    let blurb = section.map(|section| section.blurb).unwrap_or("Unknown help section.");
    let commands = user_section_commands(user_id, slug);
    let command_list = commands
        .iter()
        .map(|cmd| format!("`/{}` - {}", cmd.name, cmd.summary))
        .collect::<Vec<_>>()
        .join("\n");
    CreateEmbed::new()
        .title(format!("Pandora help - {}", title))
        .description(blurb)
        .field("Commands", command_list, false)
}

fn help_detail_embed(cmd: &HelpCommand) -> CreateEmbed {
    let access = if public_command(cmd.name) { "Everyone" } else { help_rank_label(min_rank_for_command(cmd.name)) };
    CreateEmbed::new()
        .title(format!("/{}", cmd.name))
        .description(cmd.summary)
        .field("Usage", format!("`{}`", cmd.usage), false)
        .field("Access", access, true)
        .field("Details", cmd.details, false)
}

async fn handle_help_command(ctx: &Context, command: &serenity::all::CommandInteraction) {
    let user_id = command.user.id.get();
    let response = match option_str(command, "section").map(str::trim).filter(|s| !s.is_empty()) {
        Some(section) if help_section(section).is_none() => {
            CreateInteractionResponseMessage::new()
                .content("Unknown help section.")
                .ephemeral(true)
        }
        Some(section) if user_section_commands(user_id, section).is_empty() => {
            CreateInteractionResponseMessage::new()
                .content("You do not have access to commands in that section.")
                .ephemeral(true)
        }
        Some(section) => {
            CreateInteractionResponseMessage::new()
                .embed(help_section_embed(user_id, section))
                .components(help_message_components(user_id, Some(section), None))
                .ephemeral(true)
        }
        None => {
            CreateInteractionResponseMessage::new()
                .embed(help_overview_embed(user_id))
                .components(help_message_components(user_id, None, None))
                .ephemeral(true)
        }
    };
    or_report(command.create_response(ctx, CreateInteractionResponse::Message(
        response
    )).await, "reply", command);
}

#[derive(Debug, PartialEq)]
enum HelpComponentId<'a> {
    Section { owner_id: u64 },
    Command { owner_id: u64, section: &'a str },
}

fn parse_help_component_id(id: &str) -> Option<HelpComponentId<'_>> {
    let mut parts = id.split(':');
    if parts.next()? != "pnhelp" {
        return None;
    }
    match parts.next()? {
        "sec" => {
            let owner_id = parts.next()?.parse::<u64>().ok()?;
            if parts.next().is_some() {
                return None;
            }
            Some(HelpComponentId::Section { owner_id })
        }
        "cmd" => {
            let owner_id = parts.next()?.parse::<u64>().ok()?;
            let section = parts.next()?;
            parts.next()?;
            if parts.next().is_some() {
                return None;
            }
            Some(HelpComponentId::Command { owner_id, section })
        }
        _ => None,
    }
}

async fn handle_help_component(ctx: &Context, component: &ComponentInteraction) {
    let Some(component_id) = parse_help_component_id(&component.data.custom_id) else {
        component.create_response(ctx, CreateInteractionResponse::Acknowledge).await.ok();
        return;
    };
    let owner_id = match component_id {
        HelpComponentId::Section { owner_id } => owner_id,
        HelpComponentId::Command { owner_id, .. } => owner_id,
    };
    if owner_id != component.user.id.get() {
        component.create_response(ctx, CreateInteractionResponse::Message(
            CreateInteractionResponseMessage::new()
                .content("Run `/help` to open your own command guide.")
                .ephemeral(true)
        )).await.ok();
        return;
    }

    let selected = match &component.data.kind {
        ComponentInteractionDataKind::StringSelect { values } => values.first().map(String::as_str),
        _ => None,
    };
    let Some(name) = selected else {
        component.create_response(ctx, CreateInteractionResponse::Acknowledge).await.ok();
        return;
    };

    match component_id {
        HelpComponentId::Section { .. } => {
            let section = name;
            if help_section(section).is_none() {
                component.create_response(ctx, CreateInteractionResponse::Acknowledge).await.ok();
                return;
            }
            if user_section_commands(component.user.id.get(), section).is_empty() {
                component.create_response(ctx, CreateInteractionResponse::Message(
                    CreateInteractionResponseMessage::new()
                        .content("You do not have access to commands in that section.")
                        .ephemeral(true)
                )).await.ok();
                return;
            }
            component.create_response(ctx, CreateInteractionResponse::UpdateMessage(
                CreateInteractionResponseMessage::new()
                    .embed(help_section_embed(component.user.id.get(), section))
                    .components(help_message_components(component.user.id.get(), Some(section), None))
            )).await.ok();
        }
        HelpComponentId::Command { section, .. } => {
            let Some(cmd) = help_command(name) else {
                component.create_response(ctx, CreateInteractionResponse::Acknowledge).await.ok();
                return;
            };
            if cmd.section != section {
                component.create_response(ctx, CreateInteractionResponse::Acknowledge).await.ok();
                return;
            }
            if !user_can_see_command(component.user.id.get(), cmd) {
                component.create_response(ctx, CreateInteractionResponse::Message(
                    CreateInteractionResponseMessage::new()
                        .content("You do not have access to that command.")
                        .ephemeral(true)
                )).await.ok();
                return;
            }

            component.create_response(ctx, CreateInteractionResponse::UpdateMessage(
                CreateInteractionResponseMessage::new()
                    .embed(help_detail_embed(cmd))
                    .components(help_message_components(component.user.id.get(), Some(section), Some(cmd.name)))
            )).await.ok();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn help_catalog_sections_are_valid_and_exhaustive() {
        let section_slugs = HELP_SECTIONS
            .iter()
            .map(|section| section.slug)
            .collect::<HashSet<_>>();
        let mut seen_names = HashSet::new();
        let mut seen_sections = HashSet::new();
        for cmd in help_catalog() {
            assert!(section_slugs.contains(cmd.section), "unknown section {}", cmd.section);
            assert!(seen_names.insert(cmd.name), "duplicate help command {}", cmd.name);
            seen_sections.insert(cmd.section);
        }
        for section in HELP_SECTIONS {
            assert!(seen_sections.contains(section.slug), "empty section {}", section.slug);
        }
    }

    #[test]
    fn parses_help_component_ids() {
        assert_eq!(
            parse_help_component_id("pnhelp:sec:42"),
            Some(HelpComponentId::Section { owner_id: 42 })
        );
        assert_eq!(
            parse_help_component_id("pnhelp:cmd:42:encode:0"),
            Some(HelpComponentId::Command { owner_id: 42, section: "encode" })
        );
        assert_eq!(parse_help_component_id("pnhelp:42:0"), None);
        assert_eq!(parse_help_component_id("pnhelp:cmd:42:encode:0:extra"), None);
    }

    #[test]
    fn server_admin_gate_covers_only_server_scoped_configuration() {
        for command in ["configure", "edit", "touchwatermark", "readmebase", "font", "cfont"] {
            assert!(requires_server_admin(command), "{} should require Server Administrator", command);
        }
        for command in ["touchapi", "touchtranslation", "touchintro", "touchoutro", "acixconfirm", "acixunpublish", "openanimeconfirm", "anizmconfirm", "publish"] {
            assert!(!requires_server_admin(command), "{} should remain rank-only", command);
        }
    }
}

fn server_wrap_style(server_id: u64) -> String {
    let path = format!("DB/config/{}/meta.pandora", server_id);
    std::fs::read_to_string(&path)
        .ok()
        .and_then(|s| s.lines().nth(8).map(String::from))
        .filter(|s| matches!(s.as_str(), "0" | "1" | "2" | "3"))
        .unwrap_or_else(|| "keep".to_string())
}

fn read_lang(guild_id: Option<serenity::all::GuildId>) -> String {
    let id = match guild_id {
        Some(g) => g.get(),
        None => return "tr".to_string(),
    };
    let path = format!("DB/config/{}/meta.pandora", id);
    std::fs::read_to_string(&path)
        .ok()
        .and_then(|s| s.lines().next().map(String::from))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "tr".to_string())
}

fn pad2(n: u32) -> String {
    if n < 100 {
        format!("{:02}", n)
    } else {
        n.to_string()
    }
}

fn parse_repo_url(url: &str) -> Result<(String, String), String> {
    let re = regex::Regex::new(r"^https?://[^/]+/([^/]+)/([^/]+)/?$").unwrap();
    let caps = re.captures(url.trim_end_matches('/'))
        .ok_or_else(|| format!("not a GitHub repo URL: {}", url))?;
    let owner = caps.get(1).unwrap().as_str().to_string();
    let repo = caps.get(2).unwrap().as_str().to_string();
    Ok((owner, repo))
}

#[derive(serde::Deserialize, Default)]
struct ChannelMeta {
    mal_id: Option<u64>,
    kind: Option<String>,
    name: Option<String>,
    slug: Option<String>,
    episode_count: Option<u32>,
    repo_url: Option<String>,
    episode_count_at_git: Option<u32>,
    year: Option<u16>,
    #[serde(default = "default_season")]
    season: u16,
    #[serde(default = "default_credit")]
    tl: String,
    #[serde(default = "default_credit")]
    tlc: String,
    #[serde(default = "default_credit")]
    ts: String,
    #[serde(default = "default_credit")]
    qc: String,
}

fn default_season() -> u16 { 1 }

fn default_credit() -> String { "---".to_string() }

// A link is only worth offering for a channel Pandora can post a file into. Categories, stages and
// voice channels are filtered out by Discord itself once the option names the types it takes.
const LINKABLE_CHANNEL_TYPES: &[ChannelType] = &[
    ChannelType::Text,
    ChannelType::News,
    ChannelType::PublicThread,
    ChannelType::PrivateThread,
    ChannelType::NewsThread,
];

// The `use` option of `/link set` and `/link clear`, built from the uses the storage knows about so
// the two never drift apart.
fn link_use_option() -> CreateCommandOption {
    let mut option = CreateCommandOption::new(
        CommandOptionType::String,
        "use",
        "What the linked channel takes; defaults to the /merge release",
    )
    .required(false);
    for (link_use, description) in pandora_toolchain::lib::channel_link::LINK_USES {
        option = option.add_string_choice(*description, *link_use);
    }
    option
}

fn perm_path(name: &str) -> String {
    format!("DB/config/global/perms/{}", name)
}

async fn migrate_pandora_files() {
    let _ = tokio::fs::create_dir_all("DB/config/global/perms").await;
    let _ = tokio::fs::create_dir_all("DB/config/global/environment").await;

    for name in ["authorize.pandora", "fansubber.pandora", "admin.pandora", "upper.pandora", "witch.pandora"] {
        let old = name.to_string();
        let new_path = format!("DB/config/global/perms/{}", name);
        if std::path::Path::new(&old).exists() && !std::path::Path::new(&new_path).exists() {
            match std::fs::rename(&old, &new_path) {
                Ok(()) => println!("Migrated {} -> {}", old, new_path),
                Err(e) => eprintln!("Warning: failed to migrate {} -> {}: {}", old, new_path, e),
            }
        }
    }

    let env_old = "env.pandora";
    let env_new = "DB/config/global/environment/env.pandora";
    if std::path::Path::new(env_old).exists() && !std::path::Path::new(env_new).exists() {
        match std::fs::rename(env_old, env_new) {
            Ok(()) => println!("Migrated {} -> {}", env_old, env_new),
            Err(e) => eprintln!("Warning: failed to migrate {} -> {}: {}", env_old, env_new, e),
        }
    }

    migrate_env_format().await;

    match pandora_toolchain::pnworker::util::migrate_intro_config() {
        Ok(true) => println!("Migrated intro groups from file lists to folders"),
        Ok(false) => {}
        Err(e) => eprintln!("Warning: failed to migrate intros.toml: {}", e),
    }
}

async fn migrate_env_format() {
    use pandora_toolchain::lib::env::standard::ENV_SEP;

    let path = pandora_toolchain::lib::env::standard::ENV_PATH;
    let contents = match std::fs::read_to_string(path) {
        Ok(s) => s,
        Err(_) => return,
    };

    let is_new = contents.lines()
        .map(str::trim)
        .any(|l| !l.is_empty() && !l.starts_with('#') && l.contains(ENV_SEP));
    if is_new {
        return;
    }

    let mapping: &[(&str, usize)] = &[
        ("gdrive_client_id", 0),
        ("gdrive_client_secret", 1),
        ("gdrive_refresh_token", 2),
        ("gdrive_token_url", 3),
        ("discord_token", 4),
        ("gdrive_upload_url", 5),
        ("pnmpeg", 6),
        ("pnp2p", 7),
        ("pncurl", 8),
        ("gdrive_parent_id", 9),
        ("doodstream", 10),
        ("uqload", 11),
        ("lulu", 12),
        ("voesx", 13),
        ("abyss", 14),
        ("pnass", 15),
    ];

    let lines: Vec<&str> = contents.lines().collect();
    let mut out = String::new();
    for (name, idx) in mapping {
        if let Some(value) = lines.get(*idx) {
            out.push_str(&format!("{}{}{}\n", name, ENV_SEP, value));
        }
    }

    match std::fs::write(path, out) {
        Ok(()) => println!("Migrated env.pandora to new format"),
        Err(e) => eprintln!("Warning: failed to migrate env.pandora to new format: {}", e),
    }
}

fn meta_to_toml(m: &ChannelMeta) -> String {
    match (&m.kind, m.mal_id) {
        (Some(k), Some(id)) => {
            let mut out = format!(
                "mal_id = {}\nkind = \"{}\"\nname = \"{}\"\nslug = \"{}\"\nepisode_count = {}\nrepo_url = \"{}\"\nseason = {}\ntl = \"{}\"\ntlc = \"{}\"\nts = \"{}\"\nqc = \"{}\"\n",
                id, k, m.name.as_deref().unwrap_or(""), m.slug.as_deref().unwrap_or(""),
                m.episode_count.unwrap_or(0), m.repo_url.as_deref().unwrap_or(""),
                m.season, m.tl, m.tlc, m.ts, m.qc
            );
            if let Some(y) = m.year {
                out.push_str(&format!("year = {}\n", y));
            }
            if let Some(c) = m.episode_count_at_git {
                out.push_str(&format!("episode_count_at_git = {}\n", c));
            }
            out
        }
        _ => String::new(),
    }
}

fn meta_path(server_id: u64, channel_id: u64) -> std::path::PathBuf {
    std::path::PathBuf::from("DB")
        .join("config")
        .join(server_id.to_string())
        .join(channel_id.to_string())
        .join("meta.toml")
}

fn read_channel_meta(server_id: u64, channel_id: u64) -> ChannelMeta {
    let path = meta_path(server_id, channel_id);
    match std::fs::read_to_string(&path) {
        Ok(s) => toml::from_str(&s).unwrap_or_default(),
        Err(_) => ChannelMeta::default(),
    }
}

async fn write_channel_meta(server_id: u64, channel_id: u64, m: &ChannelMeta) -> Result<(), String> {
    let path = meta_path(server_id, channel_id);
    if let Some(parent) = path.parent() {
        tokio::fs::create_dir_all(parent).await.map_err(|e| e.to_string())?;
    }
    tokio::fs::write(&path, meta_to_toml(m)).await.map_err(|e| e.to_string())?;
    Ok(())
}

fn channel_kind_label(kind: ChannelType) -> Option<&'static str> {
    match kind {
        ChannelType::Text => Some("Text"),
        ChannelType::News => Some("Announcement"),
        ChannelType::Forum => Some("Forum"),
        ChannelType::PublicThread => Some("Thread"),
        ChannelType::PrivateThread => Some("Private Thread"),
        ChannelType::NewsThread => Some("Announcement Thread"),
        _ => None,
    }
}

async fn sync_guild_channels(ctx: &Context, guild_id: u64) {
    let gid = serenity::all::GuildId::new(guild_id);
    let mut list: Vec<serde_json::Value> = Vec::new();

    if let Ok(channels) = gid.channels(&ctx.http).await {
        for (id, ch) in channels {
            if let Some(label) = channel_kind_label(ch.kind) {
                list.push(serde_json::json!({ "id": id.get().to_string(), "name": ch.name, "kind": label }));
            }
        }
    }
    if let Ok(active) = gid.get_active_threads(&ctx.http).await {
        for ch in active.threads {
            if let Some(label) = channel_kind_label(ch.kind) {
                list.push(serde_json::json!({ "id": ch.id.get().to_string(), "name": ch.name, "kind": label }));
            }
        }
    }

    list.sort_by(|a, b| {
        a["name"].as_str().unwrap_or("").to_lowercase()
            .cmp(&b["name"].as_str().unwrap_or("").to_lowercase())
    });

    let dir = format!("DB/config/{}", guild_id);
    if let Err(e) = tokio::fs::create_dir_all(&dir).await {
        eprintln!("[channels] create_dir {} failed: {}", dir, e);
        return;
    }
    let path = format!("{}/channels.json", dir);
    match serde_json::to_string(&list) {
        Ok(s) => {
            if let Err(e) = tokio::fs::write(&path, s).await {
                eprintln!("[channels] write {} failed: {}", path, e);
            }
        }
        Err(e) => eprintln!("[channels] serialize failed: {}", e),
    }
}

const COMMAND_REGISTRATION_LOG: &str = "DB/log/discord-command-registration.log";

async fn write_command_registration_log(contents: &str) {
    if let Some(parent) = Path::new(COMMAND_REGISTRATION_LOG).parent() {
        if let Err(e) = tokio::fs::create_dir_all(parent).await {
            eprintln!("Failed to create command registration log directory: {}", e);
            return;
        }
    }
    match tokio::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(COMMAND_REGISTRATION_LOG)
        .await
    {
        Ok(mut file) => {
            if let Err(e) = file.write_all(contents.as_bytes()).await {
                eprintln!("Failed to write command registration log: {}", e);
            }
        }
        Err(e) => eprintln!("Failed to open command registration log: {}", e),
    }
}

async fn auto_detach_channel(server_id: u64, channel_id: u64) {
    let meta = read_channel_meta(server_id, channel_id);
    if meta.mal_id.is_none() && meta.repo_url.as_deref().map_or(true, str::is_empty) {
        return;
    }
    let path = meta_path(server_id, channel_id);
    match tokio::fs::remove_file(&path).await {
        Ok(()) => {
            println!(
                "[detach] auto-detached deleted channel {} in server {} (anime: {})",
                channel_id, server_id, meta.name.unwrap_or_default()
            );
            if let Some(parent) = path.parent() {
                let _ = tokio::fs::remove_dir(parent).await;
            }
        }
        Err(e) => eprintln!(
            "[detach] failed to remove meta for deleted channel {} in server {}: {}",
            channel_id, server_id, e
        ),
    }
}

async fn bootstrap_repo(
    fg: &Forgejo,
    owner_repo: &str,
    meta: &AnimeMeta,
    base_md: Option<String>,
    existing: Vec<String>,
) -> Result<Vec<String>, String> {
    let mut created: Vec<String> = Vec::new();

    let existing_nums: Vec<u32> = existing.iter()
        .filter_map(|n| n.trim_start_matches('0').parse::<u32>().ok().filter(|v| *v > 0).or_else(|| {
            if n == "0" { Some(0) } else { None }
        }))
        .collect();

    let empty_b64 = base64_encode("");

    for n in 1..=meta.episode_count {
        if existing_nums.contains(&n) { continue; }
        let folder = pad2(n);
        let path = format!("{}/.gitkeep", folder);
        fg.create_file(owner_repo, &path, &empty_b64, "bootstrap episode folder").await?;
        created.push(folder);
    }

    let has_readme = existing.iter().any(|n| n.eq_ignore_ascii_case("README.md"));
    let has_gitignore = existing.iter().any(|n| n.eq_ignore_ascii_case(".gitignore"));
    if !has_gitignore {
        fg.create_file(owner_repo, ".gitignore", &base64_encode("*.mkv\n"), "bootstrap gitignore").await?;
        created.push(".gitignore".to_string());
    }
    if let Some(readme) = base_md {
        let b64 = base64_encode(&readme);
        if has_readme {
            let sha = fg.get_file_sha(owner_repo, "README.md").await?
                .ok_or_else(|| "README.md disappeared between list and update".to_string())?;
            fg.update_file(owner_repo, "README.md", &b64, &sha, "bootstrap root readme").await?;
        } else {
            fg.create_file(owner_repo, "README.md", &b64, "bootstrap root readme").await?;
        }
        created.push("README.md".to_string());
    }

    Ok(created)
}

fn count_existing_episodes(existing: &[String], max: u32) -> u32 {
    existing.iter()
        .filter_map(|n| n.trim_start_matches('0').parse::<u32>().ok().filter(|&v| v >= 1))
        .filter(|&n| max == 0 || n <= max)
        .count() as u32
}

fn substitute_base_md(
    template: &str,
    meta: &AnimeMeta,
    repo_url: &str,
    episode_count_at_git: u32,
    season: u16,
    tl: &str,
    tlc: &str,
    ts: &str,
    qc: &str,
) -> String {
    let mut out = template.to_string();
    let pairs: Vec<(&str, String)> = vec![
        ("name", meta.name.clone()),
        ("slug", meta.slug.clone()),
        ("kind", kind_label(&meta.kind).to_string()),
        ("mal_id", meta.mal_id.to_string()),
        ("episode_count", meta.episode_count.to_string()),
        ("year", meta.year.map(|y| y.to_string()).unwrap_or_default()),
        ("repo_url", repo_url.to_string()),
        ("episode_count_at_git", episode_count_at_git.to_string()),
        ("season", season.to_string()),
        ("tl", tl.to_string()),
        ("tlc", tlc.to_string()),
        ("ts", ts.to_string()),
        ("qc", qc.to_string()),
    ];
    for (key, val) in &pairs {
        out = out.replace(&format!("%{}%", key), val);
    }
    out
}

async fn read_server_meta(server_id: u64) -> Result<(String, String, String), String> {
    let path = format!("DB/config/{}/meta.pandora", server_id);
    let s = tokio::fs::read_to_string(&path).await.map_err(|e| e.to_string())?;
    let mut lines = s.lines();
    let lang = lines.next().unwrap_or("tr").to_string();
    let forgejo = lines.next().unwrap_or("").to_string();
    let _channel_id = lines.next().unwrap_or("").to_string();
    let api_key = lines.next().unwrap_or("").to_string();
    Ok((lang, forgejo, api_key))
}

fn kind_label(k: &AnimeKind) -> &'static str {
    match k {
        AnimeKind::Movie => "Movie",
        AnimeKind::MultiEpisode => "MultiEpisode",
    }
}

async fn try_rename_channel_to_anime(ctx: &Context, channel_id: serenity::all::ChannelId, name: &str) -> Option<String> {
    let ch = channel_id.to_channel(&ctx.http).await.ok()?;
    let kind = match &ch {
        serenity::all::Channel::Guild(g) => g.kind,
        _ => return None,
    };
    let renamable = matches!(kind,
        ChannelType::Text
        | ChannelType::News
        | ChannelType::NewsThread
        | ChannelType::PublicThread
        | ChannelType::PrivateThread
        | ChannelType::Forum
    );
    if !renamable {
        return None;
    }
    let new_name: String = if name.chars().count() > 100 {
        name.chars().take(100).collect()
    } else {
        name.to_string()
    };
    channel_id.edit(&ctx.http, EditChannel::new().name(&new_name)).await.ok()?;
    Some(new_name)
}

#[serenity::async_trait]
impl EventHandler for Handler {
    async fn message(&self, context: Context, msg: Message) {
        if handle_configure_upload(&context, &msg).await { return; }
        let parts: Vec<&str> = msg.content.split_whitespace().collect();
        if parts.is_empty() { return; }
        if !msg.author.bot && user_blocked_from_bot(msg.author.id.get(), msg.guild_id) {
            return;
        }
        if handle_pnwatcher_message(&context, &msg, &self.tx).await {
            return;
        }
        // A command waiting on this person in this channel gets the first look, whatever they sent:
        // it knows what an answer to its own question looks like and leaves everything else alone.
        if !msg.author.bot
            && take_pending_answer(msg.author.id.get(), msg.channel_id.get(), msg.content.trim())
        {
            // The answer now shows in the command's own message, so the one it was typed in goes —
            // where the bot may manage messages. Where it may not, this fails and the message stays.
            let _ = msg.delete(&context).await;
            return;
        }
        // A bare number is how somebody answers an encode that listed a pack and asked which file.
        // Whether anything is actually waiting on this person in this channel is the queue's to
        // say, so every such message is passed along and nearly all of them match nothing. No
        // authorization check: the number can only select for a job its author already queued.
        if parts.len() == 1 && !msg.author.bot {
            if let Ok(index) = parts[0].parse::<u64>() {
                self.tx
                    .send(JobClass::Pick(PickRequest {
                        author: msg.author.id.get(),
                        channel_id: msg.channel_id.get(),
                        index,
                        frontend: pandora_toolchain::pnworker::frontend::Frontend::discord(context.clone(), msg.clone()),
                    }))
                    .await
                    .ok();
                return;
            }
        }
        // Only two words are text commands. Everything else anybody types in any channel stops
        // here, before `is_authorized` reads and parses the ranks file and up to five permission
        // files for a message that was never going to be dispatched.
        if !matches!(parts[0], "!enc" | "!ts") { return; }
        if !is_authorized(parts[0], msg.author.id.get()) { return; }

        match parts[0] {
            "!enc" => {
                msg.reply(context, "Lütfen yeni /encode komutunu kullanın.").await.unwrap();
            }
            "!ts" => {
                handle_ts_message(&context, &msg, &parts).await;
            }
            _ => {}
        }
    }

    async fn cache_ready(&self, ctx: Context, guilds: Vec<serenity::all::GuildId>) {
        for gid in guilds {
            sync_guild_channels(&ctx, gid.get()).await;
        }
    }

    async fn guild_create(&self, ctx: Context, guild: serenity::all::Guild, _is_new: Option<bool>) {
        sync_guild_channels(&ctx, guild.id.get()).await;
    }

    async fn channel_create(&self, ctx: Context, channel: serenity::all::GuildChannel) {
        sync_guild_channels(&ctx, channel.guild_id.get()).await;
    }

    async fn channel_update(&self, ctx: Context, _old: Option<serenity::all::GuildChannel>, new: serenity::all::GuildChannel) {
        sync_guild_channels(&ctx, new.guild_id.get()).await;
    }

    async fn channel_delete(&self, ctx: Context, channel: serenity::all::GuildChannel, _messages: Option<Vec<Message>>) {
        auto_detach_channel(channel.guild_id.get(), channel.id.get()).await;
        sync_guild_channels(&ctx, channel.guild_id.get()).await;
    }

    async fn thread_create(&self, ctx: Context, thread: serenity::all::GuildChannel) {
        sync_guild_channels(&ctx, thread.guild_id.get()).await;
    }

    async fn thread_delete(&self, ctx: Context, thread: serenity::all::PartialGuildChannel, _full_thread_data: Option<serenity::all::GuildChannel>) {
        auto_detach_channel(thread.guild_id.get(), thread.id.get()).await;
        sync_guild_channels(&ctx, thread.guild_id.get()).await;
    }

    async fn interaction_create(&self, ctx: Context, interaction: Interaction) {
        if let Interaction::Command(mut command) = interaction {
            if user_blocked_from_bot(command.user.id.get(), command.guild_id) {
                println!("[gate] BLOCKED_PROHIBIT user={} cmd={}", command.user.id.get(), command.data.name.as_str());
                let lang = read_lang(command.guild_id);
                or_report(command.create_response(&ctx, CreateInteractionResponse::Message(
                    CreateInteractionResponseMessage::new()
                        .content(pandora_toolchain::pnworker::messages::get_message(
                            pandora_toolchain::pnworker::messages::PNW_BLOCKED,
                            &lang,
                        ))
                        .ephemeral(true)
                )).await, "reply", &command);
                return;
            }
            if !is_authorized(command.data.name.as_str(), command.user.id.get()) {
                println!("[gate] BLOCKED user={} cmd={}", command.user.id.get(), command.data.name.as_str());
                or_report(command.create_response(&ctx, CreateInteractionResponse::Message(
                    CreateInteractionResponseMessage::new()
                        .content("Yetkisiz işlem.\nGeliştiricimden izin isteyin.")
                        .ephemeral(true)
                )).await, "reply", &command);
                return;
            }
            if requires_server_admin(command.data.name.as_str()) && !has_server_admin_access(&command) {
                println!("[gate] BLOCKED_NON_ADMIN user={} cmd={}", command.user.id.get(), command.data.name.as_str());
                or_report(command.create_response(&ctx, CreateInteractionResponse::Message(
                    CreateInteractionResponseMessage::new()
                        .content("This server-scoped command requires the Discord Server Administrator permission.")
                        .ephemeral(true)
                )).await, "reply", &command);
                return;
            }
            println!("[gate] ALLOWED user={} cmd={}", command.user.id.get(), command.data.name.as_str());
            // A release number typed where an episode goes, in a channel watching a feed, becomes
            // the episode before any handler reads it.
            let release_typed = translate_release_episode(&mut command);
            match command.data.name.as_str() {
                "help" => {
                    handle_help_command(&ctx, &command).await;
                }
                "providers" => {
                    handle_providers(&ctx, &command).await;
                }
                "encode" => {
                    handle_encode_command(&ctx, &command, &self.tx).await;
                }
                "studio" => {
                    handle_studio(&ctx, &command, &self.tx).await;
                }
                "subs" => {
                    if let Some(mut job) = handle_subs(&ctx, &command).await {
                        job.pick_file_first();
                        self.tx.send(JobClass::Job(job)).await.unwrap();
                    }
                }
                "caramel-analysis" | "caramel-analysis-encode" => {
                    let fast = command.data.name == "caramel-analysis-encode";
                    if let Some(mut job) = handle_caramel(&ctx, &command, fast).await {
                        job.pick_file_first();
                        self.tx.send(JobClass::Job(job)).await.unwrap();
                    }
                }
                "backup" => {
                    let keep = match keep_request_from_options(&ctx, &command).await {
                        Some(keep) => keep,
                        None => return,
                    };
                    let torrent_url = match required_trimmed_option(&ctx, &command, "torrent", "Torrent URL").await {
                        Some(url) => url,
                        None => return,
                    };

                    if let Some(mut job) = handle_backup(&ctx, &command, torrent_url).await {
                        job.keep = keep;
                        // A pack has no single file to back up; the job lists it and asks which.
                        job.pick_file_first();
                        self.tx.send(JobClass::Job(job)).await.unwrap();
                    }
                }
                "episode-file" => {
                    if let Some(job) = handle_episode_file(&ctx, &command).await {
                        self.tx.send(JobClass::Job(job)).await.unwrap();
                    }
                }
                "distribute" => {
                    let link = match required_trimmed_option(&ctx, &command, "link", "Source link").await {
                        Some(link) => link,
                        None => return,
                    };
                    if let Some(mut job) = handle_distribute(&ctx, &command, link).await {
                        job.pick_file_first();
                        self.tx.send(JobClass::Job(job)).await.unwrap();
                    }
                }
                "backupall" => {
                    let torrent_url = match required_trimmed_option(&ctx, &command, "torrent", "Torrent URL").await {
                        Some(url) => url,
                        None => return,
                    };

                    if let Some(mut job) = handle_backup(&ctx, &command, torrent_url).await {
                        job.job_type = JobType::BackupAll;
                        self.tx.send(JobClass::Job(job)).await.unwrap();
                    }
                }
                "configure" => {
                    handle_configure(&ctx, &command).await;
                }
                "edit" => {
                    handle_edit(&ctx, &command).await;
                }
                "touchwatermark" => {
                    handle_touchwatermark(&ctx, &command).await;
                }
                "touchlogo" => {
                    handle_touchlogo(&ctx, &command).await;
                }
                "touchapi" => {
                    handle_addapi(&ctx, &command).await;
                }
                "gettranslation" => {
                    handle_gettranslation(&ctx, &command).await;
                }
                "touchtranslation" => {
                    handle_addtranslation(&ctx, &command).await;
                }
                "gettranslationall" => {
                    handle_gettranslationall(&ctx, &command).await;
                }
                "touchtranslationall" => {
                    handle_addtranslationall(&ctx, &command).await;
                }
                "genwitchtoken" => {
                    handle_genwitchtoken(&ctx, &command).await;
                }
                "signature" => {
                    handle_signature(&ctx, &command).await;
                }
                "teenode" => {
                    handle_teenode(&ctx, &command).await;
                }
                "gentoken" => {
                    handle_gentoken(&ctx, &command).await;
                }
                "exportdrive" => {
                    handle_exportdrive(&ctx, &command).await;
                }
                "keyvault" => {
                    handle_keyvault(&ctx, &command).await;
                }
                "lstoken" => {
                    handle_lstoken(&ctx, &command).await;
                }
                "rmtoken" => {
                    handle_rmtoken(&ctx, &command).await;
                }
                "touchflavor" => {
                    handle_touchflavor(&ctx, &command).await;
                }
                "lsflavor" => {
                    handle_lsflavor(&ctx, &command).await;
                }
                "rmflavor" => {
                    handle_rmflavor(&ctx, &command).await;
                }
                "lspool" => {
                    handle_lspool(&ctx, &command).await;
                }
                "touchpool" => {
                    handle_touchpool(&ctx, &command).await;
                }
                "rmpool" => {
                    handle_rmpool(&ctx, &command).await;
                }
                "lsnode" => {
                    handle_lsnode(&ctx, &command).await;
                }
                "drainnode" => {
                    handle_drainnode(&ctx, &command).await;
                }
                "rmnode" => {
                    handle_rmnode(&ctx, &command).await;
                }
                "limit" => {
                    handle_limit(&ctx, &command).await;
                }
                "lsworker" => {
                    handle_lsworker(&ctx, &command).await;
                }
                "touchworker" => {
                    handle_touchworker(&ctx, &command).await;
                }
                "rmworker" => {
                    handle_rmworker(&ctx, &command).await;
                }
                "catlogs" => {
                    handle_catlogs(&ctx, &command).await;
                }
                "refreshcache" => {
                    handle_refreshcache(&ctx, &command).await;
                }
                "lsauth" => {
                    handle_lsauth(&ctx, &command).await;
                }
                "changerank" => {
                    handle_changerank(&ctx, &command).await;
                }
                "acixconfirm" => {
                    handle_acixconfirm(&ctx, &command).await;
                }
                "acixunpublish" => {
                    handle_acixunpublish(&ctx, &command).await;
                }
                "akiraconfirm" => {
                    handle_akiraconfirm(&ctx, &command).await;
                }
                "openanimeconfirm" => {
                    handle_openanimeconfirm(&ctx, &command).await;
                }
                "anizmconfirm" => {
                    handle_anizmconfirm(&ctx, &command).await;
                }
                "publish" => {
                    handle_publish(&ctx, &command).await;
                }
                "font" => {
                    handle_font(&ctx, &command).await;
                }
                "cfont" => {
                    handle_cfont(&ctx, &command).await;
                }
                "fontcheck" => {
                    handle_fontcheck(&ctx, &command).await;
                }
                "readmebase" => {
                    handle_readmebase(&ctx, &command).await;
                }
                "touchoutro" => {
                    handle_addoutro(&ctx, &command).await;
                }
                "touchintro" => {
                    handle_addintro(&ctx, &command).await;
                }
                "auth" => {
                    handle_auth(&ctx, &command).await;
                }
                "rm" => {
                    handle_remove(&ctx, &command).await;
                }
                "hearts" => {
                    let response_msg = match working_response(&ctx, &command, "...").await {
                        Some(m) => m,
                        None => return,
                    };
                    self.tx.send(JobClass::HalfJob(HalfJob::new_hearts(
                        command.user.id.get(),
                        command.channel_id.get(),
                        response_msg.id.get(),
                        ctx.clone(),
                        response_msg,
                    ))).await.ok();
                }
                "workers" => {
                    let response_msg = match working_response(&ctx, &command, "...").await {
                        Some(m) => m,
                        None => return,
                    };
                    self.tx.send(JobClass::HalfJob(HalfJob::new_workers(
                        command.user.id.get(),
                        command.channel_id.get(),
                        response_msg.id.get(),
                        ctx.clone(),
                        response_msg,
                    ))).await.ok();
                }
                "attach" => {
                    handle_attach(&ctx, &command).await;
                }
                "init" => {
                    handle_init(&ctx, &command).await;
                }
                "destruct" => {
                    handle_destruct(&ctx, &command).await;
                }
                "detach" => {
                    handle_detach(&ctx, &command).await;
                }
                "smartcode" => {
                    match subcommand_options(&command).map(|(name, _)| name).unwrap_or("do") {
                        "do" => {
                            if let Some(job) = handle_smartcode(&ctx, &command).await {
                                self.tx.send(JobClass::Job(job)).await.unwrap();
                            }
                        }
                        "keep" => {
                            if let Some(mut job) = handle_smartcode(&ctx, &command).await {
                                job.keep = Some(KeepRequest::new(option_trimmed(&command, "keyword")));
                                self.tx.send(JobClass::Job(job)).await.unwrap();
                            }
                        }
                        "preview" => {
                            if let Some(job) = handle_smartcode_preview(&ctx, &command).await {
                                self.tx.send(JobClass::Job(job)).await.unwrap();
                            }
                        }
                        other => {
                            command_error(&ctx, &command, format!("Unknown smartcode subcommand `{}`.", other)).await;
                        }
                    }
                }
                "merge" => {
                    handle_merge(&ctx, &command).await;
                }
                "release" => {
                    handle_release(&ctx, &command).await;
                }
                "source" => {
                    handle_source(&ctx, &command, &self.tx).await;
                }
                "watch" => {
                    handle_watch(&ctx, &command).await;
                }
                "tutorial" => {
                    handle_tutorial(&ctx, &command).await;
                }
                "smartlist" => {
                    handle_smartlist(&ctx, &command).await;
                }
                "attribute" => {
                    handle_attribute(&ctx, &command).await;
                }
                "link" => {
                    handle_link(&ctx, &command).await;
                }
                "alias" => {
                    handle_alias(&ctx, &command).await;
                }
                "get" => {
                    handle_get(&ctx, &command).await;
                }
                "job" => {
                    handle_job(&ctx, &command).await;
                }
                "gitsync" => {
                    let response_msg = match working_response(&ctx, &command, "Tüm işlemler kapatılıyor.").await {
                        Some(m) => m,
                        None => return,
                    };
                    self.tx.send(JobClass::HalfJob(HalfJob::new_gitsync(
                        command.user.id.get(),
                        command.channel_id.get(),
                        response_msg.id.get(),
                        ctx.clone(),
                        response_msg,
                    ))).await.ok();
                }
                "gitforce" => {
                    let response_msg = match working_response(&ctx, &command, "Tüm işlemler kapatılıyor.").await {
                        Some(m) => m,
                        None => return,
                    };
                    self.tx.send(JobClass::HalfJob(HalfJob::new_gitforce(
                        command.user.id.get(),
                        command.channel_id.get(),
                        response_msg.id.get(),
                        ctx.clone(),
                        response_msg,
                    ))).await.ok();
                }
                "gitquery" => {
                    let response_msg = match working_response(&ctx, &command, "Git query hazırlanıyor.").await {
                        Some(m) => m,
                        None => return,
                    };
                    self.tx.send(JobClass::HalfJob(HalfJob::new_gitquery(
                        command.user.id.get(),
                        command.channel_id.get(),
                        response_msg.id.get(),
                        ctx.clone(),
                        response_msg,
                    ))).await.ok();
                }
                "restart" => {
                    let text = command_message(&command, RESTART_PROGRESS);
                    let response_msg = match working_response(&ctx, &command, &text).await {
                        Some(m) => m,
                        None => return,
                    };
                    self.tx.send(JobClass::HalfJob(HalfJob::new_restart(
                        command.user.id.get(),
                        command.channel_id.get(),
                        response_msg.id.get(),
                        ctx.clone(),
                        response_msg,
                    ))).await.ok();
                }
                "build-ffmpeg" => {
                    handle_build_ffmpeg(&ctx, &command).await;
                }
                _ => {}
            }
            if let Some((typed, episode)) = release_typed {
                release_note(&ctx, &command, typed, episode).await;
            }
        } else if let Interaction::Autocomplete(autocomplete) = interaction {
            let command_name = autocomplete.data.name.as_str();
            let allowed = !user_blocked_from_bot(autocomplete.user.id.get(), autocomplete.guild_id)
                && is_authorized(command_name, autocomplete.user.id.get())
                && (!requires_server_admin(command_name) || has_server_admin_access(&autocomplete));
            if !allowed {
                // An empty choice list is the only refusal an autocomplete has: there is no way to
                // put a reason in front of the person typing, and Discord draws it the same as a
                // lookup that failed. So the reason goes here, where the command gate's own
                // BLOCKED lines already are — otherwise the one visible symptom of a rank problem
                // is an option list that looks broken.
                println!(
                    "[gate] BLOCKED_AUTOCOMPLETE user={} cmd={} (the empty option list is this, not a lookup failure)",
                    autocomplete.user.id.get(),
                    command_name,
                );
                autocomplete.create_response(
                    &ctx,
                    CreateInteractionResponse::Autocomplete(
                        serenity::builder::CreateAutocompleteResponse::new()
                    ),
                ).await.ok();
                return;
            }
            // The `job` option means the same thing on every command that has it.
            if handle_job_autocomplete(&ctx, &autocomplete).await {
                return;
            }
            match command_name {
                "gentoken" => handle_gentoken_autocomplete(&ctx, &autocomplete).await,
                "cfont" => handle_cfont_autocomplete(&ctx, &autocomplete).await,
                "edit" => handle_edit_autocomplete(&ctx, &autocomplete).await,
                "anizmconfirm" => handle_anizmconfirm_autocomplete(&ctx, &autocomplete).await,
                "publish" => handle_publish_autocomplete(&ctx, &autocomplete).await,
                "attribute" => handle_attribute_autocomplete(&ctx, &autocomplete).await,
                _ => {}
            }
        } else if let Interaction::Modal(modal) = interaction {
            if user_blocked_from_bot(modal.user.id.get(), modal.guild_id) {
                return;
            }
            if modal.data.custom_id.starts_with("pnconfig:") {
                handle_configure_modal(&ctx, &modal).await;
            }
        } else if let Interaction::Component(component) = interaction {
            if user_blocked_from_bot(component.user.id.get(), component.guild_id) {
                return;
            }
            if component.data.custom_id.starts_with("pnconfig:") {
                handle_configure_component(&ctx, &component).await;
            } else if component.data.custom_id.starts_with("pntutorial:") {
                handle_tutorial_component(&ctx, &component).await;
            } else if component.data.custom_id.starts_with("pnhelp:") {
                handle_help_component(&ctx, &component).await;
            } else if component.data.custom_id.starts_with("pnprobe:") {
                handle_probe_component(&ctx, &component).await;
            } else if component.data.custom_id.starts_with("pnbatch:") {
                handle_batch_component(&ctx, &component, &self.tx).await;
            } else if component.data.custom_id.starts_with("pnwatch:") {
                handle_watch_component(&ctx, &component).await;
            } else if component.data.custom_id.starts_with("pnsource:") {
                handle_source_component(&ctx, &component).await;
            }
        }
    }

    async fn ready(&self, ctx: Context, ready: Ready) {
        println!("{} is connected!", ready.user.name);
        println!("Bot ID: {}", ready.user.id);
        println!("Serving {} guilds", ready.guilds.len());

        ctx.set_presence(
            Some(ActivityData::custom(pandora_toolchain::pnworker::presence::idle_presence_text().await)),
            OnlineStatus::Online,
        );
        pandora_toolchain::pnworker::presence::set_global_context(ctx.clone());
        start_watch_poller(ctx.clone());

        let keep_option = CreateCommandOption::new(
            CommandOptionType::Boolean,
            "keep",
            "Keep output locally for /encode key instead of uploading"
        ).required(false);
        let keyword_option = CreateCommandOption::new(
            CommandOptionType::String,
            "keyword",
            "Existing keep keyword; omit for New keyword"
        ).required(false);
        let mut help_section_option = CreateCommandOption::new(
            CommandOptionType::String,
            "section",
            "Help section"
        ).required(false);
        for section in HELP_SECTIONS {
            help_section_option = help_section_option.add_string_choice(section.title, section.slug);
        }
        let help_command = CreateCommand::new("help")
            .description("Open an interactive command guide")
            .add_option(help_section_option);
        let encode_command = CreateCommand::new("encode")
            .description("Encode, keep, or join video outputs")
            .add_option(
                CreateCommandOption::new(CommandOptionType::SubCommand, "do", "Encode with an attached subtitle file")
                    .add_sub_option(
                        CreateCommandOption::new(CommandOptionType::String, "torrent", "Torrent URL, magnet link, or Google Drive link")
                            .required(true)
                    )
                    .add_sub_option(
                        CreateCommandOption::new(CommandOptionType::Attachment, "subtitle", "Subtitle file (.ass, .srt, ...), or a .zip of several to encode a whole pack")
                            .required(true)
                    )
            )
            .add_option(
                CreateCommandOption::new(CommandOptionType::SubCommand, "link", "Encode with a subtitle fetched from a URL")
                    .add_sub_option(
                        CreateCommandOption::new(CommandOptionType::String, "torrent", "Torrent URL, magnet link, or Google Drive link")
                            .required(true)
                    )
                    .add_sub_option(
                        CreateCommandOption::new(CommandOptionType::String, "subtitle_url", "URL to a subtitle file (raw or GitHub blob)")
                            .required(true)
                    )
            )
            .add_option(
                CreateCommandOption::new(CommandOptionType::SubCommand, "keep", "Encode and keep the output locally")
                    .add_sub_option(
                        CreateCommandOption::new(CommandOptionType::String, "torrent", "Torrent URL, magnet link, or Google Drive link")
                            .required(true)
                    )
                    .add_sub_option(
                        CreateCommandOption::new(CommandOptionType::Attachment, "subtitle", "Subtitle file (.ass, .srt, .vtt, .ssa, ...; converted to ASS)")
                            .required(true)
                    )
                    .add_sub_option(keyword_option.clone())
            )
            .add_option(
                CreateCommandOption::new(CommandOptionType::SubCommand, "key", "Join kept keyword outputs and upload")
                    .add_sub_option(
                        CreateCommandOption::new(CommandOptionType::String, "keywords", "Comma-separated keep keywords")
                            .required(true)
                    )
                    .add_sub_option(
                        CreateCommandOption::new(CommandOptionType::Attachment, "subtitle", "Subtitle file; required for backup keywords (converted to ASS)")
                            .required(false)
                    )
            );

        let studio_command = CreateCommand::new("studio")
            .description("Edit kept videos with collaborative audio tracks")
            .add_option(
                CreateCommandOption::new(CommandOptionType::SubCommand, "create", "Create a Studio from ordered keep keywords")
                    .add_sub_option(CreateCommandOption::new(CommandOptionType::String, "keywords", "Comma-separated keep keywords").required(true))
            )
            .add_option(
                CreateCommandOption::new(CommandOptionType::SubCommand, "keywords", "Replace the Studio's ordered source keeps")
                    .add_sub_option(CreateCommandOption::new(CommandOptionType::String, "keywords", "Comma-separated keep keywords").required(true))
            )
            .add_option(
                CreateCommandOption::new(CommandOptionType::SubCommand, "details", "Show a Studio's sources, tracks, and expiry")
                    .add_sub_option(CreateCommandOption::new(CommandOptionType::String, "studio_id", "Optional owned Studio ID; defaults to current").required(false))
            )
            .add_option(
                CreateCommandOption::new(CommandOptionType::SubCommand, "switch", "Switch to another Studio you own")
                    .add_sub_option(CreateCommandOption::new(CommandOptionType::String, "studio_id", "Owned Studio ID").required(true))
            )
            .add_option(CreateCommandOption::new(CommandOptionType::SubCommand, "extend", "Permanently use a 7-day inactivity timeout"))
            .add_option(CreateCommandOption::new(CommandOptionType::SubCommand, "disown", "Leave your current Studio"))
            .add_option(
                CreateCommandOption::new(CommandOptionType::SubCommand, "reown", "Reattach your last or a shared Studio")
                    .add_sub_option(CreateCommandOption::new(CommandOptionType::String, "studio_id", "Optional shared Studio ID").required(false))
            )
            .add_option(
                CreateCommandOption::new(CommandOptionType::SubCommand, "insert", "Overlay an audio track on the source audio")
                    .add_sub_option(CreateCommandOption::new(CommandOptionType::Attachment, "audio", "Audio attachment").required(true))
            )
            .add_option(
                CreateCommandOption::new(CommandOptionType::SubCommand, "override", "Replace source audio during an audio track")
                    .add_sub_option(CreateCommandOption::new(CommandOptionType::Attachment, "audio", "Audio attachment").required(true))
            )
            .add_option(
                CreateCommandOption::new(CommandOptionType::SubCommand, "duck", "Lower all other audio while this track plays")
                    .add_sub_option(CreateCommandOption::new(CommandOptionType::Attachment, "audio", "Audio attachment").required(true))
                    .add_sub_option(CreateCommandOption::new(CommandOptionType::Integer, "volume", "Target volume percentage for other audio")
                        .required(true).min_int_value(0).max_int_value(100))
                    .add_sub_option(CreateCommandOption::new(CommandOptionType::Number, "fade", "Fade-down and fade-up time in seconds")
                        .required(true).min_number_value(0.0).max_number_value(3600.0))
            )
            .add_option(
                CreateCommandOption::new(CommandOptionType::SubCommand, "edittrack", "Edit a Studio track's volume, type, or Duck settings")
                    .add_sub_option(CreateCommandOption::new(CommandOptionType::Integer, "track", "Stable track number").required(true).min_int_value(1))
                    .add_sub_option(
                        CreateCommandOption::new(CommandOptionType::Integer, "volume", "Track's own volume percentage (0-500)")
                            .required(false).min_int_value(0).max_int_value(500)
                    )
                    .add_sub_option(
                        CreateCommandOption::new(CommandOptionType::String, "type", "Track type")
                            .required(false)
                            .add_string_choice("Insert", "insert")
                            .add_string_choice("Override", "override")
                            .add_string_choice("Duck", "duck")
                    )
                    .add_sub_option(
                        CreateCommandOption::new(CommandOptionType::Integer, "duck_volume", "Duck target percentage for other audio (0-100)")
                            .required(false).min_int_value(0).max_int_value(100)
                    )
                    .add_sub_option(
                        CreateCommandOption::new(CommandOptionType::Number, "fade", "Duck fade time in seconds each way")
                            .required(false).min_number_value(0.0).max_number_value(3600.0)
                    )
            )
            .add_option(
                CreateCommandOption::new(CommandOptionType::SubCommand, "move", "Move a Studio track to a frame or time offset")
                    .add_sub_option(CreateCommandOption::new(CommandOptionType::Integer, "track", "Stable track number").required(true).min_int_value(1))
                    .add_sub_option(CreateCommandOption::new(CommandOptionType::String, "offset", "Absolute or relative: 30s, +5s, -00:03, +24f").required(true))
            )
            .add_option(
                CreateCommandOption::new(CommandOptionType::SubCommand, "cut", "Trim time from a Studio track")
                    .add_sub_option(CreateCommandOption::new(CommandOptionType::Integer, "track", "Stable track number").required(true).min_int_value(1))
                    .add_sub_option(
                        CreateCommandOption::new(CommandOptionType::String, "side", "Side or sides to trim")
                            .required(true)
                            .add_string_choice("Start", "start")
                            .add_string_choice("End", "end")
                            .add_string_choice("Both", "both")
                    )
                    .add_sub_option(
                        CreateCommandOption::new(CommandOptionType::Number, "seconds", "Seconds to remove from each selected side")
                            .required(true).min_number_value(0.001).max_number_value(86_400.0)
                    )
            )
            .add_option(
                CreateCommandOption::new(CommandOptionType::SubCommand, "remove", "Remove a Studio audio track")
                    .add_sub_option(CreateCommandOption::new(CommandOptionType::Integer, "track", "Stable track number").required(true).min_int_value(1))
            )
            .add_option(
                CreateCommandOption::new(CommandOptionType::SubCommand, "preview", "Upload a short Dummy MP4 of one track or timeline position")
                    .add_sub_option(CreateCommandOption::new(CommandOptionType::Integer, "track", "Stable track number; omit to preview a timeline position")
                        .required(false).min_int_value(1))
                    .add_sub_option(
                        CreateCommandOption::new(CommandOptionType::String, "position", "Which part to preview; relative to the track when one is given")
                            .required(false)
                            .add_string_choice("Start", "start")
                            .add_string_choice("Middle", "middle")
                            .add_string_choice("End", "end")
                    )
                    .add_sub_option(
                        CreateCommandOption::new(CommandOptionType::Number, "duration", "Preview length in seconds (1-300)")
                            .required(false).min_number_value(1.0).max_number_value(300.0)
                    )
            )
            .add_option(CreateCommandOption::new(CommandOptionType::SubCommand, "timeline", "Upload a visual Studio timeline"))
            .add_option(CreateCommandOption::new(CommandOptionType::SubCommand, "done", "Render and upload the current Studio mix"));

        let commands = vec![
            help_command,
            CreateCommand::new("providers")
                .description("Show attached provider APIs"),
            encode_command,
            studio_command,
            CreateCommand::new("hearts")
                .description("Check the health of all worker threads"),
            CreateCommand::new("workers")
                .description("Show active worker slots and assigned jobs"),
            CreateCommand::new("subs")
                .description("Extract the subtitle tracks embedded in a video")
                .add_option(
                    CreateCommandOption::new(CommandOptionType::String, "torrent", "Torrent URL, magnet link, Google Drive link, or direct video link")
                        .required(true)
                ),
            CreateCommand::new("caramel-analysis")
                .description("Give every scene of a source its own CRF from its content, without encoding it")
                .add_option(
                    CreateCommandOption::new(CommandOptionType::String, "source", "Torrent URL, magnet link, Google Drive link, or direct video link")
                        .required(true)
                )
                .add_option(CreateCommandOption::new(CommandOptionType::String, "preset", "Preset to anchor at (default: this server's preset)"))
                .add_option(
                    CreateCommandOption::new(CommandOptionType::Number, "anchor", "CRF to anchor at instead of the preset's own")
                        .min_number_value(0.0)
                        .max_number_value(51.0)
                )
                .add_option(CreateCommandOption::new(CommandOptionType::Boolean, "verify", "Also encode the most-moved scenes and measure SSIM/PSNR (slow)"))
                .add_option(CreateCommandOption::new(CommandOptionType::String, "verify_crfs", "Fixed CRFs to compare the scene CRFs with, e.g. 16,18 (default: the anchor)")),
            CreateCommand::new("caramel-analysis-encode")
                .description("Caramel Analysis after fast test encodes, then the episode encoded at its CRFs on Drive + HLS")
                .add_option(
                    CreateCommandOption::new(CommandOptionType::String, "source", "Torrent URL, magnet link, Google Drive link, or direct video link")
                        .required(true)
                )
                .add_option(CreateCommandOption::new(CommandOptionType::String, "preset", "Preset to anchor at (default: this server's preset)"))
                .add_option(
                    CreateCommandOption::new(CommandOptionType::Number, "anchor", "CRF to anchor at instead of the preset's own")
                        .min_number_value(0.0)
                        .max_number_value(51.0)
                )
                .add_option(CreateCommandOption::new(CommandOptionType::Boolean, "verify", "Also encode the most-moved scenes and measure SSIM/PSNR (slow)"))
                .add_option(CreateCommandOption::new(CommandOptionType::String, "verify_crfs", "Fixed CRFs to compare the scene CRFs with, e.g. 16,18 (default: the anchor)")),
            CreateCommand::new("gitsync")
                .description("Sync with the git repo"),
            CreateCommand::new("gitforce")
                .description("Reset onto origin, bump the build, and make every node reset too"),
            CreateCommand::new("gitquery")
                .description("Disable new encodes, then sync git after current encodes finish"),
            CreateCommand::new("restart")
                .description("Restart the bot on its current checkout, without a git sync"),
            CreateCommand::new("build-ffmpeg")
                .description("Compile ffmpeg for this machine's CPU into DB/bin")
                .add_option(
                    CreateCommandOption::new(CommandOptionType::Boolean, "clean", "Discard the previous build tree first")
                        .required(false)
                ),
            CreateCommand::new("backup")
                .description("Download torrent and upload MKV to GDrive without release")
                .add_option(
                    CreateCommandOption::new(CommandOptionType::String, "torrent", "Torrent URL, magnet link, Google Drive link, or direct video link")
                        .required(true)
                )
                .add_option(keep_option.clone())
                .add_option(keyword_option.clone()),
            CreateCommand::new("episode-file")
                .description("Back up an attached episode's source file to Drive and get its link")
                .add_option(
                    CreateCommandOption::new(CommandOptionType::Integer, "episode", "Episode number (1-based)")
                        .required(true)
                        .min_int_value(1)
                ),
            CreateCommand::new("distribute")
                .description("Download a video unchanged and upload it to Drive, Byse, LuluStream and Voe")
                .add_option(
                    CreateCommandOption::new(CommandOptionType::String, "link", "Torrent URL, magnet link, Google Drive link, or direct video link")
                        .required(true)
                ),
            CreateCommand::new("backupall")
                .description("Download a torrent and upload every MKV to GDrive")
                .add_option(
                    CreateCommandOption::new(CommandOptionType::String, "torrent", "Torrent URL or magnet link")
                        .required(true)
                ),
            CreateCommand::new("attach")
                .description("Attach a MyAnimeList anime to this channel and bootstrap an existing GitHub repo")
                .add_option(
                    CreateCommandOption::new(CommandOptionType::String, "mal", "MyAnimeList link (e.g. https://myanimelist.net/anime/52991)")
                        .required(true)
                )
                .add_option(
                    CreateCommandOption::new(CommandOptionType::String, "repo", "GitHub repo link (e.g. https://github.com/owner/repo)")
                        .required(true)
                )
                .add_option(
                    CreateCommandOption::new(CommandOptionType::Integer, "season", "Season number (1 for the first season, 2 for a sequel, …). Defaults to 1.")
                        .required(false)
                        .min_int_value(1)
                )
                .add_option(
                    CreateCommandOption::new(CommandOptionType::String, "tl", "Translator credit (defaults to `---`)")
                        .required(false)
                )
                .add_option(
                    CreateCommandOption::new(CommandOptionType::String, "tlc", "Translation checker credit (defaults to `---`)")
                        .required(false)
                )
                .add_option(
                    CreateCommandOption::new(CommandOptionType::String, "ts", "Typesetter credit (defaults to `---`)")
                        .required(false)
                )
                .add_option(
                    CreateCommandOption::new(CommandOptionType::String, "qc", "Quality checker credit (defaults to `---`)")
                        .required(false)
                ),
            CreateCommand::new("init")
                .description("Attach a MyAnimeList anime to this channel and create a new GitHub repo for it")
                .add_option(
                    CreateCommandOption::new(CommandOptionType::String, "mal", "MyAnimeList link (e.g. https://myanimelist.net/anime/52991)")
                        .required(true)
                )
                .add_option(
                    CreateCommandOption::new(CommandOptionType::Integer, "season", "Season number (1 for the first season, 2 for a sequel, …). Defaults to 1.")
                        .required(false)
                        .min_int_value(1)
                )
                .add_option(
                    CreateCommandOption::new(CommandOptionType::String, "tl", "Translator credit (defaults to `---`)")
                        .required(false)
                )
                .add_option(
                    CreateCommandOption::new(CommandOptionType::String, "tlc", "Translation checker credit (defaults to `---`)")
                        .required(false)
                )
                .add_option(
                    CreateCommandOption::new(CommandOptionType::String, "ts", "Typesetter credit (defaults to `---`)")
                        .required(false)
                )
                .add_option(
                    CreateCommandOption::new(CommandOptionType::String, "qc", "Quality checker credit (defaults to `---`)")
                        .required(false)
                ),
            CreateCommand::new("destruct")
                .description("Delete the GitHub repo of the attached anime and detach this channel"),
            CreateCommand::new("detach")
                .description("Detach this channel from its attached anime (the GitHub repo is left untouched)"),
            CreateCommand::new("smartcode")
                .description("Merge attached TL/TS subtitles, then encode or preview an episode")
                .add_option(
                    CreateCommandOption::new(CommandOptionType::SubCommand, "do", "Merge subtitles and encode the episode")
                        .add_sub_option(
                            CreateCommandOption::new(CommandOptionType::Integer, "episode", "Episode number (1-based)")
                                .required(true)
                                .min_int_value(1)
                        )
                        .add_sub_option(
                            CreateCommandOption::new(CommandOptionType::String, "link", "Source link. Falls back to SOURCE.md if omitted.")
                                .required(false)
                        )
                )
                .add_option(
                    CreateCommandOption::new(CommandOptionType::SubCommand, "keep", "Merge, encode, and keep the episode locally")
                        .add_sub_option(
                            CreateCommandOption::new(CommandOptionType::Integer, "episode", "Episode number (1-based)")
                                .required(true)
                                .min_int_value(1)
                        )
                        .add_sub_option(
                            CreateCommandOption::new(CommandOptionType::String, "link", "Source link. Falls back to SOURCE.md if omitted.")
                                .required(false)
                        )
                        .add_sub_option(keyword_option.clone())
                )
                .add_option(
                    CreateCommandOption::new(CommandOptionType::SubCommand, "preview", "Render 1-3 typeset preview screenshots")
                        .add_sub_option(
                            CreateCommandOption::new(CommandOptionType::Integer, "episode", "Episode number (1-based)")
                                .required(true)
                                .min_int_value(1)
                        )
                        .add_sub_option(
                            CreateCommandOption::new(CommandOptionType::String, "link", "Source link. Falls back to SOURCE.md if omitted.")
                                .required(false)
                        )
                        .add_sub_option(
                            CreateCommandOption::new(CommandOptionType::Integer, "cooldown", "Post-shot cooldown in seconds (0 disables it)")
                                .required(false)
                                .min_int_value(0)
                                .max_int_value(3600)
                        )
                ),
            CreateCommand::new("merge")
                .description("Merge the channel's attached TL and TS subtitles for an episode and upload the release ASS")
                .add_option(
                    CreateCommandOption::new(CommandOptionType::Integer, "episode", "Episode number (1-based)")
                        .required(true)
                        .min_int_value(1)
                )
                .add_option(
                    CreateCommandOption::new(CommandOptionType::String, "link", "Source link. Falls back to SOURCE.md if omitted.")
                        .required(false)
                ),
            CreateCommand::new("release")
                .description("Upload release fonts to Google Drive for an existing episode release ASS")
                .add_option(
                    CreateCommandOption::new(CommandOptionType::Integer, "episode", "Episode number (1-based)")
                        .required(true)
                        .min_int_value(1)
                ),
            CreateCommand::new("source")
                .description("Write the SOURCE.md for an episode's folder, or for every episode of a pack")
                // Discord lists required options first, so `link` leads now that `episode` is optional.
                .add_option(
                    CreateCommandOption::new(CommandOptionType::String, "link", "Source link (torrent URL, magnet link, or Google Drive link)")
                        .required(true)
                )
                .add_option(
                    CreateCommandOption::new(CommandOptionType::Integer, "episode", "Episode number (1-based). Omit to match every episode of a season pack.")
                        .required(false)
                        .min_int_value(1)
                ),
            CreateCommand::new("watch")
                .description("Watch a release feed and write each new episode's SOURCE.md")
                .add_option(
                    CreateCommandOption::new(CommandOptionType::String, "feed", "Nyaa search, Nyaa link, or RSS link. Omit to see this channel's watch.")
                        .required(false)
                )
                .add_option(
                    CreateCommandOption::new(CommandOptionType::Boolean, "stop", "Stop watching releases in this channel")
                        .required(false)
                ),
            CreateCommand::new("attribute")
                .description("Styles and credit lines this channel's releases are built with")
                .add_option(
                    CreateCommandOption::new(CommandOptionType::SubCommand, "set", "Set the styles file and/or add a credit dialogue")
                        .add_sub_option(
                            CreateCommandOption::new(CommandOptionType::Attachment, "file", "ASS file whose styles replace the merged script's")
                                .required(false)
                        )
                        .add_sub_option(
                            CreateCommandOption::new(CommandOptionType::String, "dialogue", "ASS Dialogue line to inject; %tl% %ts% %enc% and friends are substituted")
                                .required(false)
                                .set_autocomplete(true)
                        )
                )
                .add_option(
                    CreateCommandOption::new(CommandOptionType::SubCommand, "list", "Show this channel's styles file and credit dialogues")
                )
                .add_option(
                    CreateCommandOption::new(CommandOptionType::SubCommand, "remove", "Remove one credit dialogue from this channel")
                        .add_sub_option(
                            CreateCommandOption::new(CommandOptionType::String, "dialogue", "The dialogue to remove")
                                .required(true)
                                .set_autocomplete(true)
                        )
                )
                .add_option(
                    CreateCommandOption::new(CommandOptionType::SubCommand, "clear", "Remove this channel's attributes")
                        .add_sub_option(
                            CreateCommandOption::new(CommandOptionType::String, "what", "What to clear, default all")
                                .required(false)
                                .add_string_choice("Everything", "all")
                                .add_string_choice("Dialogues", "dialogues")
                                .add_string_choice("Styles file", "styles")
                        )
                ),
            CreateCommand::new("link")
                .description("Send part of this channel's output to another channel")
                .add_option(
                    CreateCommandOption::new(CommandOptionType::SubCommand, "set", "Link a channel to this one")
                        .add_sub_option(
                            CreateCommandOption::new(CommandOptionType::Channel, "channel", "The channel that takes the output")
                                .required(true)
                                .channel_types(LINKABLE_CHANNEL_TYPES.to_vec())
                        )
                        .add_sub_option(link_use_option())
                )
                .add_option(
                    CreateCommandOption::new(CommandOptionType::SubCommand, "list", "Show what this channel is linked to")
                )
                .add_option(
                    CreateCommandOption::new(CommandOptionType::SubCommand, "clear", "Stop redirecting one kind of output")
                        .add_sub_option(link_use_option())
                ),
            CreateCommand::new("alias")
                .description("The name you are credited under in releases")
                .add_option(
                    CreateCommandOption::new(CommandOptionType::SubCommand, "choose", "Set your own credited name")
                        .add_sub_option(
                            CreateCommandOption::new(CommandOptionType::String, "name", "The name to credit you as, or - to use your Discord name")
                                .required(true)
                        )
                )
                .add_option(
                    CreateCommandOption::new(CommandOptionType::SubCommand, "force", "Set somebody else's credited name (admin)")
                        .add_sub_option(
                            CreateCommandOption::new(CommandOptionType::User, "user", "Whose name to set")
                                .required(true)
                        )
                        .add_sub_option(
                            CreateCommandOption::new(CommandOptionType::String, "name", "The name to credit them as, or - to use their Discord name")
                                .required(true)
                        )
                ),
            CreateCommand::new("tutorial")
                .description("Step-by-step guides for getting started")
                .description_localized("tr", "Başlamak için adım adım rehberler")
                .description_localized("ja", "初めての方向けのステップガイド")
                .add_option(
                    CreateCommandOption::new(CommandOptionType::SubCommand, "1", "Your first video: encode, probe, and team workflows")
                        .description_localized("tr", "İlk videonuz: encode, probe ve ekip iş akışları")
                        .description_localized("ja", "初めての動画：encode・probe・チーム作業")
                )
                .add_option(
                    CreateCommandOption::new(CommandOptionType::SubCommand, "admin", "Server setup, access, and branding explained step by step")
                        .description_localized("tr", "Sunucu kurulumu, yetkiler ve görsel ayarlar adım adım")
                        .description_localized("ja", "サーバー設定・権限・装飾を順番に説明")
                ),
            CreateCommand::new("smartlist")
                .description("List every uploaded episode of this channel's anime with its links"),
            CreateCommand::new("get")
                .description("Get the download link for an episode's translation or typeset file")
                .add_option(
                    CreateCommandOption::new(CommandOptionType::String, "type", "File type")
                        .required(true)
                        .add_string_choice("Translation", "Translation")
                        .add_string_choice("Typeset", "Typeset")
                )
                .add_option(
                    CreateCommandOption::new(CommandOptionType::Integer, "episode", "Episode number (1-based)")
                        .required(true)
                        .min_int_value(1)
                ),
            CreateCommand::new("configure")
                .description("Set up this server step by step; skip anything you do not need")
                .description_localized("tr", "Sunucuyu adım adım kurun; gerek duymadığınız adımları atlayın")
                .description_localized("ja", "サーバーを順番に設定。不要な項目はスキップできます"),
            CreateCommand::new("edit")
                .description("Edit individual server metadata fields, leaving the rest untouched")
                .add_option(
                    CreateCommandOption::new(CommandOptionType::String, "language", "Bot language. Omit to keep the existing one.")
                        .required(false)
                        .add_string_choice("English", "EN")
                        .add_string_choice("Türkçe", "TR")
                        .add_string_choice("日本語", "JP")
                )
                .add_option(
                    CreateCommandOption::new(CommandOptionType::String, "github", "GitHub organization URL. Omit to keep, `-` to unset.")
                        .required(false)
                )
                .add_option(
                    CreateCommandOption::new(CommandOptionType::String, "api_key", "GitHub personal access token. Omit to keep, `-` to unset.")
                        .required(false)
                )
                .add_option(
                    CreateCommandOption::new(CommandOptionType::Boolean, "local_gdrive", "Prefer this server's Lumiere Drive profile when configured.")
                        .required(false)
                )
                .add_option(
                    CreateCommandOption::new(CommandOptionType::Boolean, "drive_only", "Upload releases only to Google Drive; disable streaming hosts.")
                        .required(false)
                )
                .add_option(
                    CreateCommandOption::new(CommandOptionType::Boolean, "hls", "Use only Lumiere HLS output for releases; retain it for 12 hours.")
                        .required(false)
                )
                .add_option(
                    CreateCommandOption::new(CommandOptionType::Boolean, "merge_release_only", "/merge answers with the release file itself instead of an embed.")
                        .required(false)
                )
                .add_option(
                    CreateCommandOption::new(CommandOptionType::String, "hls_name", "HLS file name template: %uuid%, %random%, %res%. `-` restores the default.")
                        .required(false)
                )
                .add_option(
                    CreateCommandOption::new(CommandOptionType::Boolean, "channel_rename", "Let /init and /attach rename the channel to the anime. Default on.")
                        .required(false)
                )
                .add_option(
                    CreateCommandOption::new(CommandOptionType::String, "wrapstyle", "ASS WrapStyle normalization. Use dont_touch to clear.")
                        .required(false)
                        .add_string_choice("dont_touch", "dont_touch")
                        .add_string_choice("0", "0")
                        .add_string_choice("1", "1")
                        .add_string_choice("2", "2")
                        .add_string_choice("3", "3")
                )
                .add_option(
                    // Autocompleted rather than a fixed choice list, for the same reason `concat`
                    // is: the set is not known when the command is registered. A preset file in
                    // `DB/config/global/presets/` may carry a name this binary has no table for,
                    // and a static list could only ever offer the compiled-in ones.
                    CreateCommandOption::new(CommandOptionType::String, "preset", "Default encoding preset for this server; type to search.")
                        .required(false)
                        .set_autocomplete(true)
                )
                .add_option(
                    CreateCommandOption::new(CommandOptionType::String, "concat", "Type/search and select an intro group; choose Disable concat to clear.")
                        .required(false)
                        .set_autocomplete(true)
                )
                .add_option(
                    CreateCommandOption::new(CommandOptionType::String, "outro", "Type/search and select an outro group; choose Disable concat to clear.")
                        .required(false)
                        .set_autocomplete(true)
                )
                .add_option(
                    CreateCommandOption::new(CommandOptionType::String, "animecix_fansub", "Type to search AnimeciX fansubs; `-` to unset.")
                        .required(false)
                        .set_autocomplete(true)
                )
                .add_option(
                    CreateCommandOption::new(CommandOptionType::String, "openanime_fansub", "Type to search OpenAnime fansubs; `-` to unset.")
                        .required(false)
                        .set_autocomplete(true)
                )
                .add_option(
                    CreateCommandOption::new(CommandOptionType::String, "anizm_fansub", "Type to search Anizm fansubs; `-` to unset.")
                        .required(false)
                        .set_autocomplete(true)
                )
                .add_option(
                    CreateCommandOption::new(CommandOptionType::Boolean, "announcement_channel", "Set the announcement channel to this channel.")
                        .required(false)
                ),
            CreateCommand::new("touchwatermark")
                .description("Replace the server-scoped subtitle watermark")
                .add_option(
                    CreateCommandOption::new(CommandOptionType::Attachment, "watermark", "ASS watermark subtitle")
                        .required(true)
                ),
            {
                // Every option is optional: with a logo already stored the placement ones work on
                // their own, so moving it to the other corner needs no re-upload.
                let mut position = CreateCommandOption::new(
                    CommandOptionType::String,
                    "position",
                    "Where the logo sits. Defaults to top-right.",
                )
                .required(false);
                for anchor in pandora_toolchain::lib::mpeg::logo::LOGO_POSITIONS {
                    position = position.add_string_choice(anchor.name(), anchor.name());
                }
                CreateCommand::new("touchlogo")
                    .description("Replace the server-scoped image watermark")
                    .add_option(
                        CreateCommandOption::new(CommandOptionType::Attachment, "image", "PNG, JPEG, or WebP logo. PNG is the one that carries transparency.")
                            .required(false)
                    )
                    .add_option(position)
                    .add_option(
                        CreateCommandOption::new(CommandOptionType::Integer, "margin", "Pixels from the edges the logo is anchored to. Defaults to 24.")
                            .required(false)
                            .min_int_value(0)
                            .max_int_value(pandora_toolchain::lib::mpeg::logo::MAX_LOGO_MARGIN as u64)
                    )
                    .add_option(
                        CreateCommandOption::new(CommandOptionType::Integer, "opacity", "Logo alpha, 1-100. Defaults to 100.")
                            .required(false)
                            .min_int_value(1)
                            .max_int_value(100)
                    )
                    .add_option(
                        CreateCommandOption::new(CommandOptionType::Integer, "width", "Logo width as a percentage of the frame; 0 uses the image's own size.")
                            .required(false)
                            .min_int_value(0)
                            .max_int_value(pandora_toolchain::lib::mpeg::logo::MAX_LOGO_WIDTH_PERCENT as u64)
                    )
                    .add_option(
                        CreateCommandOption::new(CommandOptionType::String, "period", "How often the logo shows and for how long, e.g. `5m:20s`. `off` draws it on every frame.")
                            .required(false)
                    )
                    .add_option(
                        CreateCommandOption::new(CommandOptionType::Boolean, "clear", "Remove this server's image watermark.")
                            .required(false)
                    )
            },
            CreateCommand::new("touchapi")
                .description("Write or update an API token in the Pandora 4 Chiri env file")
                .add_option(
                    CreateCommandOption::new(CommandOptionType::String, "key_name", "Env key name (for example `forgejo_api_key`)")
                        .required(true)
                )
                .add_option(
                    CreateCommandOption::new(CommandOptionType::String, "token", "Token value to write")
                        .required(true)
                ),
            CreateCommand::new("gettranslation")
                .description("Read a translation")
                .add_option(
                    CreateCommandOption::new(CommandOptionType::String, "language", "Language")
                        .required(true)
                        .add_string_choice("English", "en")
                        .add_string_choice("Türkçe", "tr")
                        .add_string_choice("日本語", "jp")
                )
                .add_option(
                    CreateCommandOption::new(CommandOptionType::String, "key", "Message key")
                        .required(true)
                ),
            CreateCommand::new("touchtranslation")
                .description("Edit a translation")
                .add_option(
                    CreateCommandOption::new(CommandOptionType::String, "language", "Language")
                        .required(true)
                        .add_string_choice("English", "en")
                        .add_string_choice("Türkçe", "tr")
                        .add_string_choice("日本語", "jp")
                )
                .add_option(
                    CreateCommandOption::new(CommandOptionType::String, "key", "Message key")
                        .required(true)
                )
                .add_option(
                    CreateCommandOption::new(CommandOptionType::String, "text", "Text")
                        .required(true)
                )
                .add_option(
                    CreateCommandOption::new(CommandOptionType::Integer, "args", "Placeholder count")
                        .required(false)
                        .min_int_value(0)
                ),
            CreateCommand::new("gettranslationall")
                .description("Download translations")
                .add_option(
                    CreateCommandOption::new(CommandOptionType::String, "language", "Language")
                        .required(true)
                        .add_string_choice("English", "en")
                        .add_string_choice("Türkçe", "tr")
                        .add_string_choice("日本語", "jp")
                ),
            CreateCommand::new("touchtranslationall")
                .description("Upload translations")
                .add_option(
                    CreateCommandOption::new(CommandOptionType::String, "language", "Language")
                        .required(true)
                        .add_string_choice("English", "en")
                        .add_string_choice("Türkçe", "tr")
                        .add_string_choice("日本語", "jp")
                )
                .add_option(
                    CreateCommandOption::new(CommandOptionType::Attachment, "file", "TOML file")
                        .required(true)
                ),
            CreateCommand::new("signature")
                .description("Set or show the main node's video signature (Witch only)")
                .add_option(
                    CreateCommandOption::new(CommandOptionType::String, "text", "Label after SubstitutePandoraIdentifier -; omit to show")
                        .min_length(1)
                        .max_length(128)
                        .required(false)
                ),
            CreateCommand::new("genwitchtoken")
                .description("Generate a privileged API bearer token (witch only)")
                .add_option(
                    CreateCommandOption::new(CommandOptionType::String, "label", "Optional note stored beside the token")
                        .required(false)
                )
                .add_option(
                    CreateCommandOption::new(CommandOptionType::Boolean, "local", "Also bind the token to this server for git and Studio")
                        .required(false)
                ),
            CreateCommand::new("gentoken")
                .description("Generate a new API bearer token (upper only)")
                .add_option(
                    CreateCommandOption::new(CommandOptionType::String, "label", "Optional note stored beside the token")
                        .required(false)
                )
                .add_option(
                    CreateCommandOption::new(CommandOptionType::Boolean, "local", "Bind token to this server for Drive creds and git console access")
                        .required(false)
                )
                .add_option(
                    CreateCommandOption::new(CommandOptionType::String, "link", "Mint a Pandora Mini node token under this node name")
                        .required(false)
                )
                .add_option(
                    CreateCommandOption::new(CommandOptionType::String, "purpose", "What the node is for; decides which presets reach it")
                        .add_string_choice("CPU", "cpu")
                        .add_string_choice("GPU", "gpu")
                        .add_string_choice("Both", "both")
                        .required(false)
                )
                .add_option(
                    CreateCommandOption::new(CommandOptionType::String, "boot", "Boot profile that starts this node when work is waiting for it")
                        .set_autocomplete(true)
                        .required(false)
                ),
            CreateCommand::new("exportdrive")
                .description("Export Drive profiles encrypted to an age recipient (Witch only)")
                .add_option(
                    CreateCommandOption::new(CommandOptionType::String, "recipient", "age X25519 recipient beginning with age1")
                        .required(true)
                ),
            CreateCommand::new("keyvault")
                .description("Encrypt a credential backup, then purge only legacy upload secrets")
                .add_option(
                    CreateCommandOption::new(CommandOptionType::SubCommand, "prepare", "Create an encrypted backup; purge nothing")
                        .add_sub_option(
                            CreateCommandOption::new(CommandOptionType::String, "recipient", "age X25519 recipient beginning with age1")
                                .required(true)
                        )
                )
                .add_option(
                    CreateCommandOption::new(CommandOptionType::SubCommand, "confirm", "Purge after decrypting and verifying the backup")
                        .add_sub_option(
                            CreateCommandOption::new(CommandOptionType::String, "backup_id", "Backup id from decrypted manifest.json")
                                .required(true)
                        )
                        .add_sub_option(
                            CreateCommandOption::new(CommandOptionType::String, "proof", "One-time proof from decrypted manifest.json")
                                .required(true)
                        )
                ),
            CreateCommand::new("lstoken")
                .description("List API bearer tokens")
                .add_option(
                    CreateCommandOption::new(CommandOptionType::Integer, "page", "Page number")
                        .required(false)
                        .min_int_value(1)
                ),
            CreateCommand::new("rmtoken")
                .description("Remove API tokens by exact label or displayed mask")
                .add_option(
                    CreateCommandOption::new(CommandOptionType::String, "label", "Exact token label to remove")
                        .required(false)
                )
                .add_option(
                    CreateCommandOption::new(CommandOptionType::String, "token", "Displayed token mask, for example c79...d03")
                        .required(false)
                ),
            CreateCommand::new("touchflavor")
                .description("Add an idle presence text")
                .add_option(
                    CreateCommandOption::new(CommandOptionType::String, "text", "Text to show while no jobs are queued")
                        .required(true)
                ),
            CreateCommand::new("lsflavor")
                .description("List idle presence texts")
                .add_option(
                    CreateCommandOption::new(CommandOptionType::Integer, "page", "Page number")
                        .required(false)
                        .min_int_value(1)
                ),
            CreateCommand::new("rmflavor")
                .description("Remove an idle presence text by index")
                .add_option(
                    CreateCommandOption::new(CommandOptionType::Integer, "index", "Index from /lsflavor")
                        .required(true)
                        .min_int_value(1)
                ),
            CreateCommand::new("lspool")
                .description("List keep keyword pool entries")
                .add_option(
                    CreateCommandOption::new(CommandOptionType::Integer, "page", "Page number")
                        .required(false)
                        .min_int_value(1)
                ),
            CreateCommand::new("touchpool")
                .description("Add a keep keyword pool entry")
                .add_option(
                    CreateCommandOption::new(CommandOptionType::String, "keyword", "Keyword to add")
                        .required(true)
                ),
            CreateCommand::new("rmpool")
                .description("Remove a keep keyword pool entry")
                .add_option(
                    CreateCommandOption::new(CommandOptionType::String, "keyword", "Keyword to remove")
                        .required(true)
                ),
            CreateCommand::new("lsnode")
                .description("List registered Pandora Mini nodes"),
            CreateCommand::new("drainnode")
                .description("Stop offering work to a Pandora Mini node, or resume it")
                .add_option(
                    CreateCommandOption::new(CommandOptionType::String, "name", "Node name")
                        .required(true)
                )
                .add_option(
                    CreateCommandOption::new(CommandOptionType::Boolean, "drain", "True to drain (default), false to resume")
                        .required(false)
                ),
            CreateCommand::new("rmnode")
                .description("Remove a Pandora Mini node from the roster")
                .add_option(
                    CreateCommandOption::new(CommandOptionType::String, "name", "Node name")
                        .required(true)
                ),
            CreateCommand::new("teenode")
                .description("Show several Pandora Mini nodes under one worker name")
                .add_option(
                    CreateCommandOption::new(CommandOptionType::String, "name", "Node name")
                        .required(true)
                )
                .add_option(
                    CreateCommandOption::new(CommandOptionType::String, "group", "Shared worker name; omit or pass - to ungroup")
                        .required(false)
                ),
            CreateCommand::new("limit")
                .description("Reserve a Pandora Mini node for this server only")
                .add_option(
                    CreateCommandOption::new(CommandOptionType::String, "name", "Node name")
                        .required(true)
                )
                .add_option(
                    CreateCommandOption::new(CommandOptionType::Boolean, "clear", "Release the reservation instead")
                        .required(false)
                ),
            CreateCommand::new("lsworker")
                .description("List configured download/preview/upload worker slots"),
            CreateCommand::new("touchworker")
                .description("Add a download, preview, or upload worker slot")
                .add_option(
                    CreateCommandOption::new(CommandOptionType::String, "type", "Worker type")
                        .required(true)
                        .add_string_choice("Download", "download")
                        .add_string_choice("Preview", "preview")
                        .add_string_choice("Upload", "upload")
                )
                .add_option(
                    CreateCommandOption::new(CommandOptionType::String, "name", "Worker slot name")
                        .required(true)
                ),
            CreateCommand::new("rmworker")
                .description("Remove a download, preview, or upload worker slot")
                .add_option(
                    CreateCommandOption::new(CommandOptionType::String, "type", "Worker type")
                        .required(true)
                        .add_string_choice("Download", "download")
                        .add_string_choice("Preview", "preview")
                        .add_string_choice("Upload", "upload")
                )
                .add_option(
                    CreateCommandOption::new(CommandOptionType::String, "name", "Worker slot name or /lsworker index")
                        .required(true)
                ),
            CreateCommand::new("refreshcache")
                .description("Refresh the cached AnimeciX/OpenAnime/Anizm fansub directories now"),
            CreateCommand::new("catlogs")
                .description("Download a job's logs as a ZIP (Witch only)")
                .add_option(
                    CreateCommandOption::new(CommandOptionType::String, "job", "Job to get the logs of; pick from the list. Defaults to the newest in this channel")
                        .required(false)
                        .set_autocomplete(true)
                ),
            CreateCommand::new("lsauth")
                .description("List authorized users in one rank level")
                .add_option(
                    CreateCommandOption::new(CommandOptionType::String, "level", "Auth level file")
                        .required(true)
                        .add_string_choice("Authorize", "authorize.pandora")
                        .add_string_choice("Fansubber", "fansubber.pandora")
                        .add_string_choice("Admin", "admin.pandora")
                        .add_string_choice("Upper", "upper.pandora")
                        .add_string_choice("Witch", "witch.pandora")
                ),
            CreateCommand::new("changerank")
                .description("Edit a command's required rank")
                .add_option(
                    CreateCommandOption::new(CommandOptionType::String, "command", "Command name without slash")
                        .required(true)
                )
                .add_option(
                    CreateCommandOption::new(CommandOptionType::Integer, "rank", "Required rank, 0 through 4")
                        .required(true)
                        .min_int_value(0)
                        .max_int_value(4)
                ),
            CreateCommand::new("acixconfirm")
                .description("Confirm and publish an encode to AnimeciX")
                .add_option(
                    CreateCommandOption::new(CommandOptionType::String, "job", "Finished job to use; pick from the list. Defaults to the newest in this channel")
                        .required(false)
                        .set_autocomplete(true)
                )
                .add_option(
                    CreateCommandOption::new(CommandOptionType::String, "extra", "Replace the full Extra field; `-` clears it. Cannot combine with role overrides.")
                )
                .add_option(
                    CreateCommandOption::new(CommandOptionType::String, "tl", "Translator override; omit to keep, `-` to clear")
                )
                .add_option(
                    CreateCommandOption::new(CommandOptionType::String, "tlc", "Translation checker override; omit to keep, `-` to clear")
                )
                .add_option(
                    CreateCommandOption::new(CommandOptionType::String, "ts", "Typesetter override; omit to keep, `-` to clear")
                )
                .add_option(
                    CreateCommandOption::new(CommandOptionType::String, "qc", "Quality checker override; omit to keep, `-` to clear")
                ),
            CreateCommand::new("acixunpublish")
                .description("Reset local AnimeciX publish state; does not delete remote videos")
                .add_option(
                    CreateCommandOption::new(CommandOptionType::String, "job", "Finished job whose local publish state should be reset; pick from the list")
                        .required(true)
                        .set_autocomplete(true)
                )
                .add_option(
                    CreateCommandOption::new(CommandOptionType::String, "scope", "Which local AnimeciX publish state to reset")
                        .required(true)
                        .add_string_choice("Multiple", "multiple")
                        .add_string_choice("Multishare", "multishare")
                        .add_string_choice("Both", "both")
                ),
            CreateCommand::new("akiraconfirm")
                .description("[BETA-TESTING] Create/update an Akira episode from uploaded job links")
                .add_option(
                    CreateCommandOption::new(CommandOptionType::Integer, "episode", "Akira episode number")
                        .required(true)
                        .min_int_value(0)
                )
                .add_option(
                    CreateCommandOption::new(CommandOptionType::String, "name", "Episode title / index file name")
                        .required(true)
                )
                .add_option(
                    CreateCommandOption::new(CommandOptionType::String, "job", "Finished job to use; pick from the list. Defaults to the newest in this channel")
                        .required(false)
                        .set_autocomplete(true)
                )
                .add_option(
                    CreateCommandOption::new(CommandOptionType::String, "slug", "Akira anime slug; verified against the channel MAL id when present")
                )
                .add_option(
                    CreateCommandOption::new(CommandOptionType::String, "folder", "Akira index folder; defaults to slug")
                ),
            CreateCommand::new("openanimeconfirm")
                .description("[BETA-TESTING] Publish uploaded job links as OpenAnime episode sources")
                .add_option(
                    CreateCommandOption::new(CommandOptionType::Integer, "episode", "OpenAnime episode number")
                        .required(true)
                        .min_int_value(1)
                )
                .add_option(
                    CreateCommandOption::new(CommandOptionType::String, "job", "Finished job to use; pick from the list. Defaults to the newest in this channel")
                        .required(false)
                        .set_autocomplete(true)
                )
                .add_option(
                    CreateCommandOption::new(CommandOptionType::Integer, "season", "OpenAnime season number; defaults to the attached channel season")
                        .min_int_value(1)
                )
                .add_option(
                    CreateCommandOption::new(CommandOptionType::String, "slug", "OpenAnime slug; still verified against this channel's MAL id")
                )
                .add_option(
                    CreateCommandOption::new(CommandOptionType::String, "resolutions", "Resolution flags sent with the Google Drive player")
                        .add_string_choice("1080p", "1080p")
                        .add_string_choice("1080p + 720p", "1080p+720p")
                        .add_string_choice("1080p + 720p + 360p", "1080p+720p+360p")
                        .add_string_choice("720p", "720p")
                        .add_string_choice("360p", "360p")
                )
                .add_option(
                    CreateCommandOption::new(CommandOptionType::String, "contributors", "Contributor credits; defaults to the channel's TL/TLC/TS/QC credits")
                ),
            CreateCommand::new("anizmconfirm")
                .description("[BETA-TESTING] Publish uploaded job links as Anizm episode players")
                .add_option(
                    CreateCommandOption::new(CommandOptionType::Number, "episode", "Anizm episode number")
                        .required(true)
                        .min_number_value(0.001)
                )
                .add_option(
                    CreateCommandOption::new(CommandOptionType::String, "anime", "Type to search the Anizm staff panel anime list")
                        .required(true)
                        .set_autocomplete(true)
                )
                .add_option(
                    CreateCommandOption::new(CommandOptionType::String, "job", "Finished job to use; pick from the list. Defaults to the newest in this channel")
                        .required(false)
                        .set_autocomplete(true)
                )
                .add_option(
                    CreateCommandOption::new(CommandOptionType::String, "embed", "Publish this player URL/iframe instead of the job's streaming links")
                )
                .add_option(
                    CreateCommandOption::new(CommandOptionType::String, "translator", "Translator credit; defaults to the channel TL credit")
                )
                .add_option(
                    CreateCommandOption::new(CommandOptionType::String, "encoder", "Encoder credit; defaults to the selected fansub name")
                )
                .add_option(
                    CreateCommandOption::new(CommandOptionType::String, "type", "Episode type used when creating the episode")
                        .add_string_choice("Normal", "Normal")
                        .add_string_choice("Special", "Special")
                        .add_string_choice("OVA", "OVA")
                        .add_string_choice("Movie", "Movie")
                        .add_string_choice("Fragman", "Fragman")
                )
                .add_option(
                    CreateCommandOption::new(CommandOptionType::Boolean, "bluray", "Mark the fansub relation as a BluRay release")
                )
                .add_option(
                    CreateCommandOption::new(CommandOptionType::Boolean, "create_episode", "Create the episode on Anizm when the number is not listed")
                ),
            CreateCommand::new("publish")
                .description("[BETA-TESTING] Publish a finished encode to AnimeciX, OpenAnime and Anizm")
                .add_option(
                    CreateCommandOption::new(CommandOptionType::String, "job", "Finished job to use; pick from the list. Defaults to the newest in this channel")
                        .required(false)
                        .set_autocomplete(true)
                )
                .add_option(
                    CreateCommandOption::new(CommandOptionType::String, "anime", "Type to search OpenAnime; only needed when the job did not record one")
                        .set_autocomplete(true)
                )
                .add_option(
                    CreateCommandOption::new(CommandOptionType::Integer, "season", "Season number; defaults to the job's or the attached channel's")
                        .min_int_value(1)
                )
                .add_option(
                    CreateCommandOption::new(CommandOptionType::Integer, "episode", "Episode number; smartcode jobs already recorded one")
                        .min_int_value(1)
                )
                .add_option(
                    CreateCommandOption::new(CommandOptionType::String, "extra", "Replace the credit line on all three sites; `-` clears it")
                )
                .add_option(
                    CreateCommandOption::new(CommandOptionType::String, "animecix_fansub", "Publish AnimeciX under this fansub; naming any site skips the sites left unnamed")
                        .set_autocomplete(true)
                )
                .add_option(
                    CreateCommandOption::new(CommandOptionType::String, "openanime_fansub", "Publish OpenAnime under this fansub; naming any site skips the sites left unnamed")
                        .set_autocomplete(true)
                )
                .add_option(
                    CreateCommandOption::new(CommandOptionType::String, "anizm_fansub", "Publish Anizm under this fansub; naming any site skips the sites left unnamed")
                        .set_autocomplete(true)
                ),
            CreateCommand::new("font")
                .description("Download a font zip and install it for this server")
                .add_option(
                    CreateCommandOption::new(CommandOptionType::Attachment, "file", "A .zip archive of fonts")
                        .required(false)
                )
                .add_option(
                    CreateCommandOption::new(CommandOptionType::String, "link", "HTTP(S) link to a .zip archive of fonts")
                        .required(false)
                ),
            CreateCommand::new("cfont")
                .description("Set or show the smartcode preview watermark font")
                .add_option(
                    CreateCommandOption::new(CommandOptionType::String, "font", "Font family for the watermark (type to search)")
                        .required(false)
                        .set_autocomplete(true)
                ),
            CreateCommand::new("fontcheck")
                .description("Count usable unique fonts in the DB fontconfig directories"),
            CreateCommand::new("readmebase")
                .description("Set the base.md for this server (used as the README template when bootstrapping repos)")
                .add_option(
                    CreateCommandOption::new(CommandOptionType::Attachment, "file", "The base.md file")
                        .required(true)
                ),
            CreateCommand::new("touchintro")
                .description("Encode and register an intro group")
                .add_option(
                    CreateCommandOption::new(CommandOptionType::String, "name", "Intro group name")
                        .required(true)
                )
                .add_option(
                    CreateCommandOption::new(CommandOptionType::Attachment, "video", "Intro source video")
                        .required(true)
                ),
            CreateCommand::new("touchoutro")
                .description("Encode and register an outro group")
                .add_option(
                    CreateCommandOption::new(CommandOptionType::String, "name", "Outro group name")
                        .required(true)
                )
                .add_option(
                    CreateCommandOption::new(CommandOptionType::Attachment, "video", "Outro source video")
                        .required(true)
                ),
            CreateCommand::new("auth")
                .description("Append a user id to an auth level file")
                .add_option(
                    CreateCommandOption::new(CommandOptionType::String, "user_id", "The Discord user id to authorize")
                        .required(true)
                )
                .add_option(
                    CreateCommandOption::new(CommandOptionType::String, "level", "The auth level file. Defaults to `authorize.pandora`.")
                        .required(false)
                        .add_string_choice("Authorize", "authorize.pandora")
                        .add_string_choice("Fansubber", "fansubber.pandora")
                        .add_string_choice("Admin", "admin.pandora")
                        .add_string_choice("Upper", "upper.pandora")
                        .add_string_choice("Witch", "witch.pandora")
                ),
            CreateCommand::new("rm")
                .description("Remove a user id from an auth level file")
                .add_option(
                    CreateCommandOption::new(CommandOptionType::String, "user_id", "The Discord user id to deauthorize")
                        .required(true)
                )
                .add_option(
                    CreateCommandOption::new(CommandOptionType::String, "level", "The auth level file")
                        .required(true)
                        .add_string_choice("Authorize", "authorize.pandora")
                        .add_string_choice("Fansubber", "fansubber.pandora")
                        .add_string_choice("Admin", "admin.pandora")
                        .add_string_choice("Upper", "upper.pandora")
                        .add_string_choice("Witch", "witch.pandora")
                ),
            CreateCommand::new("job")
                .description("Submit a single-episode job against the channel's attached anime")
                .add_option(
                    CreateCommandOption::new(CommandOptionType::String, "type", "Job type")
                        .required(true)
                        .add_string_choice("Translation", "TL")
                        .add_string_choice("Translation Check", "TLC")
                        .add_string_choice("Typeset", "TS")
                )
                .add_option(
                    CreateCommandOption::new(CommandOptionType::Integer, "episode", "Episode number (1-based)")
                        .required(true)
                        .min_int_value(1)
                )
                .add_option(
                    CreateCommandOption::new(CommandOptionType::Attachment, "subtitle", "Subtitle file or .zip (.ass, .srt, .vtt, ...; converted to ASS)")
                        .required(true)
                )
                .add_option(
                    CreateCommandOption::new(CommandOptionType::String, "commit", "Custom commit message (optional; will be prefixed with [TL]/[TLC]/[TS])")
                        .required(false)
                ),
        ];

        let timestamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_secs())
            .unwrap_or(0);
        let mut registration_log = format!(
            "\n[{}] Discord command registration started: guilds={}, requested_commands={}, studio_requested=true\n",
            timestamp,
            ready.guilds.len(),
            commands.len(),
        );
        if ready.guilds.is_empty() {
            registration_log.push_str("WARN no guilds were present in the Ready payload; no guild commands were submitted\n");
        }
        for guild in &ready.guilds {
            match guild.id.set_commands(&ctx.http, commands.clone()).await {
                Ok(registered) => {
                    let studio_registered = registered.iter().any(|command| command.name == "studio");
                    let line = format!(
                        "OK guild={} registered_commands={} studio_registered={}\n",
                        guild.id,
                        registered.len(),
                        studio_registered,
                    );
                    print!("{}", line);
                    registration_log.push_str(&line);
                }
                Err(why) => {
                    let line = format!("ERROR guild={} {}\n", guild.id, why);
                    eprint!("{}", line);
                    registration_log.push_str(&line);
                }
            }
        }
        registration_log.push_str("Discord command registration finished\n");
        write_command_registration_log(&registration_log).await;
        println!("Slash command registration attempt finished; details: {}", COMMAND_REGISTRATION_LOG);
    }

    async fn reaction_add(&self, ctx: Context, reaction: serenity::all::Reaction) {
        if let Some(user_id) = reaction.user_id {
            if user_id == ctx.cache.current_user().id { return; }
            if user_blocked_from_bot(user_id.get(), reaction.guild_id) { return; }
            if let serenity::all::ReactionType::Unicode(ref emoji) = reaction.emoji {
                if emoji == "❌" {
                    self.tx.send(JobClass::HalfJob(HalfJob::new_cancel(
                        user_id.get(),
                        reaction.channel_id.get(),
                        reaction.message_id.get()
                    ))).await.ok();
                }
                // A completed encode's author may retract its Google Drive copy; a Witch may do
                // the same for any encode. The worker verifies the message id, channel, job type,
                // ownership, completed stage, and retained per-file deletion capability before it
                // asks Lumiere to remove anything. Reacting before upload completion is a no-op.
                if emoji == "💔" {
                    let is_witch = has_level_at_least(user_id.get(), level_rank("witch.pandora"));
                    self.tx.send(JobClass::DriveDelete(DriveDeleteRequest::new(
                        user_id.get(),
                        reaction.channel_id.get(),
                        reaction.message_id.get(),
                        is_witch,
                    ))).await.ok();
                }
                // A Witch retracting one of the bot's own messages: the message goes, and so does
                // the job that was still writing to it — deleting it alone would leave an encoder
                // working on an announcement nobody can read any more. The cancel goes first
                // because the queue is keyed by that message id, and it no-ops for a message that
                // was never a job or whose job has already finished.
                if emoji == "🔪" && has_level_at_least(user_id.get(), level_rank("witch.pandora")) {
                    self.tx.send(JobClass::HalfJob(HalfJob::new_cancel_any(
                        user_id.get(),
                        reaction.channel_id.get(),
                        reaction.message_id.get()
                    ))).await.ok();
                    let message_id = reaction.message_id.get();
                    match reaction.message(&ctx.http).await {
                        // Only the bot's own messages: a knife on somebody else's post is not a
                        // moderation tool, and Pandora has no business deleting it.
                        Ok(message) if message.author.id == ctx.cache.current_user().id => {
                            if let Err(e) = message.delete(&ctx.http).await {
                                eprintln!("[Pandora] knife could not delete message {}: {}", message_id, e);
                            }
                        }
                        Ok(_) => {}
                        Err(e) => eprintln!("[Pandora] knife could not read message {}: {}", message_id, e),
                    }
                }
            }
        }
    }
}

// Handed to the link client so a node can install fonts it has just synced. libass resolves
// through system fontconfig, so a font sitting in `DB/fontconfig` is not a font it can find until
// this has copied it into the OS font path and refreshed the cache. It lives here because
// `src/helpers` is compiled into this binary and not into the library the client is part of.
fn refresh_pandora_fonts() -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> {
    Box::pin(async {
        match install_persisted_pandora_fonts().await {
            Ok(Some(installed)) => println!(
                "[link] installed {} synced font file(s) (font cache {})",
                installed.count,
                if installed.cache_refreshed { "refreshed" } else { "not refreshed" }
            ),
            Ok(None) => {}
            Err(e) => eprintln!("[link] synced font install failed: {e}"),
        }
        warm_font_name_cache();
    })
}

#[tokio::main]
async fn main() {
    if pandora_toolchain::pnworker::link::binaries::print_binary_info_if_requested() {
        return;
    }
    // `pndc --build-ffmpeg [--clean]`: compile ffmpeg for this CPU into DB/bin and exit. Handled
    // before configuration is even read, so a fresh box can build its ffmpeg before it has a
    // Discord token — and so a build never has to wait behind a bot that is otherwise starting.
    if std::env::args().any(|arg| arg == "--build-ffmpeg") {
        let clean = std::env::args().any(|arg| arg == "--clean");
        if pandora_toolchain::lib::bin::native_build_blocker().is_some() {
            eprintln!("[Pandora] this container has no compiler: build the image with FFMPEG_NATIVE=1 to ship a native ffmpeg, or with FFMPEG_TOOLCHAIN=1 to be able to build one in here");
            std::process::exit(1);
        }
        match pandora_toolchain::lib::bin::build_native_ffmpeg(clean, None).await {
            Ok(build) => {
                println!(
                    "[Pandora] native ffmpeg installed in DB/bin after {}m: {}",
                    build.elapsed.as_secs() / 60,
                    build.version
                );
                std::process::exit(0);
            }
            Err(error) => {
                eprintln!("[Pandora] native ffmpeg build failed: {}", error);
                std::process::exit(1);
            }
        }
    }
    pandora_toolchain::lib::pnwatcher::mark_started();
    migrate_pandora_files().await;
    // Before anything reads configuration, and before the role is cached anywhere: a first run has
    // none, and every step below assumes some. Exits with EX_CONFIG rather than starting into a
    // failure nobody can read.
    if let pandora_toolchain::lib::setup::Outcome::Stop =
        pandora_toolchain::lib::setup::ensure_configured().await
    {
        std::process::exit(78);
    }
    // After setup, which reads a terminal and must see one; before everything else, so the console
    // file holds the whole of a run. See `lib::console`.
    if pandora_toolchain::lib::console::capture() {
        println!("[Pandora] console captured to {}", pandora_toolchain::lib::console::console_path().display());
    }
    ensure_command_ranks_file();
    pandora_toolchain::lib::bin::ensure_startup_binaries().await;
    warm_font_name_cache();
    match install_persisted_pandora_fonts().await {
        Ok(Some(installed)) => {
            let dirs = installed.dirs.iter()
                .map(|dir| dir.display().to_string())
                .collect::<Vec<_>>()
                .join(", ");
            let cache = if installed.cache_refreshed { "refreshed" } else { "not refreshed" };
            println!("[fonts] installed {} persisted font file(s) to {} (font cache {})", installed.count, dirs, cache);
        }
        Ok(None) => {}
        Err(e) => eprintln!("[fonts] persisted font install failed: {}", e),
    }
    let env = get_pandora_env();
    // Two modes that mean opposite things about the same process: `--mini` takes work from a
    // coordinator, `--orchestrator` gives it away and runs none. A machine told to do both would
    // pick whichever check ran first, which is not a thing to decide by reading order.
    if pandora_toolchain::pnworker::link::client::is_mini()
        && pandora_toolchain::pnworker::link::coordinator::is_orchestrator()
    {
        eprintln!(
            "[Pandora] --mini and --orchestrator are opposites: a node takes work, an orchestrator only hands it out. Pick one."
        );
        std::process::exit(78);
    }
    let (tx, rx): (Sender<JobClass>, Receiver<JobClass>) = channel(5);
    // The worker loop is where every job lives. Nothing else notices if it stops: Discord keeps
    // answering, the API keeps accepting submissions, and each one lands in a channel that is
    // never read again — a bot that looks completely healthy and encodes nothing, with no error
    // anywhere to say why. So the task is watched, and its ending is turned into an exit the
    // restart loop can act on.
    let worker = tokio::spawn(pn_worker(rx));
    tokio::spawn(async move {
        match worker.await {
            Ok(()) => eprintln!("[Pandora] the worker loop returned; nothing would run any more"),
            Err(error) if error.is_panic() => {
                eprintln!("[Pandora] the worker loop panicked: {error}")
            }
            Err(error) => eprintln!("[Pandora] the worker loop stopped: {error}"),
        }
        eprintln!("[Pandora] exiting so the restart loop can bring the queue back");
        std::process::exit(70);
    });
    // A node has no inbound surface by design, and its `env.pandora` is very often a copy of the
    // coordinator's with the link keys added — which used to mean it quietly served the whole API
    // on whatever `api_port` it inherited. Nothing on a node needs it: the consoles, the job
    // routes and the submit tiers all belong to the machine that owns the queue.
    let mini = pandora_toolchain::pnworker::link::client::is_mini();
    if !mini && cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        let release = pandora_toolchain::pnworker::link::board::local_release();
        if let Some(bundle) = release.binaries {
            println!("[link] serving {} coordinator binaries for {} (glibc >= {})", bundle.files.len(), release.commit, bundle.glibc);
        } else {
            eprintln!("[link] no coordinator binary package for running commit {}; rebuild the Docker image with PANDORA_SOURCE_COMMIT set to that commit", release.commit);
        }
    }
    // Boot profiles belong to whatever holds the roster and the queue. A node has neither: it takes
    // work from a coordinator and has nothing to start.
    if !mini {
        pandora_toolchain::pnworker::boot::manager::spawn();
    }
    // Idle time goes to Caramel's dataset on a machine that encodes its own queue. A node's idle
    // time is its coordinator's to give, and an orchestrator has a queue that is never empty of
    // other machines' work.
    if !mini && !pandora_toolchain::pnworker::link::coordinator::is_orchestrator() {
        pandora_toolchain::pnworker::research::spawn();
    }
    if mini {
        if env.get(API_PORT).is_some_and(|port| port.trim().parse::<u16>().is_ok_and(|p| p != 0)) {
            println!("[Pandora] mini mode: api_port is set but no API will be served");
        }
    } else if let Some(port) = env.get(API_PORT).and_then(|s| s.trim().parse::<u16>().ok()).filter(|p| *p != 0) {
        let api_tx = tx.clone();
        tokio::spawn(async move {
            if let Err(e) = pandora_toolchain::lib::http::api::serve(api_tx, port).await {
                eprintln!("[Pandora API] {e}");
            }
        });
    }
    pandora_toolchain::pnworker::messages::init_language_files();

    if pandora_toolchain::pnworker::link::coordinator::is_orchestrator() {
        // Said out loud because every other symptom of this mode is a job that does not start on
        // this machine, which is indistinguishable from a queue that is merely stuck.
        println!(
            "[Pandora] starting as an orchestrator: this machine downloads no video and runs no encodes; every job that can be leased waits for a Pandora Mini node"
        );
        if !env
            .get(LINK_ENABLED)
            .is_some_and(|value| matches!(value.trim().to_ascii_lowercase().as_str(), "true" | "1" | "yes" | "on"))
        {
            // The mode implies it, so this is a note rather than a refusal — but an operator
            // reading `link_enabled|pntools|false` in their config deserves to know it is not the
            // switch that is in charge here.
            println!("[Pandora] orchestrator mode implies link_enabled; the key is ignored");
        }
    }

    // Pandora Mini. Everything above this line is the runtime a node needs — the worker loop, the
    // tool binaries, the fonts, the localisation — and everything below it is Discord. A node runs
    // the first and none of the second: it takes its work from a coordinator's link instead of
    // from a guild, and every job it runs uses `Frontend::None`, which the worker pipeline already
    // treats as a no-op for every message edit, reaction and presence update.
    if mini {
        println!("[Pandora] starting in mini mode: no Discord client will be started");
        pandora_toolchain::pnworker::link::client::run(tx, refresh_pandora_fonts).await;
        return;
    }

    let http = serenity::http::HttpBuilder::new(env.get(TOKEN).cloned().unwrap_or_default())
        .client(discord_http_client())
        .build();
    let mut discord = serenity::client::ClientBuilder::new_with_http(http, GatewayIntents::all())
        .event_handler(Handler { tx })
        .await
        .unwrap();

    if let Err(why) = discord.start().await {
        println!("{}", why);
    }
}
