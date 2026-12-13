// Operator hooks: programs Pandora runs when a job says something. Every user-visible effect of a
// job already passes through `lifecycle::render` as a message id and its arguments, which is the
// same stable vocabulary the locales are keyed by — so that is the event stream, and a hook is an
// executable that receives one event as a JSON line on stdin.
//
// Hooks run out of process, deliberately. Rust has no stable ABI, so a `dlopen`ed plugin would
// have to be built by the exact compiler and dependency set of the running pndc, and a panic or a
// stuck loop in it would take the worker down with it. A process can be written in anything
// (including Rust — see `examples/hook_log.rs`), is killed when it overruns, and cannot corrupt
// the queue. It is the same trade the tools make by talking to workers over stdout.
//
// `DB/hooks/hooks.toml` declares them; see docs/HOOKS.md for the format and the event fields.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, SystemTime};

use serde::{Deserialize, Serialize};
use tokio::io::AsyncWriteExt;
use tokio::sync::mpsc;

use crate::lib::sync::lock;
use crate::pnworker::core::{Job, Stage};
use crate::pnworker::messages::{format_payload, MessagePayload};

pub const HOOKS_DIR: &str = "DB/hooks";
const MANIFEST_NAME: &str = "hooks.toml";
pub const EVENT_VERSION: u32 = 1;
const DEFAULT_TIMEOUT_SECS: u64 = 30;
// Per hook. A hook subscribed to `*` sees every progress frame; if it cannot keep up, newer events
// are dropped (and said so) rather than piling up in memory or blocking the worker.
const LANE_CAPACITY: usize = 256;
// What of a hook's own stdout/stderr reaches pndc's console, per run.
const OUTPUT_LOG_LIMIT: usize = 4096;

#[derive(Deserialize, Clone, Debug, Default)]
struct Manifest {
    #[serde(default)]
    hook: Vec<HookSpec>,
}

#[derive(Deserialize, Clone, Debug, PartialEq)]
pub struct HookSpec {
    pub name: String,
    // argv, not a shell line: nothing is interpreted, and the same manifest means the same thing on
    // Windows. A relative program path is relative to `DB/hooks`.
    pub command: Vec<String>,
    // Message ids (`UPLOAD_DONE`), `stage:<Stage>` (fires once, when a job enters that stage), or
    // `*`. Empty matches nothing, so a half-written entry is inert rather than firing on everything.
    #[serde(default)]
    pub on: Vec<String>,
    // Optional `JobType` names (`Encode`, `Batch`); empty means every type.
    #[serde(default)]
    pub job_types: Vec<String>,
    #[serde(default = "default_timeout")]
    pub timeout_secs: u64,
}

fn default_timeout() -> u64 {
    DEFAULT_TIMEOUT_SECS
}

// The JSON a hook reads on stdin. Public so a Rust hook can deserialize it with the same type;
// fields are only ever added, and `version` changes if one changes meaning.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct HookEvent {
    pub version: u32,
    pub hook: String,
    pub job_id: u64,
    pub job_type: String,
    pub stage: String,
    // The stage the previous event for this job carried; `None` on a job's first event.
    pub previous_stage: Option<String>,
    pub stage_changed: bool,
    pub message_id: String,
    pub args: Vec<String>,
    // The message as the job's own frontend renders it, in `lang`.
    pub text: String,
    pub lang: String,
    pub server_id: Option<u64>,
    pub channel_id: u64,
    pub author: u64,
    pub worker: String,
    // Unix milliseconds.
    pub at: u64,
}

// What matching needs, computed before anything is formatted: most events match no hook, and a
// progress frame should cost a map lookup, not a localized render.
struct Facts<'a> {
    message_id: &'a str,
    job_type: String,
    stage: String,
    stage_changed: bool,
}

impl HookSpec {
    fn matches(&self, facts: &Facts) -> bool {
        if !self.job_types.is_empty() && !self.job_types.iter().any(|t| t == &facts.job_type) {
            return false;
        }
        self.on.iter().any(|on| {
            if on == "*" {
                return true;
            }
            match on.strip_prefix("stage:") {
                Some(stage) => facts.stage_changed && stage == facts.stage,
                None => on == facts.message_id,
            }
        })
    }
}

struct ManifestCache {
    modified: Option<SystemTime>,
    hooks: Vec<HookSpec>,
}

fn manifest_cache() -> &'static Mutex<ManifestCache> {
    static CACHE: OnceLock<Mutex<ManifestCache>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(ManifestCache { modified: None, hooks: Vec::new() }))
}

fn last_stages() -> &'static Mutex<HashMap<u64, Stage>> {
    static STAGES: OnceLock<Mutex<HashMap<u64, Stage>>> = OnceLock::new();
    STAGES.get_or_init(Default::default)
}

fn lanes() -> &'static Mutex<HashMap<String, mpsc::Sender<Invocation>>> {
    static LANES: OnceLock<Mutex<HashMap<String, mpsc::Sender<Invocation>>>> = OnceLock::new();
    LANES.get_or_init(Default::default)
}

struct Invocation {
    spec: HookSpec,
    event: HookEvent,
}

fn parse_manifest(text: &str) -> Result<Vec<HookSpec>, String> {
    let manifest: Manifest = toml::from_str(text).map_err(|e| e.to_string())?;
    let mut seen = std::collections::HashSet::new();
    for hook in &manifest.hook {
        if hook.name.trim().is_empty() {
            return Err("a hook has an empty name".into());
        }
        if hook.command.first().is_none_or(|p| p.trim().is_empty()) {
            return Err(format!("hook `{}` has no command", hook.name));
        }
        if !seen.insert(hook.name.clone()) {
            return Err(format!("hook `{}` is declared twice", hook.name));
        }
    }
    Ok(manifest.hook)
}

// The manifest is re-read whenever its mtime changes, so adding or editing a hook needs no
// restart. A manifest that does not parse disables every hook until it is fixed, and says why once.
async fn current_hooks(dir: &Path) -> Vec<HookSpec> {
    let path = dir.join(MANIFEST_NAME);
    let modified = match tokio::fs::metadata(&path).await {
        Ok(meta) => meta.modified().ok(),
        Err(_) => {
            let mut cache = lock(manifest_cache());
            cache.modified = None;
            cache.hooks.clear();
            return Vec::new();
        }
    };
    {
        let cache = lock(manifest_cache());
        if cache.modified.is_some() && cache.modified == modified {
            return cache.hooks.clone();
        }
    }
    let hooks = match tokio::fs::read_to_string(&path).await.map_err(|e| e.to_string()).and_then(|t| parse_manifest(&t)) {
        Ok(hooks) => {
            eprintln!("[Pandora] hooks: loaded {} from {}", hooks.len(), path.display());
            hooks
        }
        Err(e) => {
            eprintln!("[Pandora] hooks: {} is not valid, every hook is off until it is fixed: {}", path.display(), e);
            Vec::new()
        }
    };
    let mut cache = lock(manifest_cache());
    cache.modified = modified;
    cache.hooks = hooks.clone();
    hooks
}

// Records the stage this job's message was rendered at and returns the one before it. Stages are
// observed at render time: a job whose stage moves without saying anything is not seen to move
// until it next does.
fn observe_stage(job_id: u64, stage: Stage) -> Option<Stage> {
    lock(last_stages()).insert(job_id, stage)
}

pub(crate) fn forget(job_id: u64) {
    lock(last_stages()).remove(&job_id);
}

fn now_millis() -> u64 {
    SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).unwrap_or_default().as_millis() as u64
}

// Called from `lifecycle::render` for every message a job shows. Never waits on a hook: matching
// invocations are queued on the hook's own lane and this returns.
pub(crate) async fn observe(job: &Job, payload: &MessagePayload) {
    let previous = observe_stage(job.job_id, job.ready);
    let hooks = current_hooks(Path::new(HOOKS_DIR)).await;
    if hooks.is_empty() {
        return;
    }
    let (message_id, args): (&str, &[String]) = match payload {
        MessagePayload::Static(id) => (id, &[]),
        MessagePayload::Progress(id, args) => (id, args),
    };
    let facts = Facts {
        message_id,
        job_type: format!("{:?}", job.job_type),
        stage: format!("{:?}", job.ready),
        stage_changed: previous != Some(job.ready),
    };
    let matched: Vec<HookSpec> = hooks.into_iter().filter(|h| h.matches(&facts)).collect();
    if matched.is_empty() {
        return;
    }
    let base = HookEvent {
        version: EVENT_VERSION,
        hook: String::new(),
        job_id: job.job_id,
        job_type: facts.job_type,
        stage: facts.stage,
        previous_stage: previous.map(|s| format!("{:?}", s)),
        stage_changed: facts.stage_changed,
        message_id: message_id.to_string(),
        args: args.to_vec(),
        text: format_payload(payload, &job.lang),
        lang: job.lang.clone(),
        server_id: job.server_id,
        channel_id: job.channel_id,
        author: job.author,
        worker: job.worker.clone(),
        at: now_millis(),
    };
    for spec in matched {
        let mut event = base.clone();
        event.hook = spec.name.clone();
        enqueue(Invocation { spec, event });
    }
}

// One lane per hook name: events reach a hook in the order they happened, and a slow hook delays
// only itself.
fn enqueue(invocation: Invocation) {
    let name = invocation.spec.name.clone();
    let mut lanes = lock(lanes());
    let sender = lanes.entry(name.clone()).or_insert_with(|| spawn_lane(&name));
    match sender.try_send(invocation) {
        Ok(()) => {}
        Err(mpsc::error::TrySendError::Full(invocation)) => {
            eprintln!(
                "[Pandora] hook `{}` is {} events behind; dropped {} for job {}",
                name, LANE_CAPACITY, invocation.event.message_id, invocation.event.job_id
            );
        }
        Err(mpsc::error::TrySendError::Closed(invocation)) => {
            let fresh = spawn_lane(&name);
            let _ = fresh.try_send(invocation);
            lanes.insert(name, fresh);
        }
    }
}

fn spawn_lane(name: &str) -> mpsc::Sender<Invocation> {
    let (tx, mut rx) = mpsc::channel::<Invocation>(LANE_CAPACITY);
    let name = name.to_string();
    tokio::spawn(async move {
        while let Some(invocation) = rx.recv().await {
            if let Err(e) = run_hook(Path::new(HOOKS_DIR), &invocation.spec, &invocation.event).await {
                eprintln!(
                    "[Pandora] hook `{}` on {} for job {}: {}",
                    name, invocation.event.message_id, invocation.event.job_id, e
                );
            }
        }
    });
    tx
}

// `./notify` and `bin/notify` are files in the hooks directory; `python3` is looked up on PATH.
// Resolved to an absolute path here because how a relative program combines with `current_dir`
// differs between platforms.
fn resolve_program(dir: &Path, program: &str) -> PathBuf {
    let path = Path::new(program);
    let has_separator = program.contains('/') || program.contains('\\');
    if path.is_absolute() || !has_separator {
        return path.to_path_buf();
    }
    let dir = if dir.is_absolute() {
        dir.to_path_buf()
    } else {
        std::env::current_dir().unwrap_or_default().join(dir)
    };
    dir.join(path)
}

fn clipped(bytes: &[u8]) -> String {
    let text = String::from_utf8_lossy(bytes);
    let text = text.trim_end();
    if text.len() <= OUTPUT_LOG_LIMIT {
        return text.to_string();
    }
    let mut end = OUTPUT_LOG_LIMIT;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}… ({} bytes more)", &text[..end], text.len() - end)
}

// Runs one hook for one event: JSON line on stdin, a few fields repeated as environment variables
// for shell one-liners, working directory `dir`. Its output goes to pndc's console under its name.
// Overrunning `timeout_secs` kills the hook (not processes it started itself).
pub async fn run_hook(dir: &Path, spec: &HookSpec, event: &HookEvent) -> Result<(), String> {
    let program = resolve_program(dir, &spec.command[0]);
    let mut command = tokio::process::Command::new(&program);
    command
        .args(&spec.command[1..])
        .current_dir(dir)
        .env("PANDORA_HOOK", &spec.name)
        .env("PANDORA_EVENT_VERSION", EVENT_VERSION.to_string())
        .env("PANDORA_JOB_ID", event.job_id.to_string())
        .env("PANDORA_JOB_TYPE", &event.job_type)
        .env("PANDORA_STAGE", &event.stage)
        .env("PANDORA_MESSAGE_ID", &event.message_id)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let mut child = command.spawn().map_err(|e| format!("could not start {}: {}", program.display(), e))?;
    let mut line = serde_json::to_vec(event).map_err(|e| e.to_string())?;
    line.push(b'\n');
    if let Some(mut stdin) = child.stdin.take() {
        // A hook that never reads stdin closes it; that is its business, not an error.
        let _ = stdin.write_all(&line).await;
    }
    let output = match tokio::time::timeout(Duration::from_secs(spec.timeout_secs.max(1)), child.wait_with_output()).await {
        Ok(result) => result.map_err(|e| e.to_string())?,
        Err(_) => return Err(format!("killed after {}s", spec.timeout_secs.max(1))),
    };
    for (stream, bytes) in [("out", &output.stdout), ("err", &output.stderr)] {
        let text = clipped(bytes);
        if !text.is_empty() {
            eprintln!("[hook {} {}] {}", spec.name, stream, text);
        }
    }
    if !output.status.success() {
        return Err(format!("exited with {}", output.status));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(on: &[&str], job_types: &[&str]) -> HookSpec {
        HookSpec {
            name: "t".into(),
            command: vec!["true".into()],
            on: on.iter().map(|s| s.to_string()).collect(),
            job_types: job_types.iter().map(|s| s.to_string()).collect(),
            timeout_secs: 5,
        }
    }

    fn facts<'a>(message_id: &'a str, stage: &str, stage_changed: bool) -> Facts<'a> {
        Facts { message_id, job_type: "Encode".into(), stage: stage.into(), stage_changed }
    }

    #[test]
    fn matches_message_ids_stages_and_wildcards() {
        assert!(spec(&["UPLOAD_DONE"], &[]).matches(&facts("UPLOAD_DONE", "Uploaded", false)));
        assert!(!spec(&["UPLOAD_DONE"], &[]).matches(&facts("ENCODE_PROG", "Encoding", false)));
        assert!(spec(&["*"], &[]).matches(&facts("ENCODE_PROG", "Encoding", false)));
        // A stage subscription fires on entry, not on every message the job shows while in it.
        assert!(spec(&["stage:Failed"], &[]).matches(&facts("X", "Failed", true)));
        assert!(!spec(&["stage:Failed"], &[]).matches(&facts("X", "Failed", false)));
        assert!(!spec(&[], &[]).matches(&facts("UPLOAD_DONE", "Uploaded", true)));
    }

    #[test]
    fn job_type_filter_narrows() {
        assert!(spec(&["*"], &["Encode"]).matches(&facts("X", "Queued", true)));
        assert!(!spec(&["*"], &["Batch"]).matches(&facts("X", "Queued", true)));
    }

    #[test]
    fn manifest_parses_and_refuses_what_cannot_run() {
        let hooks = parse_manifest(
            r#"
            [[hook]]
            name = "notify"
            command = ["./notify.sh", "--quiet"]
            on = ["UPLOAD_DONE", "stage:Failed"]

            [[hook]]
            name = "all"
            command = ["python3", "log.py"]
            on = ["*"]
            job_types = ["Encode"]
            timeout_secs = 5
            "#,
        )
        .unwrap();
        assert_eq!(hooks.len(), 2);
        assert_eq!(hooks[0].timeout_secs, DEFAULT_TIMEOUT_SECS);
        assert_eq!(hooks[1].job_types, vec!["Encode".to_string()]);

        assert!(parse_manifest("[[hook]]\nname = \"x\"\ncommand = []\n").is_err());
        assert!(parse_manifest("[[hook]]\nname = \"x\"\ncommand = [\"a\"]\n[[hook]]\nname = \"x\"\ncommand = [\"b\"]\n").is_err());
        assert_eq!(parse_manifest("").unwrap(), Vec::<HookSpec>::new());
    }

    #[test]
    fn stage_changes_are_seen_once() {
        let id = 9_000_001;
        assert_eq!(observe_stage(id, Stage::Queued), None);
        assert_eq!(observe_stage(id, Stage::Queued), Some(Stage::Queued));
        assert_eq!(observe_stage(id, Stage::Failed), Some(Stage::Queued));
        forget(id);
        assert_eq!(observe_stage(id, Stage::Failed), None);
        forget(id);
    }

    #[test]
    fn relative_programs_live_in_the_hooks_directory() {
        let dir = Path::new("/srv/DB/hooks");
        assert_eq!(resolve_program(dir, "./notify"), Path::new("/srv/DB/hooks/./notify"));
        assert_eq!(resolve_program(dir, "bin/notify"), Path::new("/srv/DB/hooks/bin/notify"));
        assert_eq!(resolve_program(dir, "python3"), Path::new("python3"));
        assert_eq!(resolve_program(dir, "/usr/bin/env"), Path::new("/usr/bin/env"));
    }

    fn event() -> HookEvent {
        HookEvent {
            version: EVENT_VERSION,
            hook: "t".into(),
            job_id: 42,
            job_type: "Encode".into(),
            stage: "Uploaded".into(),
            previous_stage: Some("Uploading".into()),
            stage_changed: true,
            message_id: "UPLOAD_DONE".into(),
            args: vec!["https://example.invalid/a".into()],
            text: "done".into(),
            lang: "en".into(),
            server_id: Some(1),
            channel_id: 2,
            author: 3,
            worker: "w".into(),
            at: 1,
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_hook_reads_the_event_on_stdin() {
        let dir = std::env::temp_dir().join(format!("pandora-hooks-{}", std::process::id()));
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let mut spec = spec(&["*"], &[]);
        spec.command = vec!["sh".into(), "-c".into(), "cat > got.json; echo \"$PANDORA_MESSAGE_ID\" > env.txt".into()];
        run_hook(&dir, &spec, &event()).await.unwrap();
        let got: HookEvent = serde_json::from_str(&tokio::fs::read_to_string(dir.join("got.json")).await.unwrap()).unwrap();
        assert_eq!(got, event());
        assert_eq!(tokio::fs::read_to_string(dir.join("env.txt")).await.unwrap().trim(), "UPLOAD_DONE");
        tokio::fs::remove_dir_all(&dir).await.ok();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn an_overrunning_hook_is_killed_and_a_failing_one_reported() {
        let dir = std::env::temp_dir();
        let mut slow = spec(&["*"], &[]);
        slow.command = vec!["sleep".into(), "30".into()];
        slow.timeout_secs = 1;
        let started = std::time::Instant::now();
        assert!(run_hook(&dir, &slow, &event()).await.unwrap_err().contains("killed"));
        assert!(started.elapsed() < Duration::from_secs(10));

        let mut failing = spec(&["*"], &[]);
        failing.command = vec!["sh".into(), "-c".into(), "exit 3".into()];
        assert!(run_hook(&dir, &failing, &event()).await.unwrap_err().contains("exit"));
    }
}
