use std::path::PathBuf;
use std::time::SystemTime;

use tokio::fs::{create_dir_all, remove_dir_all, write};

use crate::lib::db::core::JobDb;
use crate::lib::p2p::nyaaise::TorrentType;
use crate::lib::torrent::{magnet_info_hash, torrent_info_hash};
use crate::pnworker::core::{Job, Stage};
use crate::pnworker::lifecycle::render;
use crate::pnworker::messages::{MessagePayload, TORRENT_DUPLICATE_WAIT};

const INPUT_CACHE_TTL_SECS: u64 = 30 * 60;

pub(crate) fn past_downloaded(stage: Stage) -> bool {
    matches!(
        stage,
        Stage::Downloaded | Stage::Encoding | Stage::Encoded | Stage::Uploading | Stage::Uploaded
    )
}

pub(crate) fn input_source_keys(job: &Job) -> Vec<String> {
    let mut keys = Vec::new();
    match &job.torrent {
        TorrentType::GDrive(link) => keys.push(format!("gdrive:{}", link)),
        TorrentType::Direct(link) => keys.push(format!("direct:{}", link)),
        TorrentType::Magnet(magnet) => {
            if let Some(hash) = magnet_info_hash(magnet) {
                keys.push(format!("torrent:{}", hash));
            }
            keys.push(format!("magnet:{:x}", md5::compute(magnet.as_bytes())));
        }
        TorrentType::Link(link) => {
            let fetch = job.directory.join("contents").join("fetch.torrent");
            if let Ok(data) = std::fs::read(fetch) {
                if let Some(hash) = torrent_info_hash(&data) {
                    keys.push(format!("torrent:{}", hash));
                }
            }
            if !link.trim().is_empty() {
                keys.push(format!("link:{}", link));
            }
        }
    }
    if keys.is_empty() {
        keys.push(format!("job:{}", job.job_id));
    }
    keys.dedup();
    keys
}

pub(crate) fn input_cache_keys(job: &Job) -> Vec<String> {
    input_source_keys(job)
        .into_iter()
        .map(|source| input_cache_key_for(&source, job.probe_file_index))
        .collect()
}

fn input_cache_key_for(source: &str, file_index: Option<u64>) -> String {
    format!("{:x}", md5::compute(format!("{}|{:?}", source, file_index)))
}

fn input_cache_dir(key: &str) -> PathBuf {
    PathBuf::from("DB").join("cache").join("inputs").join(key)
}

fn input_cache_input(key: &str) -> PathBuf {
    input_cache_dir(key).join("input.mkv")
}

fn input_cache_touch(key: &str) -> PathBuf {
    input_cache_dir(key).join("touch")
}

fn input_cache_meta(key: &str) -> PathBuf {
    input_cache_dir(key).join("meta.json")
}

async fn write_cache_meta(key: &str, job: &Job) {
    let link = job.torrent.get();
    let meta = serde_json::json!({
        "link": link,
        "nyaa": crate::lib::pnwatcher::nyaa_id_from_link(&link),
        "file_index": job.probe_file_index,
        "sources": input_source_keys(job),
    });
    write(input_cache_meta(key), meta.to_string()).await.ok();
}

pub(crate) async fn cleanup_input_cache_startup() {
    cleanup_expired_input_cache().await;
}

pub(crate) async fn cleanup_expired_input_cache() {
    let root = PathBuf::from("DB").join("cache").join("inputs");
    let mut entries = match tokio::fs::read_dir(&root).await {
        Ok(entries) => entries,
        Err(_) => return,
    };
    let now = SystemTime::now();
    while let Ok(Some(entry)) = entries.next_entry().await {
        let touch = entry.path().join("touch");
        let expired = tokio::fs::metadata(&touch)
            .await
            .ok()
            .and_then(|m| m.modified().ok())
            .and_then(|m| now.duration_since(m).ok())
            .map(|d| d.as_secs() > INPUT_CACHE_TTL_SECS)
            .unwrap_or(true);
        if expired {
            remove_dir_all(entry.path()).await.ok();
        }
    }
}

async fn touch_input_cache(key: &str) {
    let dir = input_cache_dir(key);
    create_dir_all(&dir).await.ok();
    write(input_cache_touch(key), b"touch\n").await.ok();
}

pub(crate) async fn cache_encode_input(job: &Job) {
    let source = job
        .directory
        .join("contents")
        .join("torrent")
        .join("input.mkv");
    if !source.exists() {
        return;
    }
    // A magnet or link source has two keys, and the input is gigabytes. It is copied once; every
    // further key gets a hard link to that copy, which costs nothing and is safe because a cached
    // input is never written in place — it is copied out of, and expired by removing its whole
    // directory, which leaves the other names intact. The key directories all sit under
    // `DB/cache/inputs`, so they share a filesystem; where linking fails anyway, it copies.
    let mut cached: Option<PathBuf> = None;
    for key in input_cache_keys(job) {
        let dir = input_cache_dir(&key);
        create_dir_all(&dir).await.ok();
        let target = input_cache_input(&key);
        // A stale entry may be another name for the very file about to be linked or copied from,
        // and copying a file onto itself truncates it. Unlinking first makes both paths safe and
        // leaves anyone still reading the old entry with the inode they opened.
        tokio::fs::remove_file(&target).await.ok();
        let linked = match cached.as_ref() {
            Some(first) => tokio::fs::hard_link(first, &target).await.is_ok(),
            None => false,
        };
        if linked || tokio::fs::copy(&source, &target).await.is_ok() {
            touch_input_cache(&key).await;
            write_cache_meta(&key, job).await;
            cached.get_or_insert(target);
        }
    }
}

pub(crate) async fn use_cached_input(job: &mut Job) -> bool {
    let Some((key, source)) = input_cache_keys(job)
        .into_iter()
        .map(|key| {
            let source = input_cache_input(&key);
            (key, source)
        })
        .find(|(_, source)| source.exists())
    else {
        return false;
    };
    let target_dir = job.directory.join("contents").join("torrent");
    let target = target_dir.join("input.mkv");
    if let Err(e) = create_dir_all(&target_dir).await {
        eprintln!(
            "[Pandora] input cache target setup failed for {}: {}",
            job.job_id, e
        );
        return false;
    }
    match tokio::fs::copy(&source, &target).await {
        Ok(bytes) => {
            crate::pnworker::metrics::cache_hit(job.job_id, bytes);
            touch_input_cache(&key).await;
            job.ready = Stage::Downloaded;
            job.worker = "dwl-cache".to_string();
            true
        }
        Err(e) => {
            eprintln!(
                "[Pandora] input cache copy failed for {}: {}",
                job.job_id, e
            );
            false
        }
    }
}

fn queued_duplicate_source(job: &Job, queue: &[Job]) -> Option<PathBuf> {
    let keys = input_cache_keys(job);
    queue
        .iter()
        .find(|other| {
            // A batch parent downloads many files and never produces an `input.mkv` of its own,
            // so nothing may wait on its directory for one.
            other.forward_parent.is_none()
                && other.batch.is_none()
                && other.job_id != job.job_id
                && input_cache_keys(other)
                    .iter()
                    .any(|key| keys.iter().any(|candidate| candidate == key))
        })
        .map(|other| {
            other
                .duplicate_source
                .clone()
                .unwrap_or_else(|| other.directory.join("contents").join("torrent"))
        })
}

pub(crate) async fn use_cache_or_wait(db: &JobDb, job: &mut Job, queue: &[Job]) -> bool {
    if use_cached_input(job).await {
        let v = serde_json::json!({ "type": "download", "percent": 100, "cached": true });
        db.update_progress(job.job_id, &v.to_string()).await.ok();
        db.update_worker(job.job_id, &job.worker).await.ok();
        render(
            job,
            MessagePayload::Static(crate::pnworker::messages::TORRENT_DONE),
        )
        .await;
        return true;
    }
    if let Some(source) = queued_duplicate_source(job, queue) {
        job.duplicate_source = Some(source.clone());
        job.ready = Stage::Downloading;
        job.worker = "dwl-cache".to_string();
        let v = serde_json::json!({ "type": "download", "waiting": "cache" });
        db.update_progress(job.job_id, &v.to_string()).await.ok();
        db.update_worker(job.job_id, &job.worker).await.ok();
        render(
            job,
            MessagePayload::Progress(TORRENT_DUPLICATE_WAIT, vec![source.display().to_string()]),
        )
        .await;
        return true;
    }
    false
}

pub(crate) fn duplicate_path_to_container(raw: &str) -> PathBuf {
    PathBuf::from(raw.replace('\\', "/"))
}

pub(crate) fn duplicate_input_path(source: &PathBuf) -> PathBuf {
    if source.file_name().and_then(|n| n.to_str()) == Some("input.mkv") {
        source.clone()
    } else {
        source.join("input.mkv")
    }
}

pub(crate) fn duplicate_source_ready(queue: &[Job], source: &PathBuf) -> bool {
    let input = duplicate_input_path(source);
    if !input.exists() {
        return false;
    }
    if let Some(owner) = duplicate_source_owner(queue, source) {
        return matches!(
            owner.ready,
            Stage::Encoded | Stage::Uploading | Stage::Uploaded | Stage::Failed | Stage::Cancelled
        );
    }
    true
}

pub(crate) fn duplicate_source_orphaned(queue: &[Job], source: &PathBuf) -> bool {
    duplicate_source_owner(queue, source).is_none() && !duplicate_input_path(source).exists()
}

pub(crate) fn duplicate_source_owner<'a>(queue: &'a [Job], source: &PathBuf) -> Option<&'a Job> {
    let input = duplicate_input_path(source);
    queue.iter().find(|owner| {
        let owner_torrent_dir = owner.directory.join("contents").join("torrent");
        source.starts_with(&owner_torrent_dir) || input.starts_with(&owner_torrent_dir)
    })
}

pub(crate) fn jobs_share_input(job: &Job, other: &Job) -> bool {
    let keys = input_cache_keys(job);
    input_cache_keys(other)
        .iter()
        .any(|key| keys.iter().any(|candidate| candidate == key))
}

// Drop every cache directory that belongs to this source. Sidecars written at cache time name the
// link and Nyaa id; older entries without a sidecar are matched by recomputing the hash keys for
// the given file index and for an unselected download.
pub async fn drop_cached_inputs(link: &str, nyaa_id: Option<u64>, file_index: Option<u64>) -> usize {
    let root = PathBuf::from("DB").join("cache").join("inputs");
    let mut removed = 0usize;
    let mut keys = Vec::new();
    if !link.trim().is_empty() {
        keys.push(input_cache_key_for(&format!("link:{link}"), file_index));
        keys.push(input_cache_key_for(&format!("link:{link}"), None));
        if let Some(id) = nyaa_id.or_else(|| crate::lib::pnwatcher::nyaa_id_from_link(link)) {
            let download = crate::lib::pnwatcher::nyaa_download_link(id);
            keys.push(input_cache_key_for(&format!("link:{download}"), file_index));
            keys.push(input_cache_key_for(&format!("link:{download}"), None));
        }
    }
    for key in &keys {
        let dir = input_cache_dir(key);
        if dir.exists() && remove_dir_all(&dir).await.is_ok() {
            removed += 1;
        }
    }
    let mut entries = match tokio::fs::read_dir(&root).await {
        Ok(entries) => entries,
        Err(_) => return removed,
    };
    while let Ok(Some(entry)) = entries.next_entry().await {
        let meta_path = entry.path().join("meta.json");
        let Ok(raw) = tokio::fs::read_to_string(&meta_path).await else {
            continue;
        };
        let Ok(meta) = serde_json::from_str::<serde_json::Value>(&raw) else {
            continue;
        };
        let meta_link = meta.get("link").and_then(|v| v.as_str()).unwrap_or("");
        let meta_nyaa = meta.get("nyaa").and_then(|v| v.as_u64());
        let link_match = !link.trim().is_empty() && (meta_link == link || meta_link.contains(link) || link.contains(meta_link));
        let nyaa_match = nyaa_id.is_some() && meta_nyaa == nyaa_id;
        if (link_match || nyaa_match) && remove_dir_all(entry.path()).await.is_ok() {
            removed += 1;
        }
    }
    removed
}

pub async fn cache_downloaded_file(
    source: &std::path::Path,
    link: &str,
    file_index: Option<u64>,
) -> Result<(), String> {
    if !source.exists() {
        return Err("downloaded input is missing".to_string());
    }
    let mut keys = vec![input_cache_key_for(&format!("link:{link}"), file_index)];
    if let Some(id) = crate::lib::pnwatcher::nyaa_id_from_link(link) {
        keys.push(input_cache_key_for(
            &format!("link:{}", crate::lib::pnwatcher::nyaa_download_link(id)),
            file_index,
        ));
    }
    keys.dedup();
    let mut cached: Option<PathBuf> = None;
    for key in keys {
        let dir = input_cache_dir(&key);
        create_dir_all(&dir).await.map_err(|e| e.to_string())?;
        let target = input_cache_input(&key);
        tokio::fs::remove_file(&target).await.ok();
        let linked = match cached.as_ref() {
            Some(first) => tokio::fs::hard_link(first, &target).await.is_ok(),
            None => false,
        };
        if linked || tokio::fs::copy(source, &target).await.is_ok() {
            touch_input_cache(&key).await;
            let meta = serde_json::json!({
                "link": link,
                "nyaa": crate::lib::pnwatcher::nyaa_id_from_link(link),
                "file_index": file_index,
            });
            write(input_cache_meta(&key), meta.to_string()).await.ok();
            cached.get_or_insert(target);
        } else {
            return Err("could not write the input cache".to_string());
        }
    }
    Ok(())
}

pub(crate) fn jobs_share_source(job: &Job, other: &Job) -> bool {
    let keys = input_source_keys(job);
    input_source_keys(other)
        .iter()
        .any(|key| keys.iter().any(|candidate| candidate == key))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lib::p2p::nyaaise::TorrentType;
    use crate::pnworker::core::{Concat, JobType, Preset};
    use crate::pnworker::frontend::Frontend;
    use std::time::{Duration, UNIX_EPOCH};

    fn encode_job(id: u64, directory: PathBuf) -> Job {
        Job {
            author: 1,
            channel_id: 1,
            response_id: 1,
            requested_at: Duration::from_secs(1),
            job_type: JobType::Encode,
            job_id: id,
            preset: Preset::Standard(Concat::NONE),
            torrent: TorrentType::Magnet(
                "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567".to_string(),
            ),
            display_link: None,
            attachment: b"ass".to_vec(),
            server_watermark: None,
            server_logo: None,
            frontend: Frontend::None,
            directory,
            ready: Stage::Downloading,
            probe_job_id: None,
            probe_file_index: None,
            lang: "EN".to_string(),
            server_id: Some(1),
            acix: None,
            gdrive_folder_global: None,
            gdrive_folder_local: None,
            smartcode_drive_name: None,
            worker: "dwl-main".to_string(),
            duplicate_source: None,
            forward_parent: None,
            encode_warnings: Vec::new(),
            warn_long_lines: false,
            encode_dispatched: false,
            encode_dispatch_order: None,
            encode_dispatched_at: None,
            encode_last_frame_at: None,
            encode_dispatch_epoch: 0,
            encode_frame: None,
            encode_total: None,
            encode_fps: None,
            opportunistic_encode: false,
            keep: None,
            keycode: None,
            preview: None,
            caramel: None,
            studio: None,
            batch: None,
            batch_parent: None,
            link_node: None,
            link_attempts: 0,
            probed_at: None,
            link_waiting: false,
            link_wait_reason: None,
            link_avoid_nodes: Vec::new(),
            link_avoid_since: None,
            link_cancelled: false,
            cancel_requested_at: None,
            cancel_escalated: false,
            link_return_output: false,
            link_drive_only: None,
            pick_then: None,
            pick_files: None,
            pick_keep: None,
            pick_answer: None,
        }
    }

    fn scratch_dir() -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system time should be after unix epoch")
            .as_nanos();
        std::env::temp_dir().join(format!(
            "pandora_cache_test_{}_{}",
            std::process::id(),
            nanos
        ))
    }

    #[test]
    fn duplicate_source_orphaned_requires_missing_owner_and_input() {
        let root = scratch_dir();
        let owner_dir = root.join("owner");
        let owner = encode_job(1, owner_dir.clone());
        let source = owner_dir.join("contents").join("torrent");
        std::fs::create_dir_all(&source).expect("create owner source dir");

        assert!(!duplicate_source_orphaned(&[owner.clone()], &source));
        std::fs::write(source.join("input.mkv"), b"video").expect("write owner input");
        assert!(!duplicate_source_orphaned(&[owner], &source));

        let orphan_source = root.join("orphan-source");
        std::fs::create_dir_all(&orphan_source).expect("create orphan source dir");
        std::fs::write(orphan_source.join("input.mkv"), b"video").expect("write orphan input");
        assert!(!duplicate_source_orphaned(&[], &orphan_source));
        std::fs::remove_file(orphan_source.join("input.mkv")).expect("remove orphan input");
        assert!(duplicate_source_orphaned(&[], &orphan_source));

        std::fs::remove_dir_all(root).ok();
    }
}
