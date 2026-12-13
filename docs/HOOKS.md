# HOOKS.md

Hooks are programs Pandora runs when a job says something. They are how you hook your own code
into Pandora (to post to another chat, mirror a finished upload, page someone when encodes fail)
without changing Pandora itself.

## How it works

Every user-visible effect of a job passes through `pnworker::lifecycle::render` as a message id
(`UPLOAD_DONE`, `ENCODE_PROG`, `JOB_CANCELLED`…) and its arguments: the same ids the locale TOMLs
are keyed by (see [LOCALIZATION.md](LOCALIZATION.md)). `pnworker::hooks::observe` runs there, right
after metrics. For each hook whose subscription matches, it queues one invocation and returns.
**The worker never waits on a hook.**

A hook is any executable. It receives **one event as a single JSON line on stdin**, runs with
`DB/hooks` as its working directory, and exits. What it prints to stdout or stderr appears in
pndc's console (and so in `GET /api/v1/console`) as `[hook <name> out]` / `[hook <name> err]`,
capped at 4 KiB per run. A non-zero exit is logged with the hook's name, the message id and the
job id.

### Why not in-process plugins

Rust has no stable ABI. A `cdylib` loaded with `dlopen` would have to be built with the exact
compiler and dependency versions of the running `pndc`, would be rebuilt on every gitsync, and a
panic or hang in it would take the worker and every queued job down with it. Hooks run out of
process instead, the same trade the tools make by talking to workers over stdout. A hook can still
be written in Rust: `examples/hook_log.rs` is one. It can also be a shell script, Python, or
anything else that reads stdin.

## `DB/hooks/hooks.toml`

```toml
[[hook]]
name = "notify"                       # unique; used in logs and as the lane name
command = ["./notify.sh", "--quiet"]  # argv, not a shell line
on = ["UPLOAD_DONE", "stage:Failed"]  # what to fire on
job_types = ["Encode", "Batch"]       # optional; empty = every type
timeout_secs = 30                     # optional; default 30

[[hook]]
name = "log"
command = ["./hook_log"]
on = ["stage:Queued", "stage:Uploaded", "stage:Failed", "stage:Cancelled", "stage:Declined"]
```

- **`command`** is an argv array, never passed through a shell, so a manifest means the same thing
  on every platform. A program containing a path separator (`./notify.sh`, `bin/x`) is resolved
  against `DB/hooks`; a bare name (`python3`, `sh`) is looked up on `PATH`. On Windows, scripts need
  their interpreter spelled out (`["powershell", "-File", "notify.ps1"]`).
- **`on`** entries are:
  - a message id (`UPLOAD_DONE`), which fires every time a job shows that message;
  - `stage:<Stage>` (`Queued`, `Probing`, `Probed`, `Downloading`, `Downloaded`, `Encoding`,
    `Encoded`, `Uploading`, `Uploaded`, `Failed`, `Declined`, `Cancelled`), which fires once,
    on the first message a job shows after entering that stage;
  - `*`, which fires on everything, progress frames included.

  An empty `on` matches nothing, so a half-written entry stays inert.
- **`job_types`** are `JobType` variant names (`Encode`, `Batch`, `Probe`, `Preview`, `Studio`,
  `Subs`, `Caramel`, …).
- **`timeout_secs`**: a hook still running after this is killed. Only the hook process itself is
  killed, not processes it spawned.

The manifest is re-read whenever its modification time changes, so adding or editing a hook needs
no restart. A manifest that fails to parse (bad TOML, an empty `command`, a duplicate `name`)
turns **every** hook off until it is fixed, and logs the reason once. With no manifest, hooks cost
one `stat` per rendered message.

## The event

```json
{
  "version": 1,
  "hook": "notify",
  "job_id": 1234,
  "job_type": "Encode",
  "stage": "Uploaded",
  "previous_stage": "Uploading",
  "stage_changed": true,
  "message_id": "UPLOAD_DONE",
  "args": ["…"],
  "text": "the message as the job's frontend shows it",
  "lang": "en",
  "server_id": 123456789012345678,
  "channel_id": 123456789012345678,
  "author": 123456789012345678,
  "worker": "…",
  "at": 1765584000000
}
```

- `args` are the message's arguments, exactly as the locale templates receive them. Their meaning
  per id is the template in `src/pnworker/locales/en.toml`.
- `text` is rendered in the job's own `lang`.
- `stage` / `previous_stage` are the job's stage when this message and the one before it were
  rendered. `previous_stage` is `null` on a job's first event. A job whose stage moves without
  showing a message is not seen to move until it next does.
- `server_id` is `null` for jobs with no guild (web submits, DMs). `at` is Unix milliseconds.
- Fields are only ever added. If one changes meaning, `version` changes.

The same event is also in the environment for one-liners: `PANDORA_HOOK`, `PANDORA_EVENT_VERSION`,
`PANDORA_JOB_ID`, `PANDORA_JOB_TYPE`, `PANDORA_STAGE`, `PANDORA_MESSAGE_ID`.

A Rust hook can deserialize into `pandora_toolchain::pnworker::hooks::HookEvent`. A hook outside
this repository needs only serde: copy the struct, or read a `serde_json::Value`.

## Ordering and back-pressure

Each hook has its own lane: events reach one hook in the order they happened, one invocation at a
time, and a slow hook delays only itself. A lane holds 256 pending events. Past that, new events for
that hook are dropped, and each drop is logged with the hook, message id and job id, so a hook
subscribed to `*` that cannot keep up never grows memory or blocks the worker. Hooks never retry.
A hook that must not miss anything should subscribe to `stage:` entries, which are rare, rather
than `*`.

## Acting back on Pandora

Hooks are observe-only: nothing a hook prints or returns changes the job. To make Pandora *do*
something in response (submit a job, cancel one), call the HTTP API with a bearer token. See
[API.md](API.md).

## Linked nodes

A coordinator renders every report a leased job's node sends back, so the coordinator's hooks
fire for jobs that run on nodes too. A node renders the same messages locally first, so hooks
installed on a node fire there as well. Install hooks on the coordinator unless you want them to
run on a particular node's machine. See [LINK.md](LINK.md).

## Trust

A hook runs with pndc's user, privileges and inherited environment. `DB/hooks/hooks.toml` has the
same standing as `env.pandora`: whoever can write it can run code as Pandora. `DB/` is gitignored,
so hooks are per-install and never committed.

## Example: a Rust hook

```bash
cargo build --release --example hook_log
mkdir -p DB/hooks && cp target/release/examples/hook_log DB/hooks/
cat >> DB/hooks/hooks.toml <<'EOF'
[[hook]]
name = "log"
command = ["./hook_log"]
on = ["stage:Queued", "stage:Uploaded", "stage:Failed", "stage:Cancelled", "stage:Declined"]
EOF
```

Each job's stage changes are appended to `DB/hooks/job-events.log`, and a finish or failure is
printed to the console.

## Example: a shell one-liner

```toml
[[hook]]
name = "failures"
command = ["sh", "-c", "echo \"job $PANDORA_JOB_ID failed\" >> failures.txt"]
on = ["stage:Failed"]
```
