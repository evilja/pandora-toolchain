// A Pandora hook written in Rust: reads the one event Pandora writes to stdin, appends a line to
// `job-events.log` in the hooks directory, and prints a summary when a job finishes or fails
// (printed lines show up in pndc's console under `[hook <name> out]`).
//
//   cargo build --release --example hook_log
//   cp target/release/examples/hook_log DB/hooks/
//
// and in DB/hooks/hooks.toml:
//
//   [[hook]]
//   name = "log"
//   command = ["./hook_log"]
//   on = ["stage:Queued", "stage:Uploaded", "stage:Failed", "stage:Cancelled", "stage:Declined"]
//
// It deserializes into `HookEvent` from this crate so the example breaks the build if the event
// ever changes shape. A hook outside this repository needs only serde: copy the struct, or read
// the fields it wants from a `serde_json::Value` — the contract is the JSON in docs/HOOKS.md.

use pandora_toolchain::pnworker::hooks::HookEvent;
use std::io::{Read, Write};

fn main() {
    let mut input = String::new();
    std::io::stdin().read_to_string(&mut input).expect("read stdin");
    let event: HookEvent = serde_json::from_str(input.trim()).expect("a Pandora hook event");

    let mut log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open("job-events.log")
        .expect("open job-events.log");
    writeln!(
        log,
        "{} job={} type={} {} -> {} {}",
        event.at,
        event.job_id,
        event.job_type,
        event.previous_stage.as_deref().unwrap_or("-"),
        event.stage,
        event.message_id
    )
    .expect("append");

    match event.stage.as_str() {
        "Uploaded" => println!("job {} finished: {}", event.job_id, event.args.join(" ")),
        "Failed" | "Cancelled" | "Declined" => {
            println!("job {} ended {}: {}", event.job_id, event.stage, event.text)
        }
        _ => {}
    }
}
