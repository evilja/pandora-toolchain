use crate::lib::db::core::JobDb;
use crate::pnworker::core::Stage;
use crate::pnworker::estimate::remaining_secs_active;
use crate::pnworker::messages::{
    BACKUPALL_PROG, CARAMEL_DONE, CARAMEL_ENCODE_PROG, CARAMEL_FAIL, CARAMEL_PROG, CARAMEL_UPLOAD_PROG, CARAMEL_VERIFY_PROG, ENCODE_AUDIO_PROG, ENCODE_CONCAT_PROG, ENCODE_MUX_PROG, SUBSMEDIA_DONE, SUBSMEDIA_FAIL, SUBSMEDIA_PROG, ENCODE_PROG, MessagePayload, PROBE_ROW, TORRENT_PROG,
    TORRENT_PROG_SELECT, UPLOAD_BACKUP_PROG, UPLOAD_DONE, UPLOAD_PROG,
};

pub(crate) async fn persist_side_effects(
    db: &JobDb,
    job_id: u64,
    payload: &MessagePayload,
    stage: Option<Stage>,
    encode_warnings: &[String],
) {
    let MessagePayload::Progress(id, args) = payload else {
        return;
    };
    if *id == ENCODE_PROG {
        let frame = args.get(1).cloned().unwrap_or_default();
        let total = args.get(2).cloned().unwrap_or_default();
        let fps = args.get(3).cloned().unwrap_or_default();
        let v = serde_json::json!({
            "type": "encode", "frame": frame, "total": total,
            "fps": fps, "kbps": args.get(4),
            "percent": encode_percent(&frame, &total),
            "eta_secs": encode_eta_secs(&frame, &total, &fps),
        });
        db.update_progress(job_id, &v.to_string()).await.ok();
    } else if *id == ENCODE_CONCAT_PROG {
        let frame = args.get(0).cloned().unwrap_or_default();
        let total = args.get(1).cloned().unwrap_or_default();
        let fps = args.get(2).cloned().unwrap_or_default();
        let v = serde_json::json!({
            "type": "encode", "frame": frame, "total": total,
            "fps": fps, "percent": encode_percent(&frame, &total),
            "eta_secs": encode_eta_secs(&frame, &total, &fps),
        });
        db.update_progress(job_id, &v.to_string()).await.ok();
    } else if *id == ENCODE_AUDIO_PROG || *id == ENCODE_MUX_PROG {
        let done = args.get(0).cloned().unwrap_or_default();
        let total = args.get(1).cloned().unwrap_or_default();
        let step = if *id == ENCODE_AUDIO_PROG { "audio" } else { "mux" };
        let v = serde_json::json!({
            "type": "mux", "step": step, "done": done, "total": total,
            "percent": mux_percent(&done, &total),
        });
        db.update_progress(job_id, &v.to_string()).await.ok();
    } else if *id == TORRENT_PROG {
        let v = serde_json::json!({
            "type": "download",
            "percent": args.get(0).and_then(|s| s.parse::<f64>().ok()).unwrap_or(0.0),
            "done": args.get(1), "total": args.get(2),
        });
        db.update_progress(job_id, &v.to_string()).await.ok();
    } else if *id == TORRENT_PROG_SELECT {
        let v = serde_json::json!({
            "type": "download",
            "percent": args.get(0).and_then(|s| s.parse::<f64>().ok()).unwrap_or(0.0),
            "done": args.get(1),
        });
        db.update_progress(job_id, &v.to_string()).await.ok();
    } else if *id == UPLOAD_PROG {
        let display_args = upload_display_args(args);
        if stage == Some(Stage::Uploaded) {
            let v = upload_links_json(args, encode_warnings);
            db.update_links(job_id, &v.to_string()).await.ok();
            let p = serde_json::json!({ "type": "upload", "percent": 100, "hosts": display_args });
            db.update_progress(job_id, &p.to_string()).await.ok();
        } else {
            let v = serde_json::json!({
                "type": "upload",
                "percent": upload_percent(display_args),
                "hosts": display_args,
            });
            db.update_progress(job_id, &v.to_string()).await.ok();
        }
    } else if *id == PROBE_ROW {
        let file_text = args.get(0).cloned().unwrap_or_default();
        let files = args.get(1)
            .and_then(|raw| serde_json::from_str::<Vec<serde_json::Value>>(raw).ok())
            .unwrap_or_else(|| parse_probe_options(&file_text));
        let v = serde_json::json!({
            "type": "probe", "file_text": file_text,
            "files": &files, "file_options": files,
        });
        db.update_progress(job_id, &v.to_string()).await.ok();
    } else if *id == UPLOAD_DONE {
        let display_args = upload_display_args(args);
        let v = upload_links_json(args, encode_warnings);
        db.update_links(job_id, &v.to_string()).await.ok();
        let p = serde_json::json!({ "type": "upload", "percent": 100, "hosts": display_args });
        db.update_progress(job_id, &p.to_string()).await.ok();
    } else if *id == UPLOAD_BACKUP_PROG {
        let display_args = upload_display_args(args);
        if stage == Some(Stage::Uploaded) {
            let mut v = serde_json::json!({ "drive": display_args.first() });
            add_warnings(&mut v, encode_warnings);
            db.update_links(job_id, &v.to_string()).await.ok();
            let p = serde_json::json!({ "type": "upload", "percent": 100, "hosts": display_args });
            db.update_progress(job_id, &p.to_string()).await.ok();
        } else {
            let v = serde_json::json!({
                "type": "upload",
                "percent": upload_percent(display_args),
                "hosts": display_args,
            });
            db.update_progress(job_id, &v.to_string()).await.ok();
        }
    } else if *id == SUBSMEDIA_PROG {
        let v = serde_json::json!({
            "type": "subsmedia",
            "percent": args.get(0).and_then(|s| s.parse::<u64>().ok()).unwrap_or(0),
        });
        db.update_progress(job_id, &v.to_string()).await.ok();
    } else if *id == SUBSMEDIA_DONE {
        let v = serde_json::json!({
            "type": "subsmedia", "percent": 100, "ready": true, "token": args.get(0),
        });
        db.update_progress(job_id, &v.to_string()).await.ok();
    } else if *id == CARAMEL_PROG {
        // The decisions so far ride as JSON after the printed arguments (`LiveSnapshot`).
        let live = args.get(7).and_then(|json| serde_json::from_str::<serde_json::Value>(json).ok());
        let v = serde_json::json!({
            "type": "caramel", "phase": "analysis",
            "percent": args.get(0).and_then(|percent| percent.parse::<u64>().ok()),
            "frame": args.get(1).and_then(|frame| frame.parse::<u64>().ok()),
            "total": args.get(2).and_then(|total| total.parse::<u64>().ok()),
            "fps": args.get(3).and_then(|fps| fps.parse::<f64>().ok()),
            "scenes": live.as_ref().and_then(|live| live.get("scenes").cloned()),
            "mean_crf": live.as_ref().and_then(|live| live.get("mean_crf").cloned()),
            "recent": live.as_ref().and_then(|live| live.get("recent").cloned()),
        });
        db.update_progress(job_id, &v.to_string()).await.ok();
    } else if *id == CARAMEL_ENCODE_PROG {
        let v = serde_json::json!({
            "type": "caramel", "phase": "encode",
            "percent": args.first().and_then(|percent| percent.parse::<u64>().ok()),
            "frame": args.get(1).and_then(|frame| frame.parse::<u64>().ok()),
            "total": args.get(2).and_then(|total| total.parse::<u64>().ok()),
            "fps": args.get(3).and_then(|fps| fps.parse::<f64>().ok()),
            "kbps": args.get(4).and_then(|kbps| kbps.parse::<f64>().ok()),
            "crf": args.get(5).and_then(|crf| crf.parse::<f64>().ok()),
        });
        db.update_progress(job_id, &v.to_string()).await.ok();
    } else if *id == CARAMEL_UPLOAD_PROG {
        let v = serde_json::json!({ "type": "caramel", "phase": "upload" });
        db.update_progress(job_id, &v.to_string()).await.ok();
    } else if *id == CARAMEL_VERIFY_PROG {
        let v = serde_json::json!({ "type": "caramel", "phase": "verify", "crfs": args.get(0) });
        db.update_progress(job_id, &v.to_string()).await.ok();
    } else if *id == CARAMEL_DONE {
        // The whole report rides in the row, so a client polling `/jobs/:id` has it without a
        // second request; `/caramel/reports/:id` serves the same file for as long as it is kept.
        let report = match args.last() {
            Some(path) => tokio::fs::read(path)
                .await
                .ok()
                .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok()),
            None => None,
        };
        let v = serde_json::json!({
            "type": "caramel", "done": true, "percent": 100,
            "scenes": args.get(0).and_then(|scenes| scenes.parse::<u64>().ok()),
            "preset": args.get(1),
            "min_crf": args.get(2).and_then(|crf| crf.parse::<f64>().ok()),
            "max_crf": args.get(3).and_then(|crf| crf.parse::<f64>().ok()),
            "mean_crf": args.get(4).and_then(|crf| crf.parse::<f64>().ok()),
            "anchor_crf": args.get(5).and_then(|crf| crf.parse::<f64>().ok()),
            "report": report,
        });
        db.update_progress(job_id, &v.to_string()).await.ok();
    } else if *id == CARAMEL_FAIL {
        let v = serde_json::json!({ "type": "caramel", "error": args.get(0) });
        db.update_progress(job_id, &v.to_string()).await.ok();
    } else if *id == SUBSMEDIA_FAIL {
        let v = serde_json::json!({ "type": "subsmedia", "error": args.get(0) });
        db.update_progress(job_id, &v.to_string()).await.ok();
    } else if *id == BACKUPALL_PROG {
        let rows = args.get(0).cloned().unwrap_or_default();
        if stage == Some(Stage::Uploaded) {
            let v = serde_json::json!({ "episodes": rows });
            db.update_links(job_id, &v.to_string()).await.ok();
            let p = serde_json::json!({ "type": "upload_all", "percent": 100, "rows": rows });
            db.update_progress(job_id, &p.to_string()).await.ok();
        } else {
            let v = serde_json::json!({
                "type": "upload_all",
                "percent": backupall_percent(&rows),
                "rows": rows,
            });
            db.update_progress(job_id, &v.to_string()).await.ok();
        }
    }
}

fn upload_links_json(args: &[String], encode_warnings: &[String]) -> serde_json::Value {
    let display_args = upload_display_args(args);
    // Index 4 was retired and now carries the optional Lumiere HLS master URL. Private Drive
    // metadata remains at index 5 and later for compatibility with already stored rows.
    let mut v = serde_json::json!({
        "drive": display_args.get(0),
        "byse": display_args.get(1).map(|s| normalize_byse_link(s)),
        "lulustream": display_args.get(2).map(|s| normalize_lulu_link(s)),
        "voe": display_args.get(3).map(|s| normalize_voe_link(s)),
        "hls": display_args.get(4),
    });
    if let Some(obj) = v.as_object_mut() {
        if let Some(file_id) = args.get(5).map(|s| s.trim()).filter(|s| !s.is_empty()) {
            obj.insert("drive_file_id".to_string(), serde_json::json!(file_id));
        }
        if let Some(folder_id) = args.get(6).map(|s| s.trim()).filter(|s| !s.is_empty()) {
            obj.insert("drive_folder_id".to_string(), serde_json::json!(folder_id));
        }
        if let Some(profile) = args.get(7).map(|s| s.trim()).filter(|s| !s.is_empty()) {
            obj.insert("drive_profile".to_string(), serde_json::json!(profile));
        }
    }
    add_warnings(&mut v, encode_warnings);
    v
}

fn upload_display_args(args: &[String]) -> &[String] {
    let len = args.len().min(5);
    &args[..len]
}

fn normalize_lulu_link(link: &str) -> String {
    let trimmed = link.trim();
    for prefix in ["https://lulustream.com/", "http://lulustream.com/", "https://luluvdo.com/", "http://luluvdo.com/"] {
        if let Some(rest) = trimmed.strip_prefix(prefix) {
            let code = rest.strip_prefix("e/").unwrap_or(rest).trim_matches('/');
            if !code.is_empty() && !code.contains('/') {
                return format!("https://luluvdo.com/e/{}", code);
            }
        }
    }
    trimmed.to_string()
}

// Byse was Filemoon, and links stored under the old brand still arrive here.
// Only the *known retired* hosts are rewritten: the live domain is resolved per
// upload by the broker, so a link already on a current host must be left exactly
// as it is rather than pinned back to the compiled-in fallback.
fn normalize_byse_link(link: &str) -> String {
    let trimmed = link.trim();
    for host in ["filemoon.sx", "filemoon.to", "filemoon.com"] {
        for scheme in ["https://", "http://"] {
            let Some(rest) = trimmed.strip_prefix(&format!("{}{}/", scheme, host)) else {
                continue;
            };
            let code = rest
                .strip_prefix("e/")
                .or_else(|| rest.strip_prefix("d/"))
                .unwrap_or(rest)
                .trim_matches('/');
            if !code.is_empty() && !code.contains('/') {
                return format!("https://byse.sx/e/{}", code);
            }
        }
    }
    trimmed.to_string()
}

fn normalize_voe_link(link: &str) -> String {
    let trimmed = link.trim();
    for prefix in ["https://voe.sx/", "http://voe.sx/"] {
        if let Some(rest) = trimmed.strip_prefix(prefix) {
            let code = rest.strip_prefix("e/").unwrap_or(rest).trim_matches('/');
            if !code.is_empty() && !code.contains('/') {
                return format!("https://voe.sx/e/{}", code);
            }
        }
    }
    trimmed.to_string()
}

fn add_warnings(v: &mut serde_json::Value, encode_warnings: &[String]) {
    if encode_warnings.is_empty() {
        return;
    }
    if let Some(obj) = v.as_object_mut() {
        obj.insert("warnings".to_string(), serde_json::json!(encode_warnings));
    }
}

pub(crate) fn drive_link_from_payload(payload: &MessagePayload) -> Option<String> {
    let MessagePayload::Progress(id, args) = payload else {
        return None;
    };
    if *id == UPLOAD_DONE || *id == UPLOAD_PROG || *id == UPLOAD_BACKUP_PROG {
        return args.get(0).cloned();
    }
    None
}

fn parse_probe_options(files: &str) -> Vec<serde_json::Value> {
    files
        .lines()
        .filter_map(|line| {
            let rest = line.strip_prefix('`')?;
            let end = rest.find('`')?;
            let index = &rest[..end];
            let label = line.replace('`', "");
            Some(serde_json::json!({
                "index": index.parse::<u64>().unwrap_or(0),
                "name": label,
                "bytes": 0,
            }))
        })
        .collect()
}

fn encode_percent(frame: &str, total: &str) -> u64 {
    let f = frame.parse::<f64>().unwrap_or(0.0);
    let t = total.parse::<f64>().unwrap_or(0.0);
    if t <= 0.0 {
        return 0;
    }
    ((f / t) * 100.0).clamp(0.0, 100.0) as u64
}

// The audio step counts `m:ss`, the mux step frames; both reduce to a plain number of units.
fn mux_units(value: &str) -> Option<f64> {
    match value.split_once(':') {
        Some((minutes, seconds)) => Some(minutes.parse::<f64>().ok()? * 60.0 + seconds.parse::<f64>().ok()?),
        None => value.parse().ok(),
    }
}

fn mux_percent(done: &str, total: &str) -> u64 {
    match (mux_units(done), mux_units(total)) {
        (Some(done), Some(total)) if total > 0.0 => ((done / total) * 100.0).clamp(0.0, 100.0) as u64,
        _ => 0,
    }
}

fn encode_eta_secs(frame: &str, total: &str, fps: &str) -> Option<u64> {
    remaining_secs_active(
        frame.parse().ok(),
        total.parse().ok(),
        fps.parse().ok(),
    )
}

fn upload_percent(hosts: &[String]) -> u64 {
    let mut sum = 0.0;
    let mut n = 0.0;
    for h in hosts {
        let h = h.trim();
        if h.is_empty() {
            continue;
        }
        if h.starts_with("http") {
            sum += 100.0;
            n += 1.0;
            continue;
        }
        for tok in h.split_whitespace() {
            if let Some((a, b)) = tok.split_once('/') {
                if let (Ok(a), Ok(b)) = (a.parse::<f64>(), b.parse::<f64>()) {
                    if b > 0.0 {
                        sum += (a / b * 100.0).min(100.0);
                        n += 1.0;
                    }
                    break;
                }
            }
        }
    }
    if n > 0.0 { (sum / n).round() as u64 } else { 0 }
}

fn backupall_percent(rows: &str) -> u64 {
    let mut sum = 0.0;
    let mut n = 0.0;
    for row in rows.lines() {
        let row = row.trim();
        if row.is_empty() {
            continue;
        }
        n += 1.0;
        if row.contains("http") || row.contains("Başarısız") || row.contains("İptal") {
            sum += 100.0;
            continue;
        }
        for tok in row.split_whitespace() {
            if let Some((a, b)) = tok.trim_end_matches("MB").split_once('/') {
                if let (Ok(a), Ok(b)) = (a.parse::<f64>(), b.parse::<f64>()) {
                    if b > 0.0 {
                        sum += (a / b * 100.0).min(100.0);
                    }
                    break;
                }
            }
        }
    }
    if n > 0.0 { (sum / n).round() as u64 } else { 0 }
}

#[cfg(test)]
mod tests {

    #[test]
    fn mux_percent_reads_clock_and_frames() {
        assert_eq!(super::mux_percent("11:50", "23:41"), 49);
        assert_eq!(super::mux_percent("34082", "34082"), 100);
        assert_eq!(super::mux_percent("0:30", "?"), 0);
    }

    use super::*;

    #[test]
    fn legacy_probe_rows_are_promoted_to_typed_files() {
        let files = parse_probe_options("`7` — Episode 07 (734MB)\n`12` — E12");
        assert_eq!(files.len(), 2);
        assert_eq!(files[0]["index"], 7);
        assert_eq!(files[0]["name"], "7 — Episode 07 (734MB)");
        assert_eq!(files[0]["bytes"], 0);
        assert_eq!(files[1]["index"], 12);
    }

    #[test]
    fn normalize_lulu_link_converts_file_codes_to_embed_urls() {
        assert_eq!(
            normalize_lulu_link("https://lulustream.com/yzip3nvuot20"),
            "https://luluvdo.com/e/yzip3nvuot20",
        );
        assert_eq!(
            normalize_lulu_link("https://luluvdo.com/e/yzip3nvuot20"),
            "https://luluvdo.com/e/yzip3nvuot20",
        );
    }

    #[test]
    fn normalize_byse_link_rewrites_only_the_retired_filemoon_hosts() {
        assert_eq!(
            normalize_byse_link("https://filemoon.sx/d/abc123"),
            "https://byse.sx/e/abc123",
        );
        assert_eq!(
            normalize_byse_link("https://filemoon.to/e/abc123"),
            "https://byse.sx/e/abc123",
        );
        // The broker resolves the live domain per upload, so a link already on a
        // current host must survive untouched rather than being pinned back to
        // the compiled-in fallback.
        assert_eq!(
            normalize_byse_link("https://moved.example/e/abc123"),
            "https://moved.example/e/abc123",
        );
    }

    #[test]
    fn normalize_voe_link_converts_file_codes_to_embed_urls() {
        assert_eq!(
            normalize_voe_link("https://voe.sx/abc123"),
            "https://voe.sx/e/abc123",
        );
        assert_eq!(
            normalize_voe_link("https://voe.sx/e/abc123"),
            "https://voe.sx/e/abc123",
        );
    }

    #[test]
    fn upload_links_json_keeps_drive_ids_but_display_args_hide_them() {
        let args = vec![
            "https://drive.google.com/file/d/file123/view?usp=sharing".to_string(),
            "https://byse.sx/e/byse".to_string(),
            "https://luluvdo.com/e/lulu".to_string(),
            "https://voe.sx/e/voe".to_string(),
            "https://files.example/lumiere/v1/hls/token/master.m3u8".to_string(),
            "file123".to_string(),
            "folder456".to_string(),
            "guild:1".to_string(),
            "private-delete-token".to_string(),
            "smartcode".to_string(),
        ];

        let links = upload_links_json(&args, &[]);

        assert_eq!(upload_display_args(&args).len(), 5);
        assert_eq!(links["drive_file_id"], "file123");
        assert_eq!(links["drive_folder_id"], "folder456");
        assert_eq!(links["drive_profile"], "guild:1");
        assert_eq!(links["hls"], "https://files.example/lumiere/v1/hls/token/master.m3u8");
        assert!(!links.to_string().contains("private-delete-token"));
        assert!(!links.to_string().contains("smartcode"));
    }
}
