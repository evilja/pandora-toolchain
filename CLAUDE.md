# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## Docs first

`docs/` is the authoritative, maintained description of this project — read the relevant file before changing an area, and update it when behavior changes:

- **docs/PROJECT.md** — module-by-module layout, coding conventions, and every on-disk config/runtime file format (`env.pandora`, `DB/config/<serverid>/meta.pandora` line indices, `meta.toml`, caches).
- **docs/DISCORD.md** — commands, authorization tiers, presence, `/job` and `/smartcode` flows.
- **docs/WORKER.md** — worker runtime, tool orchestration, torrent routing, cache/duplicate behavior.
- **docs/API.md** — HTTP routes, bearer tokens, web consoles, deployment.
- **docs/TOOLS.md** — `pncurl`, `pnass`, libkagami parsing, ASS line-length checks.
- **docs/LUMIERE_BROKER.md** — Cloudflare Worker, Drive profiles, secret migration, upload data flow.
- **docs/LOCALIZATION.md** — message IDs and translation TOMLs.
- **docs/LINK.md** — Pandora Mini linked nodes: `pndc --mini`, `pndc --orchestrator`, the lease protocol, what can be offloaded, failure handling.
- **docs/SETUP.md** — first-run configuration (`pndc --setup`), the required-key trigger, and the no-TTY template path.
- **docs/SUBTITLES.md** — the `/subs` browser subtitle editor: its files, document model, phone/desktop layout, and tools (HYDRA, timing, styles).
- **docs/CARAMEL.md** — Caramel's CRF model: the lab (`pnmpeg --caramel-lab`), the dataset, training and its gate (`pnmpeg --caramel-train`), installed models, and the idle-time research worker.
- **docs/HOOKS.md** — operator hooks: `DB/hooks/hooks.toml`, the JSON event a hook receives on stdin, ordering/timeouts, and why hooks are processes rather than loaded libraries.

`AGENTS.md` is the same index for other agents; keep the two consistent if you change the doc set.

## `lumiere-internal/` — never commit this

This repository is **public**. `lumiere-internal/` is the gitignored home for everything that must
stay private: security audits and their findings, roadmaps, plans, review reports, notes on unfixed
weaknesses, and anything else that would help someone attack the deployment. Write those here, not
at the repo root and not in `docs/`.

- **Do not commit anything from it, and do not un-ignore it.** A force-push does not undo a leak —
  GitHub keeps unreachable commits reachable by SHA long after the branch stops pointing at them.
- **Do not copy its contents into tracked files**, commit messages, or PR descriptions. Referring to
  a finding by its id (`SOL-S1`) is fine; restating the exploit is not.
- `docs/` describes how the project *behaves* and is public. `lumiere-internal/` describes what is
  *wrong with it* and is not. When a finding is fixed, the fix and its rationale belong in `docs/`
  and the commit message; the report stays here.
- If asked to produce a report, roadmap, audit, or plan, default to writing it in
  `lumiere-internal/` without being told.

## Build / test

```bash
cargo check --all-targets          # run this at minimum after any change
cargo build                        # all binaries; --bin <name> for one
cargo test --lib                   # ~275 unit tests, seconds to run
cargo test --lib <filter>          # single test or module, e.g. nyaaise::tests
cargo test -p kagami-trace         # the sub-crate's own tests
cargo test -p caramel-kernel       # Caramel Analysis' feature/model crate
./start.sh                         # build (incremental) + run pndc in a restart loop; a failed build retries instead of running the old binary
```

No formatter or clippy config is enforced; match surrounding style. Tests are `#[cfg(test)] mod tests` blocks inline across `src/lib/**`, `src/pnworker/**`, and `src/lumiere-broker/**`.

Docker (`docker-compose.yml`) builds release binaries and runs `pndc` behind cloudflared; `DB/` is a mounted volume.

## Git

Always commit finished work and push it to `main` — do not ask first, and do not open a branch or a PR. Commit only once `cargo check --all-targets` and `cargo test --lib` pass (plus `npm run check` in `cloudflare/lumiere-broker/` when the Worker changed). Split unrelated work into separate commits, and match the existing message style: a conventional prefix (`feat:` / `fix:` / `docs:`), then a body explaining the failure mode or the reason the change exists rather than restating the diff. Others push here too, so re-check `git status` before staging and never stage files you did not touch.

## Architecture

**One crate, many binaries.** `src/bin/*.rs` are separate processes: `pndc` (Discord bot + worker runtime + HTTP API, the only long-running one), and the tools `pncurl`, `pnp2p`, `pnmpeg`, `pnass`, `pnkagami`, `pnprotocol`, `pntrace`. `kagami-trace/` is a path dependency that must stay extraction-ready — it never depends back on Pandora (`pntrace` and `src/libkagami/tracing.rs` hold the Pandora-side glue). `caramel-kernel/` follows the same rule: it takes decoded frames in order and returns scenes with a CRF each, while `src/lib/mpeg/caramel.rs` owns ffmpeg/ffprobe, the whole-file scene pass, x264 zones and verification, and `pnx264/src/scenes.rs` runs the same decider inside chunk encoders.

**Non-obvious module wiring.** `src/lib.rs` maps directories with `#[path]` (`lib/mod.rs`, `lumiere-broker/mod.rs`). `src/helpers/` is *not* part of the library — `src/bin/pndc.rs` pulls it in with `#[path = "../helpers/pndc.rs"]`, and `helpers/handlers/mod.rs` starts with `use super::*`, so handlers see the binary's imports. Adding a handler means creating `src/helpers/handlers/<name>.rs` and declaring `mod <name>;` there.

**Tools talk to workers over stdout, not function calls.** `src/lib/protocol/` defines a line-oriented negotiated protocol; `src/lib.rs` exposes the `pn_emit!` / `pn_schema!` / `pn_data!` macros tools use to emit it (`lib_*` variants are for in-crate callers). A worker declares a `CliParam` spec in `pnworker/tools.rs` (`PNCURL_*`, `PNP2P_*`, `PNMPEG_*`, `PNASS_*`), spawns the tool with `pnworker::util::run_tool`, and dispatches opcodes in a closure: `0` progress, `1` success, `2` fail, `3` cancel, `4` custom, `5` duplicate torrent. Changing a tool's CLI or emitted schema means changing both sides.

**One job queue, two frontends.** `pndc::main` creates a `channel(5)` of `JobClass` and spawns both the worker loop (`pnworker::core::pn_worker`) and, when `api_port` is set, `lib::http::api::serve` with a clone of the sender — Discord and HTTP submits land in the same pipeline. `Job` never touches serenity directly: all user-visible effects go through `pnworker::frontend::Frontend` (`Discord` / `Web` / `None`), so web-submitted jobs no-op the message edits.

**All user-facing strings are localized.** Nothing hardcodes English into worker/handler output — add a const + entry in `src/pnworker/locales/{en,tr,jp}.toml` and fetch via `pnworker::messages`. A unit test enforces matching keys and arg counts across locales.

**Provider clients are thin adapters.** The external `capella` crate owns HTTP for AniSub, AnimeciX, OpenAnime, Anizm, and Hyperkira; `src/lib/http/<provider>/` adds only Pandora concerns (env/session persistence, caches for autocomplete, fansub resolution). Uploads go through `src/lumiere-broker/` (secretless, credentials live in Cloudflare Worker secrets) — not through `lib/http/curl`, which is the legacy/`pncurl --drive` path.

**Two copies of the git logic.** `src/lib/git/` reimplements `/init` `/attach` `/source` `/detach` for the HTTP API with plain params, while `src/bin/pndc.rs` keeps its own copy for Discord. They read and write the same `meta.toml` / `meta.pandora` files, so a change to either the meta format or the flow must be applied to both.

**Config formats are positional and unforgiving.** `env.pandora` lines are `NAME|pntools|VALUE` keyed by the consts in `lib/env/standard.rs`. `DB/config/<serverid>/meta.pandora` is line-indexed (lines 4-7 and 10 are dead Drive slots that must stay blank-but-present); `helpers::compose_server_meta` is the single writer, and per-site fansub lines are mapped by `pnworker::server_config::FansubSite`. See docs/PROJECT.md for the full index before touching either.

## Conventions

- Comments go *above* functions and explain intent/behaviour; the codebase uses no `///` doc comments.
- Error handling is deliberately loose — `.unwrap()` on regex/IO/JSON expected to succeed, `Result<(), Box<dyn std::error::Error>>` as the common shape, `Send + Sync` added only when a value crosses a spawn boundary.
- `Regex::new(r"...").unwrap()` per call site; `lazy_static`/`once_cell` are not dependencies.
- Async is tokio everywhere: `tokio::fs`, `AsyncWriteExt`, streaming via `resp.chunk().await?`. `src/lib/image/` is sync — wrap it in `spawn_blocking`.
- Logging is `log!(handle_opt, "msg\n")` with `Option<LoggingHandle>`.
- Launch `ffmpeg`/`ffprobe` only through `lib::bin::resolve_runtime_binary` so `DB/bin` portable builds win over PATH.

Multiple agents and the user work in this repo concurrently — expect uncommitted changes from others and re-read files before editing.
