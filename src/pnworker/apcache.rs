use std::collections::HashMap;
use std::path::{Path, PathBuf};

use crate::lib::env::core::get_pandora_env;
use crate::lib::env::standard::{PNCURL, PNP2P};
use crate::lib::p2p::nyaaise::{nyaaise, TorrentType};
use crate::lib::protocol::core::Protocol;
use crate::pnworker::cache::cache_downloaded_file;
use crate::pnworker::tools::{PNCURL_DIRECT, PNCURL_GSCRAPE, PNCURL_TORRENT, PNP2P_TORRENT};
use crate::pnworker::util::{run_tool, run_torrent_tool, PathValue, ToolResult};

// Download a source into a scratch directory and park every video file in the input cache.
// This is the Witch `apcache` path: no encode, no upload, just a cache fill.
pub async fn download_and_cache(link: &str, file_index: Option<u64>) -> Result<usize, String> {
    let env = get_pandora_env();
    let pncurl = env.get(PNCURL).cloned().unwrap_or_default();
    let pnp2p = env.get(PNP2P).cloned().unwrap_or_default();
    let job_id = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(1);
    let directory = PathBuf::from("DB").join("work").join(format!("pnw-cache-{job_id}"));
    let torrent_dir = directory.join("contents").join("torrent");
    tokio::fs::create_dir_all(&torrent_dir).await.map_err(|e| e.to_string())?;
    tokio::fs::create_dir_all(directory.join("log")).await.ok();
    tokio::fs::create_dir_all(directory.join("work")).await.ok();

    let torrent = nyaaise(link);
    let mut proto = Protocol::new(vec![1]);
    // `denc:short` and `denc:long` are not URLs. `nyaaise` would treat them as torrent links.
    if let Some(seconds) = crate::lib::pnwatcher::denc_seconds(link) {
        let target = torrent_dir.join("input.mkv");
        let result = crate::pnworker::denc::write_dummy_source(&directory, &target, seconds, job_id).await;
        if !matches!(result, ToolResult::Success) {
            cleanup(&directory).await;
            return Err("dummy source failed".to_string());
        }
        cache_downloaded_file(&target, link, None).await?;
        cleanup(&directory).await;
        return Ok(1);
    }
    let result = match &torrent {
        TorrentType::GDrive(url) => {
            let target = torrent_dir.join("input.mkv");
            run_tool(
                &pncurl,
                PNCURL_GSCRAPE,
                &HashMap::from([
                    ("LINK", PathValue::from(url.clone())),
                    ("OPCODE", PathValue::from(target.display().to_string())),
                    ("NEGKEY", PathValue::from("pnw-apcache".to_string())),
                    ("LOGFILE", PathValue::from(directory.join("log").join("gscrape.log").display().to_string())),
                    ("CANCELFILE", PathValue::from(directory.join("CANCEL").display().to_string())),
                    ("PREFIX_STATE", PathValue::from(directory.join("work").join("download.prefix").display().to_string())),
                ]),
                job_id,
                &mut proto,
                |_| None,
            )
            .await
        }
        TorrentType::Direct(url) => {
            let target = torrent_dir.join("input.mkv");
            run_tool(
                &pncurl,
                PNCURL_DIRECT,
                &HashMap::from([
                    ("LINK", PathValue::from(url.clone())),
                    ("OPCODE", PathValue::from(target.display().to_string())),
                    ("NEGKEY", PathValue::from("pnw-apcache".to_string())),
                    ("LOGFILE", PathValue::from(directory.join("log").join("direct.log").display().to_string())),
                    ("CANCELFILE", PathValue::from(directory.join("CANCEL").display().to_string())),
                    ("PREFIX_STATE", PathValue::from(directory.join("work").join("download.prefix").display().to_string())),
                ]),
                job_id,
                &mut proto,
                |_| None,
            )
            .await
        }
        TorrentType::Link(url) => {
            let fetch = directory.join("contents").join("fetch.torrent");
            let fetched = run_tool(
                &pncurl,
                PNCURL_TORRENT,
                &HashMap::from([
                    ("LINK", PathValue::from(url.clone())),
                    ("OPCODE", PathValue::from(fetch.display().to_string())),
                    ("NEGKEY", PathValue::from("pnw-apcache".to_string())),
                    ("LOGFILE", PathValue::from(directory.join("log").join("torrent.log").display().to_string())),
                ]),
                job_id,
                &mut proto,
                |_| None,
            )
            .await;
            if !matches!(fetched, ToolResult::Success) {
                cleanup(&directory).await;
                return Err("could not fetch the torrent file".to_string());
            }
            run_torrent_tool(
                &pnp2p,
                PNP2P_TORRENT,
                &p2p_paths(&directory, &torrent_dir, "nomagnet"),
                job_id,
                &mut proto,
                |_| None,
            )
            .await
        }
        TorrentType::Magnet(url) => {
            let mut paths = p2p_paths(&directory, &torrent_dir, "magnet");
            paths.insert("OPCODE", PathValue::from(url.clone()));
            run_torrent_tool(&pnp2p, PNP2P_TORRENT, &paths, job_id, &mut proto, |_| None).await
        }
    };

    if !matches!(result, ToolResult::Success) {
        cleanup(&directory).await;
        return Err("download failed".to_string());
    }

    let videos = video_files(&torrent_dir).await;
    if videos.is_empty() {
        cleanup(&directory).await;
        return Err("the download produced no video file".to_string());
    }

    let mut cached = 0usize;
    if let Some(index) = file_index {
        let chosen = videos.get(index as usize).or_else(|| videos.first());
        if let Some(path) = chosen {
            cache_downloaded_file(path, link, Some(index)).await?;
            cached += 1;
        }
    } else if videos.len() == 1 {
        cache_downloaded_file(&videos[0], link, None).await?;
        cached += 1;
    } else {
        for (index, path) in videos.iter().enumerate() {
            cache_downloaded_file(path, link, Some(index as u64)).await?;
            cached += 1;
        }
        cache_downloaded_file(&videos[0], link, None).await.ok();
    }
    cleanup(&directory).await;
    Ok(cached)
}

fn p2p_paths(directory: &Path, torrent_dir: &Path, torrent_arg: &str) -> HashMap<&'static str, PathValue> {
    HashMap::from([
        ("OPCODE", PathValue::from(directory.join("contents").join("fetch.torrent").display().to_string())),
        ("TORRENTTYPE", PathValue::from(format!("--{torrent_arg}"))),
        ("NEGKEY", PathValue::from("pnw-apcache".to_string())),
        ("SAVE", PathValue::from(torrent_dir.display().to_string())),
        ("CANCELFILE", PathValue::from(directory.join("CANCEL").display().to_string())),
        ("LOGFILE", PathValue::from(directory.join("log").join("pnp2p.log").display().to_string())),
        ("PREFIX_STATE", PathValue::from(directory.join("work").join("download.prefix").display().to_string())),
    ])
}

async fn video_files(root: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(mut entries) = tokio::fs::read_dir(&dir).await else {
            continue;
        };
        while let Ok(Some(entry)) = entries.next_entry().await {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
                continue;
            }
            let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("").to_ascii_lowercase();
            if name.ends_with(".mkv") || name.ends_with(".mp4") || name.ends_with(".m4v") || name.ends_with(".avi") {
                out.push(path);
            }
        }
    }
    out.sort();
    out
}

async fn cleanup(directory: &Path) {
    tokio::fs::remove_dir_all(directory).await.ok();
}
