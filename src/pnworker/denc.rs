use std::path::Path;

use crate::lib::bin::resolve_runtime_binary;
use crate::pnworker::util::{job_cancelled, ToolResult};

// Black 1080p with a silent stereo track, so a normal encode can map both streams. The caller
// names the finished file; this writes it beside that path and renames it into place.
pub async fn write_dummy_source(directory: &Path, target_path: &Path, seconds: u32, job_id: u64) -> ToolResult {
    if let Some(parent) = target_path.parent() {
        if let Err(e) = tokio::fs::create_dir_all(parent).await {
            eprintln!("[Pandora] job {job_id} dummy source directory failed: {e}");
            return ToolResult::Fail;
        }
    }
    // ffmpeg picks the muxer from the extension. A name ending in `.part` is rejected before a
    // frame is written, which is what made the first dummy jobs fail as a download.
    let partial = target_path.with_extension("denc.mkv");
    let video = format!("color=c=black:s=1920x1080:r=24:d={seconds}");
    let mut child = match tokio::process::Command::new(resolve_runtime_binary("ffmpeg"))
        .args([
            "-y",
            "-hide_banner",
            "-loglevel",
            "error",
            "-f",
            "lavfi",
            "-i",
            &video,
            "-f",
            "lavfi",
            "-i",
            "anullsrc=channel_layout=stereo:sample_rate=48000",
            "-t",
            &seconds.to_string(),
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            "-crf",
            "18",
            "-pix_fmt",
            "yuv420p",
            "-c:a",
            "aac",
            "-b:a",
            "128k",
            "-shortest",
            "-f",
            "matroska",
            &partial.display().to_string(),
        ])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
    {
        Ok(child) => child,
        Err(e) => {
            eprintln!("[Pandora] job {job_id} dummy source failed to start: {e}");
            return ToolResult::Fail;
        }
    };
    loop {
        if job_cancelled(directory) {
            child.start_kill().ok();
            let _ = child.wait().await;
            let _ = tokio::fs::remove_file(&partial).await;
            return ToolResult::Cancel;
        }
        match tokio::time::timeout(std::time::Duration::from_millis(200), child.wait()).await {
            Ok(Ok(status)) if status.success() => break,
            Ok(Ok(status)) => {
                let mut stderr = String::new();
                if let Some(mut pipe) = child.stderr.take() {
                    use tokio::io::AsyncReadExt;
                    let _ = pipe.read_to_string(&mut stderr).await;
                }
                eprintln!(
                    "[Pandora] job {job_id} dummy source exited {status}: {}",
                    stderr.trim()
                );
                let _ = tokio::fs::remove_file(&partial).await;
                return ToolResult::Fail;
            }
            Ok(Err(e)) => {
                eprintln!("[Pandora] job {job_id} dummy source wait failed: {e}");
                let _ = tokio::fs::remove_file(&partial).await;
                return ToolResult::Fail;
            }
            Err(_) => {}
        }
    }
    if let Err(e) = tokio::fs::rename(&partial, target_path).await {
        eprintln!("[Pandora] job {job_id} dummy source rename failed: {e}");
        return ToolResult::Fail;
    }
    ToolResult::Success
}
