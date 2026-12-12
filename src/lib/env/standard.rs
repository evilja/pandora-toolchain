// Q: gdrive_client_id, gdrive_client_secret, gdrive_refresh_token, gdrive_token_url, discord_token, gdrive_upload_url, pnmpeg, pnp2p, pncurl, gdrive_parent_id, doodstream, uqload, lulu, voesx, abyss, pnass
//

pub const ENV_PATH: &str = "DB/config/global/environment/env.pandora";

pub const ENV_SEP: &str = "|pntools|";

pub const CLIENT_ID: &str = "gdrive_client_id";
pub const CLIENT_SECRET: &str = "gdrive_client_secret";
pub const REFRESH_TOKEN: &str = "gdrive_refresh_token";
pub const TOKEN_URL: &str = "gdrive_token_url";
pub const TOKEN: &str = "discord_token";
pub const UPLOAD_URL: &str = "gdrive_upload_url";
pub const PNMPEG: &str = "pnmpeg";
pub const PNP2P: &str = "pnp2p";
pub const PNCURL: &str = "pncurl";
pub const PARENTID: &str = "gdrive_parent_id";
pub const DOODSTREAM: &str = "doodstream";
pub const UQLOAD: &str = "uqload";
pub const LULU: &str = "lulu";
pub const VOESX: &str = "voesx";
pub const ABYSS: &str = "abyss";
pub const PNASS: &str = "pnass";
pub const ANISUB: &str = "anisub";
pub const ANIMECIX: &str = "animecix";
pub const ANIMECIX_EMAIL: &str = "animecix_email";
pub const ANIMECIX_PASSWORD: &str = "animecix_password";
pub const OPENANIME_EMAIL: &str = "openanime_email";
pub const OPENANIME_PASSWORD: &str = "openanime_password";
pub const OPENANIME_USER_AGENT: &str = "openanime_user_agent";
pub const ANIZM_EMAIL: &str = "anizm_email";
pub const ANIZM_PASSWORD: &str = "anizm_password";
pub const AKIRA_API: &str = "akira_api";
pub const AKIRA_TOKEN: &str = "akira_token";
pub const AKIRA_INDEX: &str = "akira_index";

pub const LUMIERE_BROKER_URL: &str = "lumiere_broker_url";
pub const LUMIERE_BROKER_TOKEN: &str = "lumiere_broker_token";
pub const LUMIERE_PUBLIC_URL: &str = "lumiere_public_url";
pub const LUMIERE_TRANSFER_TTL_SECS: &str = "lumiere_transfer_ttl_secs";
pub const LUMIERE_POLL_INTERVAL_SECS: &str = "lumiere_poll_interval_secs";
pub const LUMIERE_LOG_VERBOSE: &str = "lumiere_log_verbose";
pub const LUMIERE_REMOTE_STALL_SECS: &str = "lumiere_remote_stall_secs";

pub const API_PORT: &str = "api_port";
pub const API_HOST: &str = "api_host";
pub const API_AUTHOR_ID: &str = "api_author_id";
pub const API_PUBLIC_URL: &str = "api_public_url";
pub const API_RATE_LIMIT: &str = "api_rate_limit";
pub const API_RATE_WINDOW_SECS: &str = "api_rate_window_secs";
pub const API_TOKENS_PATH: &str = "DB/config/global/environment/api.pandora";
// Console accounts and their open sessions. A token is a secret somebody pastes; an account is a
// person, and the two are kept in separate files because they have different lifetimes — revoking
// the token an account was enrolled from must not take the account with it.
pub const ACCOUNTS_PATH: &str = "DB/config/global/environment/accounts.json";
pub const SESSIONS_PATH: &str = "DB/config/global/environment/sessions.json";
pub const FLAVOR_PATH: &str = "DB/config/global/environment/flavor.pandora";

// Where ffmpeg comes from when `DB/bin` has none. Absent or anything but `native`: the portable
// download `lib::bin` has always done. `native`: `scripts/build-ffmpeg.sh` (embedded in the
// binary) compiles ffmpeg, x264, x265 and libass on this machine with `-march=native`, so the
// result uses every instruction the CPU has rather than the x86-64 baseline a portable build is
// held to. The build takes a while and a startup that needs it waits for it; `pndc --build-ffmpeg`
// and `/build-ffmpeg` run the same build on demand, and a downloaded pair already in `DB/bin` is
// replaced when this is set, since the setting is the request for that.
pub const FFMPEG_BUILD: &str = "ffmpeg_build";

// Caramel's research worker (`pnworker::research`): what a machine with an empty queue does for the
// CRF model. Off unless `caramel_research` is `on`; then idle time goes to measuring scenes of
// sources in `DB/caramel/sources/` and of past jobs' cached inputs, and to retraining the model
// after every `caramel_research_retrain` new scenes (default 200). `caramel_research_feed` names an
// RSS feed to find more sources on — without it nothing is ever downloaded for this.
// `caramel_research_scenes` is how many scenes one source gives (default 40) and
// `caramel_research_preset` the preset whose encoder settings are measured (default `standard`).
pub const CARAMEL_RESEARCH: &str = "caramel_research";
pub const CARAMEL_RESEARCH_FEED: &str = "caramel_research_feed";
pub const CARAMEL_RESEARCH_SCENES: &str = "caramel_research_scenes";
pub const CARAMEL_RESEARCH_RETRAIN: &str = "caramel_research_retrain";
pub const CARAMEL_RESEARCH_PRESET: &str = "caramel_research_preset";
// `caramel_research_crfs`, when set, is the fixed CRFs every scene is encoded at (`11,15,19,23,27,31`)
// instead of the lab searching each scene's curve.
pub const CARAMEL_RESEARCH_CRFS: &str = "caramel_research_crfs";

// Encoder presets as editable files. A name with no file here falls back to the built-in table, so
// an untouched deployment encodes exactly as it did before presets became configurable and an
// operator opts one preset at a time out of the binary.
pub const PRESETS_DIR: &str = "DB/config/global/presets";

// Pandora Mini link. `PANDORA_MODE` set to `mini` runs the node side (equivalently `pndc --mini`):
// the worker runtime and a link client, no Discord. Everything else is coordinator-side, and a
// coordinator with no registered nodes behaves exactly as it did before the link existed.
//
// Set to `orchestrator` (equivalently `pndc --orchestrator`) it runs the coordinator side and
// nothing else: the Discord client, the API and the queue, downloading no video and running no
// encoder. Every job a node can take is held for one; everything that would fetch or encode a
// release here is refused at submission. The two values are opposites — a node takes work, an
// orchestrator only hands it out — and `pndc` refuses to start with both. Orchestrator mode
// implies `LINK_ENABLED`, because a machine with no local pipeline and no offload runs nothing.
pub const PANDORA_MODE: &str = "pandora_mode";
pub const LINK_COORDINATOR_URL: &str = "link_coordinator_url";
pub const LINK_NODE_TOKEN: &str = "link_node_token";
pub const LINK_NODE_NAME: &str = "link_node_name";
pub const LINK_MAX_JOBS: &str = "link_max_jobs";
pub const LINK_ENABLED: &str = "link_enabled";
pub const LINK_ONLY_NODE: &str = "link_only_node";
pub const LINK_LEASE_TIMEOUT_SECS: &str = "link_lease_timeout_secs";
pub const LINK_ALLOW_BUILD_MISMATCH: &str = "link_allow_build_mismatch";
pub const LINK_NODES_PATH: &str = "DB/config/global/environment/link_nodes.json";
// A node keeps itself on the coordinator's revision by itself. `LINK_AUTO_UPDATE` is the opt-out
// for a machine whose checkout is managed by hand.
pub const LINK_AUTO_UPDATE: &str = "link_auto_update";
pub const LINK_UPDATE_MODE: &str = "link_update_mode";

// Node boot profiles: the ordered HTTP requests that start a machine which is not running yet, and
// the bindings that say which profile belongs to which node identity. A profile is a file an
// operator edits; there is no command that writes one, and no command that boots a node by hand —
// unmet queued demand is the only trigger.
//
// Profiles are private deployment configuration in the same sense the token file is: they carry
// provider credentials, either literally or by reference into `LINK_BOOT_SECRETS_PATH`.
pub const LINK_BOOT_PROFILES_DIR: &str = "DB/config/global/boot-profiles";
pub const LINK_BOOT_BINDINGS_PATH: &str = "DB/config/global/environment/link_boot_bindings.json";
pub const LINK_BOOT_SECRETS_PATH: &str = "DB/config/global/environment/boot-secrets.toml";
// Attempts in flight and the cooldowns they left behind. Persisted because an attempt that was
// interrupted between sending a provider request and hearing the answer is exactly the state that
// must not be retried blind on the next start.
pub const LINK_BOOT_ATTEMPTS_PATH: &str = "DB/config/global/environment/link_boot_attempts.json";
// Off by default: a deployment that has never written a profile must not gain an outbound request
// path because it upgraded.
pub const LINK_BOOT_ENABLED: &str = "link_boot_enabled";
// How many boots may be in flight across the cluster at once.
pub const LINK_BOOT_MAX_CONCURRENT: &str = "link_boot_max_concurrent";

// The release a machine is running: a counter bumped by every gitsync that moved HEAD, and the
// commit it was bumped for. Nodes compare their copy against the coordinator's and pull the
// difference, so this is the one piece of state a restart must not forget.
pub const BUILD_PATH: &str = "DB/config/global/environment/build.pandora";

// Migrations that ran here already. It lives under `DB/` because it describes this machine rather
// than the source tree, and the scripts themselves are in the repository so a pull delivers them.
pub const MIGRATION_LEDGER_PATH: &str = "DB/config/global/environment/migration.pandora";
pub const MIGRATION_DIR: &str = "migration";
