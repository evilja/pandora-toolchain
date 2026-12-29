use crate::pnworker::core::{Job, JobType, Stage};
use crate::pnworker::probe_pages::probe_page_body;
use serde::{Deserialize, Serialize};
use serenity::all::{Colour, CreateEmbed, CreateEmbedFooter};
use std::collections::{BTreeMap, HashMap};
use std::path::Path;

const EN_LOCALE: &str = include_str!("locales/en.toml");
const TR_LOCALE: &str = include_str!("locales/tr.toml");
const JP_LOCALE: &str = include_str!("locales/jp.toml");
const LEGACY_LOCALE: &str = include_str!("locales/legacy.toml");

pub const QUEUE_TOO_LONG: &str = "QUEUE_TOO_LONG";
pub const QUEUED: &str = "QUEUED";
pub const JOB_SETUP_FAIL: &str = "JOB_SETUP_FAIL";
pub const JOB_CANCELLED: &str = "JOB_CANCELLED";
pub const GITQUERY_BLOCKED: &str = "GITQUERY_BLOCKED";
pub const RESTART_PROGRESS: &str = "RESTART_PROGRESS";

// `/watch`: a channel watching a release feed and writing each episode's `SOURCE.md`.
pub const WATCH_TITLE: &str = "WATCH_TITLE";
pub const WATCH_SETUP_BODY: &str = "WATCH_SETUP_BODY";
pub const WATCH_ROW: &str = "WATCH_ROW";
pub const WATCH_ROW_OUTSIDE: &str = "WATCH_ROW_OUTSIDE";
pub const WATCH_NO_RELEASES: &str = "WATCH_NO_RELEASES";
pub const WATCH_NUMBERING_OFFSET: &str = "WATCH_NUMBERING_OFFSET";
pub const WATCH_NUMBERING_SAME: &str = "WATCH_NUMBERING_SAME";
pub const WATCH_NUMBERING_SEASON: &str = "WATCH_NUMBERING_SEASON";
pub const WATCH_FIELD_NUMBERING: &str = "WATCH_FIELD_NUMBERING";
pub const WATCH_FIELD_LAST_RELEASE: &str = "WATCH_FIELD_LAST_RELEASE";
pub const WATCH_FIELD_LAST_CHECK: &str = "WATCH_FIELD_LAST_CHECK";
pub const WATCH_FIELD_ERROR: &str = "WATCH_FIELD_ERROR";
pub const WATCH_FIELD_WAITING: &str = "WATCH_FIELD_WAITING";
pub const WATCH_NEVER: &str = "WATCH_NEVER";
pub const WATCH_NOT_CONFIRMED: &str = "WATCH_NOT_CONFIRMED";
pub const WATCH_BUTTON_OK: &str = "WATCH_BUTTON_OK";
pub const WATCH_BUTTON_CANCEL: &str = "WATCH_BUTTON_CANCEL";
pub const WATCH_BUTTON_CHECK: &str = "WATCH_BUTTON_CHECK";
pub const WATCH_BUTTON_STOP: &str = "WATCH_BUTTON_STOP";
pub const WATCH_BUTTON_IGNORE: &str = "WATCH_BUTTON_IGNORE";
pub const WATCH_BUTTON_USE: &str = "WATCH_BUTTON_USE";
pub const WATCH_BUTTON_CONTINUES: &str = "WATCH_BUTTON_CONTINUES";
pub const WATCH_BUTTON_RESTARTS: &str = "WATCH_BUTTON_RESTARTS";
pub const WATCH_PICK_FIRST: &str = "WATCH_PICK_FIRST";
pub const WATCH_PICK_EPISODE: &str = "WATCH_PICK_EPISODE";
pub const WATCH_EPISODE_LABEL: &str = "WATCH_EPISODE_LABEL";
pub const WATCH_CONFIRMED: &str = "WATCH_CONFIRMED";
pub const WATCH_CANCELLED: &str = "WATCH_CANCELLED";
pub const WATCH_STOPPED: &str = "WATCH_STOPPED";
pub const WATCH_NONE: &str = "WATCH_NONE";
pub const WATCH_NOT_ALLOWED: &str = "WATCH_NOT_ALLOWED";
pub const WATCH_STALE: &str = "WATCH_STALE";
pub const WATCH_REATTACHED: &str = "WATCH_REATTACHED";
pub const WATCH_FEED_FAILED: &str = "WATCH_FEED_FAILED";
pub const WATCH_CHECK_DONE: &str = "WATCH_CHECK_DONE";
pub const WATCH_SOURCE_SET: &str = "WATCH_SOURCE_SET";
pub const WATCH_SOURCE_SET_SAME: &str = "WATCH_SOURCE_SET_SAME";
pub const WATCH_OUTSIDE: &str = "WATCH_OUTSIDE";
pub const WATCH_NEW_VERSION: &str = "WATCH_NEW_VERSION";
pub const WATCH_IGNORED: &str = "WATCH_IGNORED";
pub const WATCH_WRITE_FAILED: &str = "WATCH_WRITE_FAILED";
pub const WATCH_TYPED_RELEASE: &str = "WATCH_TYPED_RELEASE";
pub const WATCH_OTHER_SHOWS: &str = "WATCH_OTHER_SHOWS";

// `/source` with no episode: a whole pack matched to every episode it holds.
pub const SOURCE_BATCH_TITLE: &str = "SOURCE_BATCH_TITLE";
pub const SOURCE_BATCH_BODY: &str = "SOURCE_BATCH_BODY";
pub const SOURCE_BATCH_NUMBERING_SAME: &str = "SOURCE_BATCH_NUMBERING_SAME";
pub const SOURCE_BATCH_NUMBERING_OFFSET: &str = "SOURCE_BATCH_NUMBERING_OFFSET";
pub const SOURCE_BATCH_ROW: &str = "SOURCE_BATCH_ROW";
pub const SOURCE_BATCH_ROW_REPLACES: &str = "SOURCE_BATCH_ROW_REPLACES";
pub const SOURCE_BATCH_MORE: &str = "SOURCE_BATCH_MORE";
pub const SOURCE_BATCH_NO_EPISODES: &str = "SOURCE_BATCH_NO_EPISODES";
pub const SOURCE_BATCH_NOT_IN_PACK: &str = "SOURCE_BATCH_NOT_IN_PACK";
pub const SOURCE_BATCH_OUTSIDE: &str = "SOURCE_BATCH_OUTSIDE";
pub const SOURCE_BATCH_DUPLICATES: &str = "SOURCE_BATCH_DUPLICATES";
pub const SOURCE_BATCH_UNNUMBERED: &str = "SOURCE_BATCH_UNNUMBERED";
pub const SOURCE_BATCH_WRITE_ALL: &str = "SOURCE_BATCH_WRITE_ALL";
pub const SOURCE_BATCH_WRITE_MISSING: &str = "SOURCE_BATCH_WRITE_MISSING";
pub const SOURCE_BATCH_CANCEL: &str = "SOURCE_BATCH_CANCEL";
pub const SOURCE_BATCH_PICK_FIRST: &str = "SOURCE_BATCH_PICK_FIRST";
pub const SOURCE_BATCH_FIRST_OPTION: &str = "SOURCE_BATCH_FIRST_OPTION";
pub const SOURCE_BATCH_NEEDS_PACK: &str = "SOURCE_BATCH_NEEDS_PACK";
pub const SOURCE_BATCH_ONE_FILE: &str = "SOURCE_BATCH_ONE_FILE";
pub const SOURCE_BATCH_NONE_NUMBERED: &str = "SOURCE_BATCH_NONE_NUMBERED";
pub const SOURCE_BATCH_WRITING: &str = "SOURCE_BATCH_WRITING";
pub const SOURCE_BATCH_DONE: &str = "SOURCE_BATCH_DONE";
pub const SOURCE_BATCH_FAILED: &str = "SOURCE_BATCH_FAILED";
pub const SOURCE_BATCH_CANCELLED: &str = "SOURCE_BATCH_CANCELLED";
pub const SOURCE_BATCH_TIMEOUT: &str = "SOURCE_BATCH_TIMEOUT";
pub const SOURCE_BATCH_EXPIRED: &str = "SOURCE_BATCH_EXPIRED";
pub const SOURCE_BATCH_NOT_YOURS: &str = "SOURCE_BATCH_NOT_YOURS";
// `/build-ffmpeg`: the build runs in the background and edits its own message when it ends.
pub const JOB_PICK_INVALID: &str = "JOB_PICK_INVALID";
pub const JOB_PICK_REQUIRED: &str = "JOB_PICK_REQUIRED";
pub const JOB_PICK_NONE: &str = "JOB_PICK_NONE";
pub const JOB_PICK_DEFAULTED: &str = "JOB_PICK_DEFAULTED";
pub const BUILD_FFMPEG_STARTED: &str = "BUILD_FFMPEG_STARTED";
pub const BUILD_FFMPEG_BUSY: &str = "BUILD_FFMPEG_BUSY";
pub const BUILD_FFMPEG_DONE: &str = "BUILD_FFMPEG_DONE";
pub const BUILD_FFMPEG_FAIL: &str = "BUILD_FFMPEG_FAIL";
pub const BUILD_FFMPEG_PROGRESS: &str = "BUILD_FFMPEG_PROGRESS";
pub const BUILD_FFMPEG_NO_COMPILER_NATIVE: &str = "BUILD_FFMPEG_NO_COMPILER_NATIVE";
pub const BUILD_FFMPEG_NO_COMPILER_SHADOWED: &str = "BUILD_FFMPEG_NO_COMPILER_SHADOWED";
pub const BUILD_FFMPEG_NO_COMPILER: &str = "BUILD_FFMPEG_NO_COMPILER";
pub const CTORRENT_DONE: &str = "CTORRENT_DONE";
pub const CTORRENT_FAIL: &str = "CTORRENT_FAIL";
pub const TORRENT_PROG: &str = "TORRENT_PROG";
pub const TORRENT_PROG_SELECT: &str = "TORRENT_PROG_SELECT";
pub const TORRENT_DONE: &str = "TORRENT_DONE";
pub const TORRENT_FAIL: &str = "TORRENT_FAIL";
pub const TORRENT_DUPLICATE_WAIT: &str = "TORRENT_DUPLICATE_WAIT";
// A shared (forwarded) job whose parent was cancelled: it is released to run on its own.
pub const FORWARD_PARENT_CANCELLED: &str = "FORWARD_PARENT_CANCELLED";
// Internal, like WORKER_ASSIGN: core.rs turns one finished batch file into a child encode job and
// never renders this payload, so it carries no locale entry.
pub const TORRENT_FILE_DONE: &str = "TORRENT_FILE_DONE";
pub const BATCH_PROG: &str = "BATCH_PROG";
pub const BATCH_DONE: &str = "BATCH_DONE";
pub const BATCH_EPISODE: &str = "BATCH_EPISODE";
pub const BATCH_CONFIRM: &str = "BATCH_CONFIRM";
pub const BATCH_CONFIRM_BODY: &str = "BATCH_CONFIRM_BODY";
pub const BATCH_CONFIRM_EXPIRED: &str = "BATCH_CONFIRM_EXPIRED";
pub const BATCH_CANCELLED: &str = "BATCH_CANCELLED";
pub const BATCH_MISMATCH: &str = "BATCH_MISMATCH";
pub const ENCODE_PROG: &str = "ENCODE_PROG";
pub const ENCODE_CONCAT_PROG: &str = "ENCODE_CONCAT_PROG";
// An adopted AOT's video is done and pnmpeg is taking the source audio: `[done, total]` as `m:ss`.
pub const ENCODE_AUDIO_PROG: &str = "ENCODE_AUDIO_PROG";
// ...and then muxing that audio beside the video: `[frame, total]`.
pub const ENCODE_MUX_PROG: &str = "ENCODE_MUX_PROG";
pub const ENCODE_START: &str = "ENCODE_START";
pub const ENCODE_WARNING: &str = "ENCODE_WARNING";
pub const SERVER_EFFECTS_FAIL: &str = "SERVER_EFFECTS_FAIL";
pub const ENCODE_DONE: &str = "ENCODE_DONE";
pub const ENCODE_FAIL: &str = "ENCODE_FAIL";
pub const ENCODE_STALLED: &str = "ENCODE_STALLED";
pub const UPLOAD_PROG: &str = "UPLOAD_PROG";
pub const UPLOAD_DONE: &str = "UPLOAD_DONE";
pub const UPLOAD_FAIL: &str = "UPLOAD_FAIL";
pub const UPLOAD_BACKUP_PROG: &str = "UPLOAD_BACKUP_PROG";
pub const BACKUPALL_PROG: &str = "BACKUPALL_PROG";
pub const KEEP_READY: &str = "KEEP_READY";
pub const KEEP_DONE: &str = "KEEP_DONE";
pub const KEEP_FAIL: &str = "KEEP_FAIL";
pub const KEYCODE_WAIT: &str = "KEYCODE_WAIT";
pub const KEYCODE_FAIL: &str = "KEYCODE_FAIL";
pub const PROBE_FAIL: &str = "PROBE_FAIL";
pub const PROBE_ROW: &str = "PROBE_ROW";
pub const PROBE_PAGE: &str = "PROBE_PAGE";
pub const PROBE_PAGE_EXPIRED: &str = "PROBE_PAGE_EXPIRED";
pub const BATCH_PICK_PROMPT: &str = "BATCH_PICK_PROMPT";
pub const COMMAND_SOURCE_PICK: &str = "COMMAND_SOURCE_PICK";
pub const PICK_PROMPT: &str = "PICK_PROMPT";
pub const PICK_TIMEOUT: &str = "PICK_TIMEOUT";
pub const SUBS_DONE: &str = "SUBS_DONE";
pub const SUBS_NONE: &str = "SUBS_NONE";
pub const SUBS_FAIL: &str = "SUBS_FAIL";
pub const SUBS_ATTACHMENT_MISSING: &str = "SUBS_ATTACHMENT_MISSING";
pub const SUBSMEDIA_PROG: &str = "SUBSMEDIA_PROG";
pub const SUBSMEDIA_DONE: &str = "SUBSMEDIA_DONE";
pub const SUBSMEDIA_FAIL: &str = "SUBSMEDIA_FAIL";
pub const CARAMEL_PROG: &str = "CARAMEL_PROG";
pub const CARAMEL_VERIFY_PROG: &str = "CARAMEL_VERIFY_PROG";
pub const CARAMEL_DONE: &str = "CARAMEL_DONE";
pub const CARAMEL_FAIL: &str = "CARAMEL_FAIL";
pub const CARAMEL_UNKNOWN_PRESET: &str = "CARAMEL_UNKNOWN_PRESET";
pub const CARAMEL_NO_FAST_MODEL: &str = "CARAMEL_NO_FAST_MODEL";
pub const CARAMEL_ENCODE_PROG: &str = "CARAMEL_ENCODE_PROG";
pub const CARAMEL_UPLOAD_PROG: &str = "CARAMEL_UPLOAD_PROG";
pub const PREVIEW_DONE: &str = "PREVIEW_DONE";
pub const PREVIEW_FAIL: &str = "PREVIEW_FAIL";
pub const STUDIO_PREVIEW_DONE: &str = "STUDIO_PREVIEW_DONE";
pub const STUDIO_PREVIEW_FAIL: &str = "STUDIO_PREVIEW_FAIL";
pub const PREVIEW_ATTACHMENT_REJECTED: &str = "PREVIEW_ATTACHMENT_REJECTED";
pub const PREVIEW_ATTACHMENT_MISSING: &str = "PREVIEW_ATTACHMENT_MISSING";
pub const STUDIO_PREVIEW_ATTACHMENT_MISSING: &str = "STUDIO_PREVIEW_ATTACHMENT_MISSING";
pub const EMBED_FOOTER: &str = "EMBED_FOOTER";
pub const PRODUCT_NAME: &str = "Pandora 4 Chiri";
pub const JOB_PROVIDER: &str = "ミシャピー";
pub const FIELD_PROVIDER: &str = "FIELD_PROVIDER";
pub const FIELD_WORKER: &str = "FIELD_WORKER";
pub const FIELD_STATUS: &str = "FIELD_STATUS";
pub const FIELD_PRESET: &str = "FIELD_PRESET";
pub const FIELD_SOURCE: &str = "FIELD_SOURCE";
pub const FIELD_PROGRESS: &str = "FIELD_PROGRESS";
pub const FIELD_WARNINGS: &str = "FIELD_WARNINGS";
pub const FIELD_REPO: &str = "FIELD_REPO";
pub const FIELD_FILE: &str = "FIELD_FILE";
pub const FIELD_COMMIT: &str = "FIELD_COMMIT";
pub const FIELD_RELEASE: &str = "FIELD_RELEASE";
pub const FIELD_FONTS: &str = "FIELD_FONTS";
pub const FIELD_REQUESTED: &str = "FIELD_REQUESTED";
pub const FIELD_EPISODE: &str = "FIELD_EPISODE";
pub const FIELD_PATH: &str = "FIELD_PATH";
pub const FIELD_ANIME: &str = "FIELD_ANIME";
pub const FIELD_CHANNEL: &str = "FIELD_CHANNEL";
pub const FIELD_CREATED: &str = "FIELD_CREATED";
pub const FIELD_GLOBAL: &str = "FIELD_GLOBAL";
pub const FIELD_SERVER: &str = "FIELD_SERVER";
pub const FIELD_TOTAL: &str = "FIELD_TOTAL";
pub const FIELD_FILES: &str = "FIELD_FILES";
pub const FIELD_LOCATION: &str = "FIELD_LOCATION";
pub const FIELD_SLUG: &str = "FIELD_SLUG";
pub const FIELD_KIND: &str = "FIELD_KIND";
pub const FIELD_EPISODES: &str = "FIELD_EPISODES";
pub const FIELD_LANGUAGE: &str = "FIELD_LANGUAGE";
pub const FIELD_GDRIVE: &str = "FIELD_GDRIVE";
pub const FIELD_GDRIVE_ANONYMOUS: &str = "FIELD_GDRIVE_ANONYMOUS";
pub const FIELD_WRAPSTYLE: &str = "FIELD_WRAPSTYLE";
pub const FIELD_ANNOUNCEMENT: &str = "FIELD_ANNOUNCEMENT";
pub const FIELD_CONCAT: &str = "FIELD_CONCAT";
pub const FIELD_OUTRO: &str = "FIELD_OUTRO";
pub const FIELD_LOCAL_GDRIVE: &str = "FIELD_LOCAL_GDRIVE";
pub const FIELD_DRIVE_ONLY: &str = "FIELD_DRIVE_ONLY";
pub const FIELD_HLS: &str = "FIELD_HLS";
pub const FIELD_HLS_NAME: &str = "FIELD_HLS_NAME";
pub const FIELD_CHANNEL_RENAME: &str = "FIELD_CHANNEL_RENAME";
pub const FIELD_ANIMECIX_FANSUB: &str = "FIELD_ANIMECIX_FANSUB";
pub const FIELD_OPENANIME_FANSUB: &str = "FIELD_OPENANIME_FANSUB";
pub const FIELD_ANIZM_FANSUB: &str = "FIELD_ANIZM_FANSUB";
pub const FIELD_OUTPUT: &str = "FIELD_OUTPUT";
pub const LABEL_ETA: &str = "LABEL_ETA";
pub const WARNINGS_MORE: &str = "WARNINGS_MORE";
pub const STAGE_QUEUED: &str = "STAGE_QUEUED";
pub const STAGE_PROBING: &str = "STAGE_PROBING";
pub const STAGE_PROBED: &str = "STAGE_PROBED";
pub const STAGE_DOWNLOADING: &str = "STAGE_DOWNLOADING";
pub const STAGE_DOWNLOADED: &str = "STAGE_DOWNLOADED";
pub const STAGE_ENCODING: &str = "STAGE_ENCODING";
pub const STAGE_ENCODED: &str = "STAGE_ENCODED";
pub const STAGE_UPLOADING: &str = "STAGE_UPLOADING";
pub const STAGE_UPLOADED: &str = "STAGE_UPLOADED";
pub const STAGE_FAILED: &str = "STAGE_FAILED";
pub const STAGE_DECLINED: &str = "STAGE_DECLINED";
pub const STAGE_CANCELLED: &str = "STAGE_CANCELLED";
pub const JOB_TYPE_ENCODE: &str = "JOB_TYPE_ENCODE";
pub const JOB_TYPE_PANCODE: &str = "JOB_TYPE_PANCODE";
pub const JOB_TYPE_PROBE: &str = "JOB_TYPE_PROBE";
pub const JOB_TYPE_BACKUP: &str = "JOB_TYPE_BACKUP";
pub const JOB_TYPE_DISTRIBUTE: &str = "JOB_TYPE_DISTRIBUTE";
pub const JOB_TYPE_BACKUP_ALL: &str = "JOB_TYPE_BACKUP_ALL";
pub const JOB_TYPE_KEYCODE: &str = "JOB_TYPE_KEYCODE";
pub const JOB_TYPE_PREVIEW: &str = "JOB_TYPE_PREVIEW";
pub const JOB_TYPE_STUDIO: &str = "JOB_TYPE_STUDIO";
pub const JOB_TYPE_STUDIO_PREVIEW: &str = "JOB_TYPE_STUDIO_PREVIEW";
pub const JOB_TYPE_BATCH: &str = "JOB_TYPE_BATCH";
pub const JOB_TYPE_SUBS: &str = "JOB_TYPE_SUBS";
pub const JOB_TYPE_SUBS_MEDIA: &str = "JOB_TYPE_SUBS_MEDIA";
pub const JOB_TYPE_CARAMEL: &str = "JOB_TYPE_CARAMEL";
pub const JOB_TYPE_UNKNOWN: &str = "JOB_TYPE_UNKNOWN";
pub const VALUE_NONE: &str = "VALUE_NONE";
pub const VALUE_NOT_AVAILABLE: &str = "VALUE_NOT_AVAILABLE";
pub const VALUE_SET: &str = "VALUE_SET";
pub const VALUE_UNSET: &str = "VALUE_UNSET";
pub const VALUE_ENABLED: &str = "VALUE_ENABLED";
pub const VALUE_DISABLED: &str = "VALUE_DISABLED";
pub const VALUE_MAGNET_HIDDEN: &str = "VALUE_MAGNET_HIDDEN";
pub const SOURCE_PROBE_FILE: &str = "SOURCE_PROBE_FILE";
pub const SOURCE_PROBE: &str = "SOURCE_PROBE";
pub const SOURCE_KEYWORDS: &str = "SOURCE_KEYWORDS";
pub const COMMAND_WORKING: &str = "COMMAND_WORKING";
pub const COMMAND_JOB_COMPLETE: &str = "COMMAND_JOB_COMPLETE";
pub const COMMAND_MERGE_COMPLETE: &str = "COMMAND_MERGE_COMPLETE";
pub const COMMAND_RELEASE_COMPLETE: &str = "COMMAND_RELEASE_COMPLETE";
pub const COMMAND_SOURCE_UPDATED: &str = "COMMAND_SOURCE_UPDATED";
pub const COMMAND_FILE_READY: &str = "COMMAND_FILE_READY";
pub const COMMAND_CHANNEL_DETACHED: &str = "COMMAND_CHANNEL_DETACHED";
pub const COMMAND_REPO_DELETED: &str = "COMMAND_REPO_DELETED";
pub const COMMAND_REPO_ATTACHED: &str = "COMMAND_REPO_ATTACHED";
pub const COMMAND_SERVER_UPDATED: &str = "COMMAND_SERVER_UPDATED";
pub const COMMAND_FONT_CHECK: &str = "COMMAND_FONT_CHECK";
pub const COMMAND_LOGS_READY: &str = "COMMAND_LOGS_READY";
pub const FIELD_MERGE_RELEASE_ONLY: &str = "FIELD_MERGE_RELEASE_ONLY";
pub const COMMAND_UPDATED: &str = "COMMAND_UPDATED";
pub const SIGNATURE_CURRENT: &str = "SIGNATURE_CURRENT";
pub const SIGNATURE_UPDATED: &str = "SIGNATURE_UPDATED";
pub const SIGNATURE_INVALID: &str = "SIGNATURE_INVALID";
pub const SIGNATURE_FAILED: &str = "SIGNATURE_FAILED";
pub const SIGNATURE_DENIED: &str = "SIGNATURE_DENIED";
pub const COMMAND_LIST: &str = "COMMAND_LIST";
pub const COMMAND_REPO_PRESERVED: &str = "COMMAND_REPO_PRESERVED";
pub const LINK_DOWNLOAD: &str = "LINK_DOWNLOAD";
// A leased job that ended without the node's own final payload arriving. `LINK_NODE_FAILED`
// carries the reason the node gave; `LINK_RESULT_LOST` is the successful case, where the job was
// published on the node and only the message saying so was lost — the links are in the logs the
// node shipped, so the job is not re-run and is not reported as a failure.
pub const LINK_NODE_FAILED: &str = "LINK_NODE_FAILED";
pub const LINK_RESULT_LOST: &str = "LINK_RESULT_LOST";
// A coordinator that only orchestrates. `LINK_WAITING` is what a job says while it is held for a
// node — the reason matters, because on this deployment a job that is not moving is not a job that
// is merely behind others in a queue. `LINK_NO_NODE_LEFT` is where such a job ends when every node
// allowed to try it has lost it: there is no local encoder to fall back to, so it fails saying so
// rather than sitting in the queue for good.
pub const LINK_WAITING: &str = "LINK_WAITING";
pub const LINK_NO_NODE_LEFT: &str = "LINK_NO_NODE_LEFT";
pub const CATLOGS_DESCRIPTION: &str = "CATLOGS_DESCRIPTION";
pub const CATLOGS_NO_LOGS: &str = "CATLOGS_NO_LOGS";
pub const CATLOGS_BUILD_FAIL: &str = "CATLOGS_BUILD_FAIL";
pub const CATLOGS_ACTIVE: &str = "CATLOGS_ACTIVE";
pub const CATLOGS_ARCHIVED: &str = "CATLOGS_ARCHIVED";
pub const REFRESHCACHE_HEADER: &str = "REFRESHCACHE_HEADER";
pub const REFRESHCACHE_OK: &str = "REFRESHCACHE_OK";
pub const REFRESHCACHE_FAIL: &str = "REFRESHCACHE_FAIL";
pub const WORKER_ASSIGN: &str = "WORKER_ASSIGN";
pub const QUEUE_POSITION: &str = "QUEUE_POSITION";

pub const DEFAULT_LANGS: &[&str] = &["en", "tr", "jp"];

#[derive(Deserialize, Serialize, Clone, Debug, PartialEq, Eq)]
pub struct MessageEntry {
    pub text: String,
    pub args: usize,
}

// Existing language files keep custom entries. Missing keys are merged in, while values that
// exactly match Pandora's old generated table are upgraded to the new per-language defaults, and so
// are values whose argument count is not the built-in one: the code now sends a different number
// of values than that text was written for (`stale_entry`).
pub fn init_language_files() {
    let legacy = parse_entries(LEGACY_LOCALE).unwrap_or_default();
    for lang in DEFAULT_LANGS {
        let path = format!("DB/config/{}.toml", lang);
        if let Some(parent) = Path::new(&path).parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if !Path::new(&path).exists() {
            let _ = std::fs::write(&path, locale_source(lang));
            continue;
        }

        let content = match std::fs::read_to_string(&path) {
            Ok(content) => content,
            Err(error) => {
                eprintln!("[messages] failed to read {}: {}", path, error);
                continue;
            }
        };
        let mut entries = match parse_entries(&content) {
            Some(entries) => entries,
            None => {
                eprintln!("[messages] refusing to update invalid language file {}", path);
                continue;
            }
        };
        let defaults = parse_entries(locale_source(lang)).unwrap_or_default();
        let mut changed = false;
        for (id, default) in defaults {
            match entries.get(&id) {
                None => {
                    entries.insert(id, default);
                    changed = true;
                }
                Some(existing) if (legacy.get(&id) == Some(existing) || stale_entry(existing, &default) || superseded_github_url_invalid(lang, &id, existing)) && existing != &default => {
                    entries.insert(id, default);
                    changed = true;
                }
                _ => {}
            }
        }
        if changed {
            match toml::to_string_pretty(&entries) {
                Ok(content) => {
                    if let Err(error) = std::fs::write(&path, content) {
                        eprintln!("[messages] failed to update {}: {}", path, error);
                    }
                }
                Err(error) => eprintln!("[messages] failed to serialize {}: {}", path, error),
            }
        }
    }
}

pub fn get_message(id: &str, lang: &str) -> String {
    lookup(id, lang).map(|(text, _)| text).unwrap_or_default()
}

// A message id that arrived as text — a Pandora Mini node reporting the payload its own workers
// produced — turned back into the `&'static str` that `MessagePayload` carries, so the coordinator
// can render and persist a remote job through exactly the same path as a local one. Ids are
// checked against the built-in locale table rather than a hand-kept list: an id is acceptable
// precisely when it has a translation, which is already enforced across every locale by test, and
// the table's own keys live for the process, so nothing is leaked or allocated to hand one back.
// An unknown id is `None` rather than a default, because rendering the wrong message for a remote
// job is worse than rendering none.
pub fn intern_message_id(id: &str) -> Option<&'static str> {
    builtin_cache()
        .get(DEFAULT_LANGS[0])?
        .get_key_value(id)
        .map(|(key, _)| key.as_str())
}

pub fn get_arg_count(id: &str, lang: &str) -> Option<usize> {
    lookup(id, lang).map(|(_, args)| args)
}

pub fn format_message(id: &str, lang: &str, args: &[String]) -> String {
    substitute(&get_message(id, lang), args)
}

struct LangTable {
    mtime: Option<std::time::SystemTime>,
    entries: BTreeMap<String, MessageEntry>,
}

fn lang_cache() -> &'static std::sync::Mutex<HashMap<String, LangTable>> {
    static CACHE: std::sync::OnceLock<std::sync::Mutex<HashMap<String, LangTable>>> =
        std::sync::OnceLock::new();
    CACHE.get_or_init(|| std::sync::Mutex::new(HashMap::new()))
}

fn builtin_cache() -> &'static HashMap<String, BTreeMap<String, MessageEntry>> {
    static CACHE: std::sync::OnceLock<HashMap<String, BTreeMap<String, MessageEntry>>> =
        std::sync::OnceLock::new();
    CACHE.get_or_init(|| {
        DEFAULT_LANGS
            .iter()
            .map(|lang| {
                (
                    (*lang).to_string(),
                    parse_entries(locale_source(lang)).unwrap_or_default(),
                )
            })
            .collect()
    })
}

fn parse_entries(content: &str) -> Option<BTreeMap<String, MessageEntry>> {
    toml::from_str(content).ok()
}

// The GitHub-only wording was seeded into runtime locale files. A server still on
// Forgejo needs the dual-host error, and that text is not in the legacy table.
fn superseded_github_url_invalid(lang: &str, id: &str, existing: &MessageEntry) -> bool {
    if id != CONFIG_GITHUB_URL_INVALID || existing.args != 0 {
        return false;
    }
    let previous = match lang {
        "en" => "Enter a GitHub organization URL, such as https://github.com/MyTeam.",
        "tr" => "https://github.com/MyTeam gibi bir GitHub organizasyon adresi girin.",
        "jp" => "https://github.com/MyTeam のようなGitHub組織URLを入力してください。",
        _ => return false,
    };
    existing.text == previous
}

fn normalized_lang(lang: &str) -> String {
    let lang = lang.to_ascii_lowercase();
    if DEFAULT_LANGS.contains(&lang.as_str()) {
        lang
    } else {
        "en".to_string()
    }
}

fn locale_source(lang: &str) -> &'static str {
    match lang.to_ascii_lowercase().as_str() {
        "tr" => TR_LOCALE,
        "jp" => JP_LOCALE,
        _ => EN_LOCALE,
    }
}

fn lookup(id: &str, lang: &str) -> Option<(String, usize)> {
    let lang = normalized_lang(lang);
    let path = format!("DB/config/{}.toml", lang);
    let mtime = std::fs::metadata(&path).and_then(|m| m.modified()).ok();

    let mut cache = lang_cache().lock().unwrap();
    let needs_reload = match cache.get(&lang) {
        Some(table) => table.mtime != mtime,
        None => true,
    };
    if needs_reload {
        let entries = std::fs::read_to_string(&path)
            .ok()
            .and_then(|content| parse_entries(&content))
            .unwrap_or_default();
        cache.insert(lang.clone(), LangTable { mtime, entries });
    }
    let builtin = builtin_cache().get(&lang).and_then(|entries| entries.get(id));
    if let Some(entry) = cache.get(&lang).and_then(|table| table.entries.get(id)) {
        if !builtin.is_some_and(|builtin| stale_entry(entry, builtin)) {
            return Some((entry.text.clone(), entry.args));
        }
    }
    drop(cache);

    builtin.map(|entry| (entry.text.clone(), entry.args))
}

// A file's entry written for another argument count than the code sends now: a translation from
// before the message gained or lost values, which would print without them (a progress message
// left with no `{}` slots shows none of its numbers). The built-in text is used instead until the
// translation is redone with the new count.
fn stale_entry(entry: &MessageEntry, builtin: &MessageEntry) -> bool {
    entry.args != builtin.args
}

#[derive(Clone, Debug)]
pub enum MessagePayload {
    Static(&'static str),
    Progress(&'static str, Vec<String>),
}

pub fn format_payload(payload: &MessagePayload, lang: &str) -> String {
    match payload {
        MessagePayload::Static(id) => get_message(id, lang),
        MessagePayload::Progress(id, args) => {
            if *id == UPLOAD_DONE {
                return format_completed_upload(args, lang);
            }
            if let Some(expected) = get_arg_count(id, lang) {
                if args.len() < expected {
                    eprintln!(
                        "[messages] arg count mismatch for {}: expected at least {}, got {}",
                        id,
                        expected,
                        args.len()
                    );
                }
            }
            if *id == UPLOAD_PROG {
                let shown = args.iter().map(|arg| display_link(arg)).collect::<Vec<_>>();
                return format_message(id, lang, &shown);
            }
            format_message(id, lang, args)
        }
    }
}

fn format_completed_upload(args: &[String], lang: &str) -> String {
    let links = args
        .iter()
        .take(5)
        .map(|value| value.trim())
        .filter(|value| value.starts_with("http://") || value.starts_with("https://"))
        .map(display_link)
        .collect::<Vec<_>>()
        .join("\n");
    if links.is_empty() {
        get_message(UPLOAD_FAIL, lang)
    } else {
        links
    }
}

// The link a person is shown for an uploaded file. Byse, LuluStream and Voe are stored as their
// embed URLs (`https://voe.sx/e/<code>`) because that is what AnimeciX, OpenAnime and Anizm put in
// their iframe players, and the publishers read the stored value — so it stays as it is, and only
// what Discord, `/smartlist` and the web console show drops the `/e/`. Any `https://<host>/e/<code>`
// qualifies, because Byse's player domain rotates; nothing else Pandora hands out (Drive, HLS)
// has that shape, and anything else is returned unchanged.
pub fn display_link(link: &str) -> String {
    let trimmed = link.trim();
    for scheme in ["https://", "http://"] {
        let Some(rest) = trimmed.strip_prefix(scheme) else {
            continue;
        };
        let Some((host, path)) = rest.split_once('/') else {
            break;
        };
        let Some(code) = path.strip_prefix("e/") else {
            break;
        };
        if !host.is_empty() && !code.is_empty() && code.chars().all(|c| c.is_ascii_alphanumeric()) {
            return format!("{}{}/{}", scheme, host, code);
        }
        break;
    }
    link.to_string()
}

fn substitute(template: &str, args: &[String]) -> String {
    let mut result = template.to_string();
    for arg in args {
        if let Some(pos) = result.find("{}") {
            result.replace_range(pos..pos + 2, arg);
        }
    }
    result
}

// Job embeds use the stage as the single status label. The details area contains only metrics,
// links, warnings, and actionable context, so it does not repeat “encoding” or similar text.
pub fn create_job_embed(job: &Job, payload: &MessagePayload) -> CreateEmbed {
    let lang = &job.lang;
    let mut details = job_details(job, payload);
    if let Some(eta) = active_encode_eta_text(payload) {
        if !details.is_empty() {
            details.push('\n');
        }
        details.push_str(&format!("{} `{}`", get_message(LABEL_ETA, lang), eta));
    }

    let colour = stage_colour(job.ready);
    // An encode listing its source first is still the encode its requester asked for.
    let title = get_job_type_text(job.pick_then.unwrap_or(job.job_type), lang);
    let footer = PRODUCT_NAME;
    let mut embed = CreateEmbed::new()
        .title(title)
        .colour(colour)
        .field(
            get_message(FIELD_STATUS, lang),
            format!("{} {}", stage_icon(job.ready), get_stage_text(job.ready, lang)),
            true,
        )
        .field(
            get_message(FIELD_PROVIDER, lang),
            JOB_PROVIDER,
            true,
        )
        .field(
            get_message(FIELD_WORKER, lang),
            format!("`{}`", job.worker),
            true,
        )
        .field(
            get_message(FIELD_SOURCE, lang),
            truncate_embed_value(&job_source(job, lang)),
            false,
        );

    // The batch's own message carries the episode count and, when Pandora serves a public page,
    // the link that holds every child encode's output.
    if let Some(batch) = job.batch.as_ref() {
        embed = embed.field(
            get_message(FIELD_EPISODES, lang),
            format!("`{}`", batch.total()),
            true,
        );
        if let Some(url) = crate::pnworker::batch::batch_output_url(&batch.token) {
            embed = embed.field(get_message(FIELD_OUTPUT, lang), url, false);
        }
    }
    let visible_warnings = job
        .encode_warnings
        .iter()
        .filter(|warning| job.warn_long_lines || !is_character_limit_warning(warning))
        .cloned()
        .collect::<Vec<_>>();
    if !visible_warnings.is_empty() {
        embed = embed.field(
            get_message(FIELD_WARNINGS, lang),
            warnings_field(&visible_warnings, lang),
            false,
        );
    }
    if !details.is_empty() {
        embed = embed.field(
            get_message(FIELD_PROGRESS, lang),
            truncate_embed_value(&details),
            false,
        );
    }
    if asks_for_a_file(job, payload) {
        embed = embed.description(get_message(PICK_PROMPT, lang));
    }
    embed
        .footer(CreateEmbedFooter::new(footer))
        .timestamp(serenity::model::Timestamp::now())
}

// Whether this render is the file list of an encode that has to be told which file it is for. A
// list of one is not a question — the job carries on by itself a moment later — so it is shown
// without the prompt rather than asking for an answer nobody will get to give.
fn asks_for_a_file(job: &Job, payload: &MessagePayload) -> bool {
    let MessagePayload::Progress(id, args) = payload else {
        return false;
    };
    job.pick_then.is_some()
        && *id == PROBE_ROW
        && args.first().map(|list| list.lines().count()).unwrap_or(0) > 1
}

fn job_details(job: &Job, payload: &MessagePayload) -> String {
    if matches!(
        payload,
        MessagePayload::Static(id)
            if matches!(*id, QUEUED | JOB_CANCELLED | TORRENT_DONE | ENCODE_START | ENCODE_DONE)
    ) {
        return String::new();
    }
    if let MessagePayload::Progress(id, args) = payload {
        if *id == PROBE_ROW {
            return probe_page_body(args.first().map(String::as_str).unwrap_or(""), 1, &job.lang);
        }
    }
    let details = format_payload(payload, &job.lang).trim().to_string();
    if !matches!(payload, MessagePayload::Progress(id, _) if *id == ENCODE_PROG) {
        return details;
    }
    let stage = get_stage_text(job.ready, &job.lang);
    strip_redundant_encode_line(&details, &stage)
}

fn strip_redundant_encode_line(details: &str, stage: &str) -> String {
    let mut lines = details.lines();
    let Some(first) = lines.next() else {
        return details.to_string();
    };
    let stage = stage.to_ascii_lowercase();
    let first_lower = first.to_ascii_lowercase();
    let repeats_stage = !stage.trim().is_empty() && first_lower.contains(stage.trim());
    let narration_only = !first.chars().any(|character| character.is_ascii_digit());
    if repeats_stage || narration_only {
        lines.collect::<Vec<_>>().join("\n").trim().to_string()
    } else {
        details.to_string()
    }
}

fn stage_colour(stage: Stage) -> Colour {
    match stage {
        Stage::Queued => Colour::LIGHT_GREY,
        Stage::Probing | Stage::Downloading => Colour::BLUE,
        Stage::Probed | Stage::Downloaded => Colour::DARK_BLUE,
        Stage::Encoding => Colour::ORANGE,
        Stage::Encoded => Colour::DARK_ORANGE,
        Stage::Uploading => Colour::PURPLE,
        Stage::Uploaded => Colour::DARK_GREEN,
        Stage::Failed => Colour::RED,
        Stage::Declined => Colour::DARK_TEAL,
        Stage::Cancelled => Colour::DARK_GREY,
    }
}

fn stage_icon(stage: Stage) -> &'static str {
    match stage {
        Stage::Queued => "🕓",
        Stage::Probing => "🔎",
        Stage::Probed => "📋",
        Stage::Downloading => "⬇️",
        Stage::Downloaded => "📥",
        Stage::Encoding => "⚙️",
        Stage::Encoded => "🎞️",
        Stage::Uploading => "⬆️",
        Stage::Uploaded => "✅",
        Stage::Failed => "❌",
        Stage::Declined => "⛔",
        Stage::Cancelled => "🛑",
    }
}

fn job_source(job: &Job, lang: &str) -> String {
    if let Some(request) = &job.keycode {
        let keywords = request
            .keywords
            .iter()
            .map(|keyword| format!("`{}`", keyword))
            .collect::<Vec<_>>()
            .join(", ");
        return format_message(SOURCE_KEYWORDS, lang, &[keywords]);
    }
    if let Some(display) = job.display_link.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        return crate::lib::p2p::nyaaise::display_source_link(display);
    }
    if job.probe_job_id.is_some() {
        return match job.probe_file_index {
            Some(index) => format_message(
                SOURCE_PROBE_FILE,
                lang,
                &[index.to_string()],
            ),
            None => format_message(SOURCE_PROBE, lang, &[]),
        };
    }

    let source = match &job.torrent {
        crate::lib::p2p::nyaaise::TorrentType::Magnet(_) => {
            get_message(VALUE_MAGNET_HIDDEN, lang)
        }
        crate::lib::p2p::nyaaise::TorrentType::Link(link)
        | crate::lib::p2p::nyaaise::TorrentType::GDrive(link)
        | crate::lib::p2p::nyaaise::TorrentType::Direct(link) => {
            crate::lib::p2p::nyaaise::display_source_link(link)
        }
    };
    if source.trim().is_empty() {
        get_message(VALUE_NOT_AVAILABLE, lang)
    } else {
        source
    }
}

fn truncate_embed_value(value: &str) -> String {
    const LIMIT: usize = 1024;
    if value.chars().count() <= LIMIT {
        return value.to_string();
    }
    value.chars().take(LIMIT - 1).collect::<String>() + "…"
}

// pnass reports a long visible subtitle line as `<event>: <text>` and collapses consecutive
// repeats into `<count> more similar warnings`. Keep the distinct leftover-`#` diagnostic visible
// for every WrapStyle; it is not a line-length warning even though it also starts with an event
// number.
pub fn is_character_limit_warning(warning: &str) -> bool {
    let warning = warning.trim();
    if let Some(count) = warning.strip_suffix(" more similar warnings") {
        return !count.is_empty() && count.chars().all(|character| character.is_ascii_digit());
    }
    let Some((event, detail)) = warning.split_once(": ") else {
        return false;
    };
    !event.is_empty()
        && event.chars().all(|character| character.is_ascii_digit())
        && !detail.starts_with("leftover # character:")
}

fn active_encode_eta_text(payload: &MessagePayload) -> Option<String> {
    let MessagePayload::Progress(id, args) = payload else {
        return None;
    };
    let (frame, total, fps) = if *id == ENCODE_PROG {
        (args.get(1)?, args.get(2)?, args.get(3)?)
    } else if *id == ENCODE_CONCAT_PROG {
        (args.first()?, args.get(1)?, args.get(2)?)
    } else {
        return None;
    };
    let frame = frame.parse::<u64>().ok()?;
    let total = total.parse::<u64>().ok()?;
    let fps = fps.parse::<f64>().ok()?;
    if fps <= 0.0 || total <= frame {
        return None;
    }
    Some(format_eta(((total - frame) as f64 / fps).ceil() as u64))
}

fn format_eta(secs: u64) -> String {
    let mins = secs.saturating_add(59) / 60;
    if mins < 60 {
        return format!("{}m", mins);
    }
    format!("{}h {:02}m", mins / 60, mins % 60)
}

fn warnings_field(warnings: &[String], lang: &str) -> String {
    let mut out = String::new();
    let mut hidden = 0usize;
    for warning in warnings {
        let next = if out.is_empty() {
            format!("• {}", warning)
        } else {
            format!("\n• {}", warning)
        };
        if out.len() + next.len() > 980 {
            hidden += 1;
        } else {
            out.push_str(&next);
        }
    }
    if hidden > 0 {
        let tail = format_message(WARNINGS_MORE, lang, &[hidden.to_string()]);
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(&tail);
    }
    if out.is_empty() {
        get_message(VALUE_NONE, lang)
    } else {
        out
    }
}

pub fn get_job_type_text(job_type: JobType, lang: &str) -> String {
    let id = match job_type {
        JobType::Encode => JOB_TYPE_ENCODE,
        JobType::Pancode => JOB_TYPE_PANCODE,
        JobType::Probe => JOB_TYPE_PROBE,
        JobType::Backup => JOB_TYPE_BACKUP,
        JobType::Distribute => JOB_TYPE_DISTRIBUTE,
        JobType::BackupAll => JOB_TYPE_BACKUP_ALL,
        JobType::Keycode => JOB_TYPE_KEYCODE,
        JobType::Preview => JOB_TYPE_PREVIEW,
        JobType::Studio => JOB_TYPE_STUDIO,
        JobType::StudioPreview => JOB_TYPE_STUDIO_PREVIEW,
        JobType::Batch => JOB_TYPE_BATCH,
        JobType::Subs => JOB_TYPE_SUBS,
        JobType::SubsMedia => JOB_TYPE_SUBS_MEDIA,
        JobType::Caramel => JOB_TYPE_CARAMEL,
        _ => JOB_TYPE_UNKNOWN,
    };
    get_message(id, lang)
}

pub fn get_stage_text(stage: Stage, lang: &str) -> String {
    let id = match stage {
        Stage::Queued => STAGE_QUEUED,
        Stage::Probing => STAGE_PROBING,
        Stage::Probed => STAGE_PROBED,
        Stage::Downloading => STAGE_DOWNLOADING,
        Stage::Downloaded => STAGE_DOWNLOADED,
        Stage::Encoding => STAGE_ENCODING,
        Stage::Encoded => STAGE_ENCODED,
        Stage::Uploading => STAGE_UPLOADING,
        Stage::Uploaded => STAGE_UPLOADED,
        Stage::Failed => STAGE_FAILED,
        Stage::Declined => STAGE_DECLINED,
        Stage::Cancelled => STAGE_CANCELLED,
    };
    get_message(id, lang)
}


pub const TUTORIAL_PREVIOUS: &str = "TUTORIAL_PREVIOUS";
pub const TUTORIAL_NEXT: &str = "TUTORIAL_NEXT";

pub const TUTORIAL_1_INTRO_TITLE: &str = "TUTORIAL_1_INTRO_TITLE";

pub const TUTORIAL_1_INTRO_BODY: &str = "TUTORIAL_1_INTRO_BODY";

pub const TUTORIAL_1_ENCODE_TITLE: &str = "TUTORIAL_1_ENCODE_TITLE";

pub const TUTORIAL_1_ENCODE_BODY: &str = "TUTORIAL_1_ENCODE_BODY";





pub const TUTORIAL_ADMIN_START_TITLE: &str = "TUTORIAL_ADMIN_START_TITLE";
pub const TUTORIAL_ADMIN_START_BODY: &str = "TUTORIAL_ADMIN_START_BODY";
pub const TUTORIAL_ADMIN_DELIVERY_TITLE: &str = "TUTORIAL_ADMIN_DELIVERY_TITLE";
pub const TUTORIAL_ADMIN_DELIVERY_BODY: &str = "TUTORIAL_ADMIN_DELIVERY_BODY";
pub const TUTORIAL_ADMIN_MEDIA_TITLE: &str = "TUTORIAL_ADMIN_MEDIA_TITLE";
pub const TUTORIAL_ADMIN_MEDIA_BODY: &str = "TUTORIAL_ADMIN_MEDIA_BODY";
pub const TUTORIAL_ADMIN_AUTH_TITLE: &str = "TUTORIAL_ADMIN_AUTH_TITLE";
pub const TUTORIAL_ADMIN_AUTH_BODY: &str = "TUTORIAL_ADMIN_AUTH_BODY";
pub const TUTORIAL_ADMIN_EXTRAS_TITLE: &str = "TUTORIAL_ADMIN_EXTRAS_TITLE";
pub const TUTORIAL_ADMIN_EXTRAS_BODY: &str = "TUTORIAL_ADMIN_EXTRAS_BODY";
pub const CONFIG_MEDIA_FORBIDDEN: &str = "CONFIG_MEDIA_FORBIDDEN";
pub const CONFIG_ENTER: &str = "CONFIG_ENTER";
pub const CONFIG_SKIP: &str = "CONFIG_SKIP";
pub const CONFIG_FINISH: &str = "CONFIG_FINISH";
pub const CONFIG_SKIP_HELP: &str = "CONFIG_SKIP_HELP";
pub const CONFIG_OCCUPIED: &str = "CONFIG_OCCUPIED";
pub const CONFIG_EXPIRED: &str = "CONFIG_EXPIRED";
pub const CONFIG_SAVE_FAILED: &str = "CONFIG_SAVE_FAILED";
pub const CONFIG_INVALID: &str = "CONFIG_INVALID";
pub const CONFIG_DELIVERY_INVALID: &str = "CONFIG_DELIVERY_INVALID";
pub const CONFIG_LOGO_MISSING: &str = "CONFIG_LOGO_MISSING";
pub const CONFIG_MEDIA_INVALID: &str = "CONFIG_MEDIA_INVALID";
pub const CONFIG_PROCESSING: &str = "CONFIG_PROCESSING";
pub const CONFIG_DONE: &str = "CONFIG_DONE";
pub const CONFIG_INIT_READY: &str = "CONFIG_INIT_READY";
pub const CONFIG_BASICS_TITLE: &str = "CONFIG_BASICS_TITLE";
pub const CONFIG_BASICS_BODY: &str = "CONFIG_BASICS_BODY";
pub const CONFIG_DELIVERY_TITLE: &str = "CONFIG_DELIVERY_TITLE";
pub const CONFIG_DELIVERY_BODY: &str = "CONFIG_DELIVERY_BODY";
pub const CONFIG_ENCODE_TITLE: &str = "CONFIG_ENCODE_TITLE";
pub const CONFIG_ENCODE_BODY: &str = "CONFIG_ENCODE_BODY";
pub const CONFIG_CHANNEL_TITLE: &str = "CONFIG_CHANNEL_TITLE";
pub const CONFIG_CHANNEL_BODY: &str = "CONFIG_CHANNEL_BODY";
pub const CONFIG_FANSUB_TITLE: &str = "CONFIG_FANSUB_TITLE";
pub const CONFIG_FANSUB_BODY: &str = "CONFIG_FANSUB_BODY";
pub const CONFIG_INTRO_TITLE: &str = "CONFIG_INTRO_TITLE";
pub const CONFIG_INTRO_BODY: &str = "CONFIG_INTRO_BODY";
pub const CONFIG_OUTRO_TITLE: &str = "CONFIG_OUTRO_TITLE";
pub const CONFIG_OUTRO_BODY: &str = "CONFIG_OUTRO_BODY";
pub const CONFIG_WATERMARK_TITLE: &str = "CONFIG_WATERMARK_TITLE";
pub const CONFIG_WATERMARK_BODY: &str = "CONFIG_WATERMARK_BODY";
pub const CONFIG_LOGO_TITLE: &str = "CONFIG_LOGO_TITLE";
pub const CONFIG_LOGO_BODY: &str = "CONFIG_LOGO_BODY";
pub const CONFIG_PLACEMENT_TITLE: &str = "CONFIG_PLACEMENT_TITLE";
pub const CONFIG_PLACEMENT_BODY: &str = "CONFIG_PLACEMENT_BODY";

// The pack pages, under new keys for the reason the GitHub ones are: a runtime locale file keeps
// whatever text it already holds for a key, and the old pages taught `/encode pan`.
pub const TUTORIAL_1_PACK_TITLE: &str = "TUTORIAL_1_PACK_TITLE";
pub const TUTORIAL_1_PACK_BODY: &str = "TUTORIAL_1_PACK_BODY";
pub const TUTORIAL_1_TEAMWORK_TITLE: &str = "TUTORIAL_1_TEAMWORK_TITLE";
pub const TUTORIAL_1_TEAMWORK_BODY: &str = "TUTORIAL_1_TEAMWORK_BODY";
pub const TUTORIAL_1_RECALL_TITLE: &str = "TUTORIAL_1_RECALL_TITLE";
pub const TUTORIAL_1_RECALL_BODY: &str = "TUTORIAL_1_RECALL_BODY";
pub const TUTORIAL_ADMIN_GITHUB_INIT_BODY: &str = "TUTORIAL_ADMIN_GITHUB_INIT_BODY";
pub const CONFIG_GITHUB_BODY: &str = "CONFIG_GITHUB_BODY";
pub const FIELD_GITHUB_TOKEN: &str = "FIELD_GITHUB_TOKEN";
pub const CONFIG_GITHUB_URL_INVALID: &str = "CONFIG_GITHUB_URL_INVALID";
pub const TUTORIAL_ADMIN_GITHUB_INIT_TITLE: &str = "TUTORIAL_ADMIN_GITHUB_INIT_TITLE";
pub const TUTORIAL_ADMIN_GITHUB_EDIT_TITLE: &str = "TUTORIAL_ADMIN_GITHUB_EDIT_TITLE";
pub const TUTORIAL_ADMIN_GITHUB_EDIT_BODY: &str = "TUTORIAL_ADMIN_GITHUB_EDIT_BODY";
pub const CONFIG_GITHUB_TITLE: &str = "CONFIG_GITHUB_TITLE";
pub const CONFIG_GITHUB_MISSING: &str = "CONFIG_GITHUB_MISSING";
pub const PNW_HELP: &str = "PNW_HELP";
pub const PNW_UNKNOWN: &str = "PNW_UNKNOWN";
pub const PNW_BAD_TARGET: &str = "PNW_BAD_TARGET";
pub const PNW_CACHE_DROPPED: &str = "PNW_CACHE_DROPPED";
pub const PNW_CACHE_NONE: &str = "PNW_CACHE_NONE";
pub const PNW_CACHE_STARTED: &str = "PNW_CACHE_STARTED";
pub const PNW_CACHE_DONE: &str = "PNW_CACHE_DONE";
pub const PNW_CACHE_FAIL: &str = "PNW_CACHE_FAIL";
pub const PNW_KILLED: &str = "PNW_KILLED";
pub const PNW_KILL_FAIL: &str = "PNW_KILL_FAIL";
pub const PNW_BENCHMARK: &str = "PNW_BENCHMARK";
pub const PNW_BENCHMARK_NEED_REPLY: &str = "PNW_BENCHMARK_NEED_REPLY";
pub const PNW_HOST_BAD: &str = "PNW_HOST_BAD";
pub const PNW_HOST_SKIPPED: &str = "PNW_HOST_SKIPPED";
pub const PNW_HOST_FAIL: &str = "PNW_HOST_FAIL";
pub const PNW_BAD_SUBJECT: &str = "PNW_BAD_SUBJECT";
pub const PNW_PROHIBITED_USER: &str = "PNW_PROHIBITED_USER";
pub const PNW_ALLOWED_USER: &str = "PNW_ALLOWED_USER";
pub const PNW_PROHIBITED_SERVER: &str = "PNW_PROHIBITED_SERVER";
pub const PNW_ALLOWED_SERVER: &str = "PNW_ALLOWED_SERVER";
pub const PNW_STORE_FAIL: &str = "PNW_STORE_FAIL";
pub const PNW_COLLECT_MISSING: &str = "PNW_COLLECT_MISSING";
pub const PNW_BAD_SERVER: &str = "PNW_BAD_SERVER";
pub const PNW_LEFT: &str = "PNW_LEFT";
pub const PNW_LEAVE_FAIL: &str = "PNW_LEAVE_FAIL";
pub const PNW_BAD_INFO: &str = "PNW_BAD_INFO";
pub const PNW_INFO_USER: &str = "PNW_INFO_USER";
pub const PNW_INFO_SERVER: &str = "PNW_INFO_SERVER";
pub const PNW_INFO_BOT: &str = "PNW_INFO_BOT";
pub const PNW_LIGHTS_ON: &str = "PNW_LIGHTS_ON";
pub const PNW_LIGHTS_OFF: &str = "PNW_LIGHTS_OFF";
pub const PNW_BLOCKED: &str = "PNW_BLOCKED";
pub const PNW_NO_JOB: &str = "PNW_NO_JOB";
pub const PNW_NO_CHANNEL_JOB: &str = "PNW_NO_CHANNEL_JOB";
pub const PNW_WAITING: &str = "PNW_WAITING";
pub const PNW_DENC_BAD: &str = "PNW_DENC_BAD";
pub const PNW_DENC_FAIL: &str = "PNW_DENC_FAIL";

#[cfg(test)]
mod tests {
    use super::*;

    // Stored and published links keep the embed path; only what people are shown drops it.
    #[test]
    fn display_link_drops_the_embed_path_only() {
        assert_eq!(display_link("https://voe.sx/e/abc123"), "https://voe.sx/abc123");
        assert_eq!(display_link("https://luluvdo.com/e/yzip3nvuot20"), "https://luluvdo.com/yzip3nvuot20");
        assert_eq!(display_link("https://moved.example/e/abc"), "https://moved.example/abc");
        for unchanged in [
            "https://drive.google.com/file/d/abc/view",
            "https://lumiere.example/hls/a_b_1080p.m3u8",
            "https://voe.sx/abc123",
            "https://voe.sx/e/",
            "https://voe.sx/e/abc/extra",
            "Voe Bekleniyor",
        ] {
            assert_eq!(display_link(unchanged), unchanged);
        }
        let shown = format_payload(
            &MessagePayload::Progress(UPLOAD_DONE, vec![
                "https://drive.google.com/file/d/abc/view".into(),
                "https://byse.sx/e/byse".into(),
                "https://luluvdo.com/e/lulu".into(),
                "https://voe.sx/e/voe".into(),
                String::new(),
            ]),
            "en",
        );
        assert_eq!(shown, "https://drive.google.com/file/d/abc/view\nhttps://byse.sx/byse\nhttps://luluvdo.com/lulu\nhttps://voe.sx/voe");
    }
    use crate::lib::p2p::nyaaise::TorrentType;
    use crate::pnworker::core::{Concat, Preset};
    use crate::pnworker::frontend::Frontend;
    use std::path::PathBuf;
    use std::time::Duration;

    fn test_job(job_type: JobType, source: &str) -> Job {
        Job {
            author: 1,
            channel_id: 2,
            response_id: 3,
            requested_at: Duration::from_secs(1),
            job_type,
            job_id: 4,
            preset: Preset::Standard(Concat::intro_only(Some("intro".to_string()))),
            torrent: TorrentType::Link(source.to_string()),
            display_link: None,
            attachment: Vec::new(),
            server_watermark: None,
            server_logo: None,
            frontend: Frontend::None,
            directory: PathBuf::from("DB/work/4"),
            ready: Stage::Queued,
            probe_job_id: None,
            probe_file_index: None,
            lang: "en".to_string(),
            server_id: Some(5),
            acix: None,
            gdrive_folder_global: None,
            gdrive_folder_local: None,
            smartcode_drive_name: None,
            worker: "que-main".to_string(),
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

    #[test]
    fn built_in_locales_have_matching_keys_and_arg_counts() {
        let en = parse_entries(EN_LOCALE).unwrap();
        let tr = parse_entries(TR_LOCALE).unwrap();
        let jp = parse_entries(JP_LOCALE).unwrap();
        assert_eq!(en.keys().collect::<Vec<_>>(), tr.keys().collect::<Vec<_>>());
        assert_eq!(en.keys().collect::<Vec<_>>(), jp.keys().collect::<Vec<_>>());
        for (id, entry) in en {
            assert_eq!(Some(entry.args), tr.get(&id).map(|value| value.args), "{}", id);
            assert_eq!(Some(entry.args), jp.get(&id).map(|value| value.args), "{}", id);
        }
        for locale in [EN_LOCALE, TR_LOCALE, JP_LOCALE] {
            let footer = &parse_entries(locale).unwrap()[EMBED_FOOTER];
            assert_eq!(footer.text, PRODUCT_NAME);
            assert_eq!(footer.args, 0);
        }
    }

    #[test]
    fn tutorial_translations_fit_discord_embeds() {
        for locale in [EN_LOCALE, TR_LOCALE, JP_LOCALE] {
            let entries = parse_entries(locale).unwrap();
            for section in ["INTRO", "ENCODE", "PACK", "TEAMWORK", "RECALL"] {
                let mut total = 0;
                for (suffix, limit) in [("TITLE", 256), ("BODY", 4096)] {
                    let entry = &entries[&format!("TUTORIAL_1_{section}_{suffix}")];
                    let length = entry.text.encode_utf16().count();
                    assert!(length > 0 && length <= limit);
                    assert_eq!(entry.args, 0);
                    total += length;
                }
                assert!(total + 16 <= 6000, "tutorial page exceeds Discord's embed limit");
            }
        }
    }

    fn embed_json(job: &Job, payload: &MessagePayload) -> serde_json::Value {
        serde_json::to_value(create_job_embed(job, payload)).unwrap()
    }

    #[test]
    fn an_encode_listing_a_pack_asks_for_an_index_under_its_own_title() {
        let mut job = test_job(JobType::Probe, "https://nyaa.si/view/1");
        job.pick_then = Some(JobType::Encode);
        job.ready = Stage::Probed;
        let pack = MessagePayload::Progress(
            PROBE_ROW,
            vec!["`0` — E01\n`1` — E02".to_string(), "[]".to_string()],
        );
        let embed = embed_json(&job, &pack);
        assert_eq!(embed["title"], get_job_type_text(JobType::Encode, "en"));
        assert_eq!(embed["description"], get_message(PICK_PROMPT, "en"));

        // One video is not a question; the job carries on by itself.
        let single = MessagePayload::Progress(
            PROBE_ROW,
            vec!["`0` — E01".to_string(), "[]".to_string()],
        );
        assert!(embed_json(&job, &single).get("description").is_none());

        // A bare probe — the API's, or a command's own listing — is a lookup and asks nothing.
        job.pick_then = None;
        let embed = embed_json(&job, &pack);
        assert_eq!(embed["title"], get_job_type_text(JobType::Probe, "en"));
        assert!(embed.get("description").is_none());
    }

    #[test]
    fn job_types_have_distinct_localized_titles() {
        assert_ne!(get_job_type_text(JobType::Encode, "en"), get_job_type_text(JobType::Probe, "en"));
        assert_ne!(get_job_type_text(JobType::Backup, "tr"), get_job_type_text(JobType::Preview, "tr"));
        assert_ne!(get_job_type_text(JobType::Studio, "jp"), get_job_type_text(JobType::StudioPreview, "jp"));
        for lang in ["en", "tr", "jp"] {
            let title = get_job_type_text(JobType::Distribute, lang);
            assert_ne!(title, get_job_type_text(JobType::Backup, lang));
            assert_ne!(title, get_message(JOB_TYPE_UNKNOWN, lang));
        }
    }

    #[test]
    fn empty_status_payloads_do_not_create_details_text() {
        assert!(format_payload(&MessagePayload::Static(ENCODE_START), "en").is_empty());
        assert!(format_payload(&MessagePayload::Static(TORRENT_DONE), "tr").is_empty());
        assert!(format_payload(&MessagePayload::Static(ENCODE_DONE), "jp").is_empty());
    }

    #[test]
    fn completed_upload_only_renders_successful_links() {
        let payload = MessagePayload::Progress(
            UPLOAD_DONE,
            vec![
                "https://drive.example/file".to_string(),
                "Byse Başarısız".to_string(),
                "https://lulu.example/e/file".to_string(),
                "Voe Başarısız".to_string(),
                String::new(),
            ],
        );
        assert_eq!(
            format_payload(&payload, "en"),
            "https://drive.example/file\nhttps://lulu.example/file",
        );
    }

    #[test]
    fn completed_upload_without_links_renders_upload_failure() {
        let payload = MessagePayload::Progress(
            UPLOAD_DONE,
            vec!["Google Başarısız".to_string(), "Voe Başarısız".to_string()],
        );
        assert_eq!(format_payload(&payload, "en"), get_message(UPLOAD_FAIL, "en"));
    }

    #[test]
    fn job_embed_uses_real_type_view_link_and_no_preset() {
        let job = test_job(JobType::Probe, "https://nyaa.si/download/123.torrent");
        let embed = serde_json::to_value(create_job_embed(
            &job,
            &MessagePayload::Static(QUEUED),
        ))
        .unwrap();
        assert_eq!(
            embed.get("title").and_then(|value| value.as_str()),
            Some(get_job_type_text(JobType::Probe, "en").as_str())
        );
        let fields = embed.get("fields").and_then(|value| value.as_array()).unwrap();
        assert!(!fields.iter().any(|field| {
            field.get("name").and_then(|value| value.as_str())
                == Some(get_message(FIELD_PRESET, "en").as_str())
        }));
        let source = fields
            .iter()
            .find(|field| {
                field.get("name").and_then(|value| value.as_str())
                    == Some(get_message(FIELD_SOURCE, "en").as_str())
            })
            .and_then(|field| field.get("value"))
            .and_then(|value| value.as_str());
        assert_eq!(source, Some("https://nyaa.si/view/123"));
        assert!(!fields.iter().any(|field| {
            field.get("name").and_then(|value| value.as_str())
                == Some(get_message(FIELD_PROGRESS, "en").as_str())
        }));
        let provider = fields
            .iter()
            .find(|field| {
                field.get("name").and_then(|value| value.as_str())
                    == Some(get_message(FIELD_PROVIDER, "en").as_str())
            })
            .and_then(|field| field.get("value"))
            .and_then(|value| value.as_str());
        assert_eq!(provider, Some(JOB_PROVIDER));
        assert!(!fields.iter().any(|field| {
            field.get("value").and_then(|value| value.as_str()) == Some("`4`")
        }));
    }

    #[test]
    fn character_limit_warnings_only_render_for_wrap_style_two() {
        let mut job = test_job(JobType::Encode, "https://example.com/video.mp4");
        job.encode_warnings = vec![
            "12: this subtitle line is deliberately longer than fifty characters".to_string(),
            "13: leftover # character: visible # marker".to_string(),
        ];
        let payload = MessagePayload::Static(ENCODE_DONE);

        let hidden = embed_json(&job, &payload);
        let hidden_warnings = hidden["fields"]
            .as_array()
            .unwrap()
            .iter()
            .find(|field| field["name"] == get_message(FIELD_WARNINGS, "en"))
            .unwrap()["value"]
            .as_str()
            .unwrap();
        assert!(!hidden_warnings.contains("deliberately longer"));
        assert!(hidden_warnings.contains("leftover # character"));

        job.warn_long_lines = true;
        let shown = embed_json(&job, &payload);
        let shown_warnings = shown["fields"]
            .as_array()
            .unwrap()
            .iter()
            .find(|field| field["name"] == get_message(FIELD_WARNINGS, "en"))
            .unwrap()["value"]
            .as_str()
            .unwrap();
        assert!(shown_warnings.contains("deliberately longer"));
        assert!(shown_warnings.contains("leftover # character"));
    }

    // A translation saved before CARAMEL_PROG gained its numbers has no slots for them: it is stale
    // and the built-in text stands in, while one redone for the same count is kept.
    #[test]
    fn a_translation_for_another_argument_count_is_stale() {
        let builtin = builtin_cache().get("tr").and_then(|entries| entries.get(CARAMEL_PROG)).expect("a built-in CARAMEL_PROG");
        let old = MessageEntry { text: "Caramel Analizi kaynağı örnekliyor…".to_string(), args: 0 };
        assert!(stale_entry(&old, builtin));
        let custom = MessageEntry { text: "özel {} {} {} {} {} {} {}".to_string(), args: builtin.args };
        assert!(!stale_entry(&custom, builtin));
    }

    #[test]
    fn job_embed_never_has_a_blank_source() {
        let job = test_job(JobType::Backup, "");
        let embed = serde_json::to_value(create_job_embed(
            &job,
            &MessagePayload::Static(QUEUED),
        ))
        .unwrap();
        let source = embed
            .get("fields")
            .and_then(|value| value.as_array())
            .unwrap()
            .iter()
            .find(|field| {
                field.get("name").and_then(|value| value.as_str())
                    == Some(get_message(FIELD_SOURCE, "en").as_str())
            })
            .and_then(|field| field.get("value"))
            .and_then(|value| value.as_str())
            .unwrap();
        assert!(!source.trim().is_empty());
    }

    #[test]
    fn legacy_encode_narration_is_removed_but_metrics_are_kept() {
        assert_eq!(
            strip_redundant_encode_line(
                "Dosya encode ediliyor.\nAşama: 1/2\nİşlenen kare: 40/100",
                "Encode ediliyor",
            ),
            "Aşama: 1/2\nİşlenen kare: 40/100"
        );
        assert_eq!(
            strip_redundant_encode_line(
                "Pass `1/2`\nFrames `40 / 100` • `20 FPS`",
                "Encoding",
            ),
            "Pass `1/2`\nFrames `40 / 100` • `20 FPS`"
        );
    }
}
