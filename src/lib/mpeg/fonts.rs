// Harvests the fonts a source video carries as attachments and installs the ones Pandora does not
// already have, permanently, beside the fonts operators install with `/font`.
//
// libass resolves through system fontconfig only: the `ass` filter never sees the attachments of
// the video it is drawing on, because the subtitle is a separate file. A release whose TL kept the
// source's styles (`Roboto Medium`, `Georgia`) was therefore burned in with whatever fontconfig
// substituted — the fonts were sitting in the MKV the whole time. Installing them into the corpus
// rather than handing them to one encode through `fontsdir` means every later episode of the same
// show, every server, and every linked node (which syncs `DB/fontconfig`) has them too.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use serde::Deserialize;

use crate::lib::bin::resolve_runtime_binary;
use crate::libkagami::core::{
    cached_normalized_font_names, collect_font_files, font_file_names, load_font_name_cache,
    normalize_font_name, system_font_roots,
};

// The `DB/fontconfig` bucket harvested fonts land in. Kept apart from `global` and the per-server
// buckets so what an operator chose and what was collected from torrents never mix, and the
// collection can be reviewed or dropped as one folder.
pub const EMBEDDED_BUCKET: &str = "embedded";
const FONT_ROOT: &str = "DB/fontconfig";
const FONT_NAME_INDEX: &str = "DB/cache/font_names.json";
// Real fonts, CJK ones included, fit well under this. Anything larger is not a font worth copying
// into every node's corpus.
const MAX_FONT_BYTES: u64 = 64 * 1024 * 1024;
// How long a planner reading a growing download waits for the container header before going on
// without the source's fonts.
const HEADER_WAIT: Duration = Duration::from_secs(600);
// Bytes past the first video packet that must have arrived before the header counts as complete.
const HEADER_MARGIN: u64 = 1024 * 1024;

#[derive(Debug, Default)]
pub struct Harvest {
    // Font attachments the source carries.
    pub found: usize,
    // Installed by this run, as (file name, the font's own names).
    pub installed: Vec<(String, Vec<String>)>,
    // Byte-identical to a font already harvested.
    pub same_bytes: usize,
    // Every name it answers to is already provided by an installed font.
    pub same_names: usize,
    // Dumped but not a usable font (wrong magic, no names, too large, unreadable).
    pub rejected: usize,
    pub system_dir: Option<PathBuf>,
    pub cache_refreshed: bool,
}

#[derive(Debug, Deserialize)]
struct ProbeStreams {
    #[serde(default)]
    streams: Vec<ProbeStream>,
}

#[derive(Debug, Deserialize)]
struct ProbeStream {
    index: u32,
    #[serde(default)]
    tags: Option<ProbeTags>,
}

#[derive(Debug, Deserialize)]
struct ProbeTags {
    #[serde(default)]
    filename: Option<String>,
    #[serde(default)]
    mimetype: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Attachment {
    index: u32,
    filename: String,
}

// Attachment streams that claim to be fonts. Matroska writers disagree on the mimetype
// (`application/x-truetype-font`, `font/ttf`, `application/vnd.ms-opentype`, …), so either the
// mimetype or the file extension is enough; the bytes are checked properly after the dump.
fn parse_font_attachments(stdout: &[u8]) -> Vec<Attachment> {
    let Ok(parsed) = serde_json::from_slice::<ProbeStreams>(stdout) else {
        return Vec::new();
    };
    parsed
        .streams
        .into_iter()
        .filter_map(|stream| {
            let tags = stream.tags?;
            let filename = tags.filename.unwrap_or_default();
            let mimetype = tags.mimetype.unwrap_or_default().to_ascii_lowercase();
            let by_mime = ["font", "truetype", "opentype", "sfnt"].iter().any(|kind| mimetype.contains(kind));
            if by_mime || font_extension(&filename).is_some() {
                Some(Attachment { index: stream.index, filename })
            } else {
                None
            }
        })
        .collect()
}

fn font_extension(name: &str) -> Option<&'static str> {
    let ext = Path::new(name).extension()?.to_str()?.to_ascii_lowercase();
    match ext.as_str() {
        "ttf" => Some("ttf"),
        "otf" => Some("otf"),
        "ttc" => Some("ttc"),
        "otc" => Some("ttc"),
        _ => None,
    }
}

// The extension a font is stored under, read off its own header rather than the attachment's name,
// which is whatever the release group typed. `None` is not an sfnt font at all.
fn sniff_extension(bytes: &[u8]) -> Option<&'static str> {
    match bytes.get(0..4)? {
        b"OTTO" => Some("otf"),
        b"ttcf" => Some("ttc"),
        [0x00, 0x01, 0x00, 0x00] | b"true" => Some("ttf"),
        _ => None,
    }
}

// A file-name stem an operator can read in a directory listing. Only the hash makes it unique.
fn readable_stem(filename: &str) -> String {
    let stem = Path::new(filename).file_stem().and_then(|stem| stem.to_str()).unwrap_or("");
    let clean: String = stem
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
        .take(48)
        .collect();
    let clean = clean.trim_matches('_').to_string();
    if clean.is_empty() { "font".to_string() } else { clean }
}

// Whether a font would add nothing: every name libass could select it by (family, full name,
// PostScript name, typographic family) already answers to an installed font. One new name is
// enough to keep it — a static `Roboto Medium` is new even where a `Roboto` family is installed,
// because libass matches the requested name, not a family plus a weight.
fn adds_nothing(names: &[String], known: &BTreeSet<String>) -> bool {
    let normalized: Vec<String> = names.iter().map(|name| normalize_font_name(name)).filter(|name| !name.is_empty()).collect();
    !normalized.is_empty() && normalized.iter().all(|name| known.contains(name))
}

fn known_font_names() -> BTreeSet<String> {
    load_font_name_cache(Path::new(FONT_NAME_INDEX));
    let mut files = Vec::new();
    collect_font_files(Path::new(FONT_ROOT), &mut files);
    for root in system_font_roots() {
        collect_font_files(&root, &mut files);
    }
    let mut known = BTreeSet::new();
    for file in files {
        known.extend(cached_normalized_font_names(&file));
    }
    known
}

fn bucket_holds_hash(bucket: &Path, hash: &str) -> bool {
    let Ok(entries) = std::fs::read_dir(bucket) else {
        return false;
    };
    entries.flatten().any(|entry| {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        // `<stem>.<hash>.<ext>`
        name.rsplit('.').nth(1) == Some(hash)
    })
}

// Written beside the target and renamed, so a concurrent harvest of the same font (the planner and
// the foreground encode of one job, or two episodes of one show) never exposes half a file.
fn write_atomically(target: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let parent = target.parent().unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent)?;
    let temporary = parent.join(format!(
        ".{}.{}.part",
        target.file_name().map(|name| name.to_string_lossy().to_string()).unwrap_or_default(),
        std::process::id()
    ));
    std::fs::write(&temporary, bytes)?;
    std::fs::rename(&temporary, target).inspect_err(|_| {
        std::fs::remove_file(&temporary).ok();
    })
}

// The OS font directory the bucket is installed into — the same place `pndc`'s startup installer
// and `/font` copy every bucket, so a restart reinstalls exactly what this wrote.
#[cfg(target_os = "linux")]
fn system_bucket_dir() -> Option<PathBuf> {
    let system = PathBuf::from("/usr/local/share/fonts").join("pandora").join(EMBEDDED_BUCKET);
    if std::fs::create_dir_all(&system).is_ok() {
        return Some(system);
    }
    let base = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".local").join("share")))?;
    let user = base.join("fonts").join("pandora").join(EMBEDDED_BUCKET);
    std::fs::create_dir_all(&user).ok().map(|_| user)
}

#[cfg(not(target_os = "linux"))]
fn system_bucket_dir() -> Option<PathBuf> {
    None
}

fn probe_font_attachments(source: &Path) -> Vec<Attachment> {
    let output = Command::new(resolve_runtime_binary("ffprobe"))
        .args(["-v", "error", "-select_streams", "t", "-show_entries", "stream=index:stream_tags=filename,mimetype", "-of", "json"])
        .arg(source)
        .output()
        .ok();
    match output {
        Some(output) if output.status.success() => parse_font_attachments(&output.stdout),
        _ => Vec::new(),
    }
}

// Dumps each font attachment to a name of our choosing. `-dump_attachment:t ""` would write each
// to the filename tag the release carries, which is attacker-chosen and may climb out of the
// directory, so every stream gets an explicit path instead. ffmpeg exits non-zero here because no
// output file is named; the attachments are written while the input is opened, before that check.
fn dump_attachments(source: &Path, attachments: &[Attachment], staging: &Path) {
    let mut command = Command::new(resolve_runtime_binary("ffmpeg"));
    command.args(["-v", "error", "-nostdin", "-y"]);
    for attachment in attachments {
        command
            .arg(format!("-dump_attachment:{}", attachment.index))
            .arg(staging.join(attachment.index.to_string()));
    }
    command.arg("-i").arg(source);
    command.output().ok();
}

// Extracts, deduplicates and installs the fonts attached to `source`. Never fails the caller: a
// source with no attachments, an ffmpeg that cannot read it, or a read-only font path all end in a
// harvest that installed less, which the log line says.
pub fn harvest_embedded_fonts(source: &Path, log: &mut dyn FnMut(&str)) -> Harvest {
    let mut harvest = Harvest::default();
    let attachments = probe_font_attachments(source);
    harvest.found = attachments.len();
    if attachments.is_empty() {
        return harvest;
    }
    let staging = PathBuf::from("DB").join("cache").join(format!("font-harvest.{}", std::process::id()));
    std::fs::remove_dir_all(&staging).ok();
    if let Err(e) = std::fs::create_dir_all(&staging) {
        log(&format!("embedded fonts: cannot create {}: {e}", staging.display()));
        return harvest;
    }
    dump_attachments(source, &attachments, &staging);

    let bucket = PathBuf::from(FONT_ROOT).join(EMBEDDED_BUCKET);
    let mut known: Option<BTreeSet<String>> = None;
    let mut system_dir: Option<Option<PathBuf>> = None;
    for attachment in &attachments {
        let dumped = staging.join(attachment.index.to_string());
        let size = std::fs::metadata(&dumped).map(|meta| meta.len()).unwrap_or(0);
        if size == 0 || size > MAX_FONT_BYTES {
            harvest.rejected += 1;
            continue;
        }
        let Ok(bytes) = std::fs::read(&dumped) else {
            harvest.rejected += 1;
            continue;
        };
        let Some(ext) = sniff_extension(&bytes) else {
            harvest.rejected += 1;
            continue;
        };
        let names = font_file_names(&dumped).unwrap_or_default();
        if names.is_empty() {
            harvest.rejected += 1;
            continue;
        }
        let hash = format!("{:x}", md5::compute(&bytes));
        if bucket_holds_hash(&bucket, &hash) {
            harvest.same_bytes += 1;
            continue;
        }
        // Built only once something is new by content: most episodes of a show carry exactly the
        // attachments the last one did, and those stop at the hash check above.
        let known = known.get_or_insert_with(known_font_names);
        if adds_nothing(&names, known) {
            harvest.same_names += 1;
            continue;
        }
        let file_name = format!("{}.{}.{}", readable_stem(&attachment.filename), hash, ext);
        if let Err(e) = write_atomically(&bucket.join(&file_name), &bytes) {
            log(&format!("embedded fonts: cannot write {}: {e}", bucket.join(&file_name).display()));
            continue;
        }
        if let Some(dir) = system_dir.get_or_insert_with(system_bucket_dir) {
            if let Err(e) = write_atomically(&dir.join(&file_name), &bytes) {
                log(&format!("embedded fonts: cannot install {} into {}: {e}", file_name, dir.display()));
            }
        }
        // Counted as known straight away, so two attachments of one release that are the same face
        // under different bytes install once.
        known.extend(names.iter().map(|name| normalize_font_name(name)));
        let mut unique: Vec<String> = Vec::new();
        for name in names {
            if !unique.contains(&name) {
                unique.push(name);
            }
        }
        harvest.installed.push((file_name, unique));
    }
    std::fs::remove_dir_all(&staging).ok();

    harvest.system_dir = system_dir.flatten();
    if !harvest.installed.is_empty() {
        if let Some(dir) = &harvest.system_dir {
            // The ffmpeg about to start builds its fontconfig view from the caches; refreshing the
            // one directory that changed is what makes the new faces selectable in that process.
            harvest.cache_refreshed = Command::new("fc-cache")
                .arg("-f")
                .arg(dir)
                .output()
                .map(|out| out.status.success())
                .unwrap_or(false);
        }
    }
    harvest
}

// One line for the tool log, naming what was installed so a substitution in the `fontselect`
// lines that follow can be told apart from a font that was never there.
pub fn describe(harvest: &Harvest) -> String {
    let mut line = format!(
        "embedded fonts: {} attachment(s), {} installed, {} already harvested, {} already provided by name, {} not usable",
        harvest.found,
        harvest.installed.len(),
        harvest.same_bytes,
        harvest.same_names,
        harvest.rejected
    );
    if !harvest.installed.is_empty() {
        match &harvest.system_dir {
            Some(dir) => line.push_str(&format!(
                " -> {} (font cache {})",
                dir.display(),
                if harvest.cache_refreshed { "refreshed" } else { "not refreshed" }
            )),
            None => line.push_str(" -> DB/fontconfig/embedded only (no OS font path on this platform)"),
        }
        for (file, names) in &harvest.installed {
            line.push_str(&format!("\n  + {} [{}]", file, names.join(", ")));
        }
    }
    line
}

// The byte offset of the source's first video packet, if ffprobe can read that far.
fn first_packet_offset(source: &Path) -> Option<u64> {
    let output = Command::new(resolve_runtime_binary("ffprobe"))
        .args(["-v", "error", "-select_streams", "v:0", "-read_intervals", "%+#1", "-show_entries", "packet=pos", "-of", "csv=p=0"])
        .arg(source)
        .output()
        .ok()?;
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .find_map(|line| line.trim().trim_end_matches(',').parse::<u64>().ok())
}

// The source a prefix-state run reads, once enough of it has arrived for its attachments to be
// whole. A planner starts while the torrent is still downloading into a preallocated file, so an
// attachment past the downloaded prefix would read back as zeroes. Matroska writers put the
// attachments ahead of the first cluster, so once the contiguous prefix reaches past the first
// video packet the header — attachments included — is all there. Gives up after `HEADER_WAIT` or
// on cancel, and the encode goes on without the source's fonts rather than waiting on them.
pub fn wait_for_prefix_header(state_path: &Path, cancel_file: Option<&Path>) -> Option<PathBuf> {
    let deadline = Instant::now() + HEADER_WAIT;
    let mut first_packet: Option<u64> = None;
    loop {
        if let Ok(state) = pnx264::prefix::PrefixState::read(state_path) {
            if state.complete {
                return Some(state.source);
            }
            if state.available >= HEADER_MARGIN && state.source.exists() {
                if first_packet.is_none() {
                    first_packet = first_packet_offset(&state.source);
                }
                if first_packet.is_some_and(|offset| state.available >= offset.saturating_add(HEADER_MARGIN)) {
                    return Some(state.source);
                }
            }
        }
        if cancel_file.is_some_and(Path::exists) || Instant::now() >= deadline {
            return None;
        }
        std::thread::sleep(Duration::from_millis(500));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn font_attachments_are_found_by_mimetype_or_extension() {
        let json = br#"{"streams":[
            {"index":3,"tags":{"filename":"Roboto-Medium.ttf","mimetype":"application/x-truetype-font"}},
            {"index":4,"tags":{"filename":"cover.jpg","mimetype":"image/jpeg"}},
            {"index":5,"tags":{"filename":"weird.bin","mimetype":"font/otf"}},
            {"index":6,"tags":{"filename":"CONSOLA.TTF","mimetype":"application/octet-stream"}},
            {"index":7}
        ]}"#;
        let found: Vec<u32> = parse_font_attachments(json).into_iter().map(|a| a.index).collect();
        assert_eq!(found, vec![3, 5, 6]);
    }

    #[test]
    fn the_stored_extension_comes_from_the_bytes() {
        assert_eq!(sniff_extension(&[0, 1, 0, 0, 9]), Some("ttf"));
        assert_eq!(sniff_extension(b"OTTO...."), Some("otf"));
        assert_eq!(sniff_extension(b"ttcf...."), Some("ttc"));
        assert_eq!(sniff_extension(b"<html>"), None);
        assert_eq!(sniff_extension(b"ab"), None);
    }

    #[test]
    fn readable_stems_cannot_leave_the_bucket() {
        assert_eq!(readable_stem("Roboto-Medium.ttf"), "Roboto-Medium");
        assert_eq!(readable_stem("../../etc/passwd"), "passwd");
        assert_eq!(readable_stem("..\\..\\x y.ttf"), "x_y");
        assert_eq!(readable_stem(""), "font");
        assert_eq!(readable_stem("....ttf"), "font");
    }

    #[test]
    fn a_font_with_one_new_name_is_kept() {
        let known: BTreeSet<String> = ["roboto", "arial", "arialmt"].iter().map(|s| s.to_string()).collect();
        assert!(adds_nothing(&["Arial".into(), "ArialMT".into()], &known));
        assert!(!adds_nothing(&["Roboto".into(), "Roboto Medium".into(), "Roboto-Medium".into()], &known));
        assert!(!adds_nothing(&[], &known));
    }

    #[test]
    fn a_harvested_hash_is_recognised_in_the_bucket() {
        let dir = std::env::temp_dir().join(format!("pn-font-bucket-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("Roboto-Medium.0123abcd.ttf"), b"x").unwrap();
        assert!(bucket_holds_hash(&dir, "0123abcd"));
        assert!(!bucket_holds_hash(&dir, "ffff"));
        std::fs::remove_dir_all(&dir).ok();
    }
}
