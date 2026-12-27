use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

const PREFIXES: &[&str] = &[".pnwatcher ", ".pnw ", "pnw "];
const PROHIBIT_USERS: &str = "DB/config/global/environment/prohibit_users.pandora";
const PROHIBIT_SERVERS: &str = "DB/config/global/environment/prohibit_servers.pandora";
const LIGHTSOUT: &str = "DB/config/global/environment/pnwatcher_lightsout.pandora";

static STARTED_AT: OnceLock<u64> = OnceLock::new();

pub fn mark_started() {
    let _ = STARTED_AT.set(unix_secs());
}

pub fn uptime_secs() -> u64 {
    unix_secs().saturating_sub(*STARTED_AT.get_or_init(unix_secs))
}

fn unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

// Chat commands are recognised only with one of the three prefixes, including the trailing space
// the operator types before the verb. Matching is case-insensitive so `.PNW kill` still lands.
pub fn strip_prefix(content: &str) -> Option<&str> {
    let trimmed = content.trim_start();
    let lower = trimmed.to_ascii_lowercase();
    for prefix in PREFIXES {
        if lower.starts_with(prefix) {
            return Some(trimmed[prefix.len()..].trim());
        }
    }
    None
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Target {
    Job(u64),
    Nyaa(u64),
    Next,
    Last,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Host {
    Drive,
    Byse,
    Voe,
    Lulu,
}

impl Host {
    pub fn skip_name(self) -> &'static str {
        match self {
            Host::Drive => "drive",
            Host::Byse => "byse",
            Host::Voe => "voe",
            Host::Lulu => "lulustream",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Host::Drive => "Drive",
            Host::Byse => "Byse",
            Host::Voe => "Voe",
            Host::Lulu => "LuluStream",
        }
    }
}

// A job `/nx` can still act on. Uploaded, failed, declined, and cancelled rows are finished,
// and an archived row is finished even when its stage was left behind.
pub fn job_open(archived: i64, stage: i64) -> bool {
    archived == 0 && !matches!(stage, 6 | 7 | 8 | 9)
}

// `flags` is oldest-first. `/nx/pq` is the last job: the newest row, or the newest marked
// row when the command can only touch a live job.
pub fn pick_last_index(flags: &[bool], open_only: bool) -> Option<usize> {
    if open_only {
        flags.iter().rposition(|flag| *flag)
    } else if flags.is_empty() {
        None
    } else {
        Some(flags.len() - 1)
    }
}

// `/nx/eq` waits, then takes the earliest job that was not already in the channel. `ids` and
// `eligible` are oldest-first and the same length. A job already present when the command
// arrived stays in `seen` and is passed over.
pub fn pick_arrived(ids: &[i64], seen: &[i64], eligible: &[bool]) -> Option<usize> {
    ids.iter().enumerate().find_map(|(index, id)| {
        let allowed = eligible.get(index).copied().unwrap_or(false);
        if allowed && !seen.contains(id) {
            Some(index)
        } else {
            None
        }
    })
}

const DISCORD_EPOCH_MS: u64 = 1_420_070_400_000;

pub fn snowflake_secs(id: u64) -> i64 {
    (((id >> 22) + DISCORD_EPOCH_MS) / 1000) as i64
}

// A Discord job id is the response message. It is newer than the `/nx/eq` command only when
// that job was sent afterwards, even if a slow channel scan first saw the job beside older ones.
// Other ids are not snowflakes, so they count only when they were absent at the command and
// were requested no earlier than the command, with two seconds of clock slack.
pub fn job_sent_after(
    job_id: i64,
    response_id: i64,
    requested_at: i64,
    command_id: u64,
    command_secs: i64,
    seen: &[i64],
) -> bool {
    if response_id != 0 && job_id == response_id {
        return (job_id as u64) > command_id;
    }
    !seen.contains(&job_id) && requested_at >= command_secs.saturating_sub(2)
}

// Dummy encodes. Short is long enough to see the job move; long is a couple of minutes of the
// same black frame, still cheap to generate and enough to watch an encode through.
pub const DENC_SHORT_SECS: u32 = 10;
pub const DENC_LONG_SECS: u32 = 120;

// A script with a header and no dialogue. The encode pipeline and a server watermark both expect
// an ASS file; this one burns nothing of its own.
pub const DENC_SUBTITLE: &str = "[Script Info]\nScriptType: v4.00+\nPlayResX: 1920\nPlayResY: 1080\n\n[V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\nStyle: Default,Arial,48,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,0,2,10,10,10,1\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DencLength {
    Short,
    Long,
}

impl DencLength {
    pub fn seconds(self) -> u32 {
        match self {
            DencLength::Short => DENC_SHORT_SECS,
            DencLength::Long => DENC_LONG_SECS,
        }
    }

    // Not a URL. The download worker recognises this and writes the black video itself, so a
    // Mini node can run the job without fetching a source that does not exist.
    pub fn source(self) -> &'static str {
        match self {
            DencLength::Short => "denc:short",
            DencLength::Long => "denc:long",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            DencLength::Short => "dummy short 1080p",
            DencLength::Long => "dummy long 1080p",
        }
    }
}

pub fn parse_denc(token: &str) -> Option<DencLength> {
    match token.trim().to_ascii_lowercase().as_str() {
        "/s" | "/short" => Some(DencLength::Short),
        "/l" | "/long" => Some(DencLength::Long),
        _ => None,
    }
}

pub fn denc_seconds(link: &str) -> Option<u32> {
    match link.trim() {
        "denc:short" => Some(DENC_SHORT_SECS),
        "denc:long" => Some(DENC_LONG_SECS),
        _ => None,
    }
}

pub fn parse_target(token: &str) -> Option<Target> {
    let token = token.trim();
    if let Some(id) = token.strip_prefix("@job/") {
        return id.parse().ok().map(Target::Job);
    }
    if let Some(id) = token.strip_prefix("@nyaa/") {
        return id.parse().ok().map(Target::Nyaa);
    }
    match token {
        "/nx/eq" => Some(Target::Next),
        "/nx/pq" => Some(Target::Last),
        _ => None,
    }
}

pub fn parse_host(token: &str) -> Option<Host> {
    let name = token.trim().strip_prefix("/host/")?.to_ascii_lowercase();
    match name.as_str() {
        "dr" | "drive" => Some(Host::Drive),
        "by" | "byse" => Some(Host::Byse),
        "vo" | "voe" => Some(Host::Voe),
        "lu" | "lulu" | "lulustream" => Some(Host::Lulu),
        _ => None,
    }
}

pub fn parse_user_id(token: &str) -> Option<u64> {
    token.trim().strip_prefix("/u/")?.parse().ok()
}

pub fn parse_server_id(token: &str) -> Option<u64> {
    token.trim().strip_prefix("/s/")?.parse().ok()
}

pub fn nyaa_download_link(id: u64) -> String {
    format!("https://nyaa.si/download/{id}.torrent")
}

pub fn nyaa_id_from_link(link: &str) -> Option<u64> {
    let url = reqwest::Url::parse(link.trim()).ok()?;
    let host = url.host_str()?;
    if host != "nyaa.si" && host != "nyaa.land" {
        return None;
    }
    let segments = url
        .path_segments()?
        .filter(|segment| !segment.is_empty())
        .collect::<Vec<_>>();
    let raw = match segments.as_slice() {
        ["download", id] | ["view", id] | ["view", id, "torrent"] => *id,
        _ => return None,
    };
    raw.strip_suffix(".torrent").unwrap_or(raw).parse().ok()
}

pub fn skip_host_path(directory: &Path, host: Host) -> PathBuf {
    directory.join(format!("SKIP_{}", host.skip_name()))
}

pub fn host_cancelled(directory: &Path, host: Host) -> bool {
    directory.join("CANCEL").try_exists().unwrap_or(false)
        || skip_host_path(directory, host).try_exists().unwrap_or(false)
}

pub async fn write_skip_host(directory: &Path, host: Host) -> Result<(), String> {
    tokio::fs::create_dir_all(directory)
        .await
        .map_err(|e| e.to_string())?;
    tokio::fs::write(skip_host_path(directory, host), b"skip\n")
        .await
        .map_err(|e| e.to_string())
}

fn read_ids(path: &str) -> Vec<u64> {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .filter_map(|line| line.trim().parse().ok())
        .collect()
}

fn write_ids(path: &str, ids: &[u64]) -> Result<(), String> {
    if let Some(parent) = Path::new(path).parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let mut body = String::new();
    for id in ids {
        body.push_str(&format!("{id}\n"));
    }
    std::fs::write(path, body).map_err(|e| e.to_string())
}

fn set_id(path: &str, id: u64, present: bool) -> Result<bool, String> {
    let mut ids = read_ids(path);
    let had = ids.contains(&id);
    if present && !had {
        ids.push(id);
        write_ids(path, &ids)?;
        return Ok(true);
    }
    if !present && had {
        ids.retain(|value| *value != id);
        write_ids(path, &ids)?;
        return Ok(true);
    }
    Ok(false)
}

pub fn user_prohibited(user_id: u64) -> bool {
    read_ids(PROHIBIT_USERS).contains(&user_id)
}

pub fn server_prohibited(server_id: u64) -> bool {
    read_ids(PROHIBIT_SERVERS).contains(&server_id)
}

pub fn prohibit_user(user_id: u64) -> Result<bool, String> {
    set_id(PROHIBIT_USERS, user_id, true)
}

pub fn allow_user(user_id: u64) -> Result<bool, String> {
    set_id(PROHIBIT_USERS, user_id, false)
}

pub fn prohibit_server(server_id: u64) -> Result<bool, String> {
    set_id(PROHIBIT_SERVERS, server_id, true)
}

pub fn allow_server(server_id: u64) -> Result<bool, String> {
    set_id(PROHIBIT_SERVERS, server_id, false)
}

pub fn lightsout_enabled(user_id: u64) -> bool {
    read_ids(LIGHTSOUT).contains(&user_id)
}

pub fn toggle_lightsout(user_id: u64) -> Result<bool, String> {
    let enabled = !lightsout_enabled(user_id);
    set_id(LIGHTSOUT, user_id, enabled)?;
    Ok(enabled)
}

pub fn blocked(user_id: u64, server_id: Option<u64>, witch: bool) -> bool {
    if witch {
        return false;
    }
    user_prohibited(user_id) || server_id.is_some_and(server_prohibited)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prefixes_and_targets_parse() {
        assert_eq!(strip_prefix(".pnwatcher kill @job/1"), Some("kill @job/1"));
        assert_eq!(strip_prefix(".pnw h"), Some("h"));
        assert_eq!(strip_prefix("pnw i /b"), Some("i /b"));
        assert_eq!(strip_prefix("PNW lightsout"), Some("lightsout"));
        assert_eq!(strip_prefix("hello pnw h"), None);
        assert_eq!(parse_target("@job/42"), Some(Target::Job(42)));
        assert_eq!(parse_target("@nyaa/99"), Some(Target::Nyaa(99)));
        assert_eq!(parse_target("/nx/eq"), Some(Target::Next));
        assert_eq!(parse_target("/nx/pq"), Some(Target::Last));
        // The last job is the newest. kill and dld keep that to a job that is still open.
        let open = [false, true, true];
        assert_eq!(pick_last_index(&open, true), Some(2));
        assert_eq!(pick_last_index(&open, false), Some(2));
        assert_eq!(pick_last_index(&[false, false], false), Some(1));
        assert_eq!(pick_last_index(&[], true), None);
        // Jobs already in the channel stay behind. The next job is the earliest one that arrived
        // after the wait started.
        let ids = [10, 11, 12];
        assert_eq!(pick_arrived(&ids, &[10], &[true, true, true]), Some(1));
        assert_eq!(pick_arrived(&ids, &[10, 11, 12], &[true, true, true]), None);
        assert_eq!(pick_arrived(&ids, &[10], &[true, false, true]), Some(2));
        let command = (1_767_000_000_000u64 - 1_420_070_400_000u64) << 22;
        let earlier = command - 1;
        let later = command + 1;
        let command_secs = snowflake_secs(command);
        assert!(job_sent_after(later as i64, later as i64, command_secs, command, command_secs, &[]));
        assert!(!job_sent_after(earlier as i64, earlier as i64, command_secs, command, command_secs, &[]));
        // A scan that finished after the job arrived must not hide a newer Discord job.
        assert!(job_sent_after(later as i64, later as i64, command_secs, command, command_secs, &[later as i64]));
        assert!(job_sent_after(99, 0, command_secs, command, command_secs, &[]));
        assert!(!job_sent_after(99, 0, command_secs, command, command_secs, &[99]));
        assert!(job_open(0, 3));
        assert!(!job_open(0, 6));
        assert!(!job_open(1, 3));
        assert_eq!(parse_denc("/s"), Some(DencLength::Short));
        assert_eq!(parse_denc("/short"), Some(DencLength::Short));
        assert_eq!(parse_denc("/L"), Some(DencLength::Long));
        assert_eq!(parse_denc("/long"), Some(DencLength::Long));
        assert_eq!(parse_denc("/nx/eq"), None);
        assert_eq!(denc_seconds("denc:short"), Some(DENC_SHORT_SECS));
        assert_eq!(denc_seconds("denc:long"), Some(DENC_LONG_SECS));
        assert_eq!(denc_seconds("https://example.com/a.mkv"), None);
        assert_eq!(parse_host("/host/dr"), Some(Host::Drive));
        assert_eq!(parse_host("/host/by"), Some(Host::Byse));
        assert_eq!(parse_host("/host/vo"), Some(Host::Voe));
        assert_eq!(parse_host("/host/lu"), Some(Host::Lulu));
        assert_eq!(parse_user_id("/u/7"), Some(7));
        assert_eq!(parse_server_id("/s/8"), Some(8));
        assert_eq!(
            nyaa_id_from_link("https://nyaa.si/download/123.torrent"),
            Some(123)
        );
    }
}
