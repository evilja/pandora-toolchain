use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, Instant};
use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, Extension, Path, Query, Request, State},
    http::{HeaderName, HeaderValue, Method, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{delete, get, post},
};
use serde::Deserialize;
use serde_json::json;
use tokio::net::TcpListener;
use tokio::sync::{Mutex, mpsc::Sender};

use crate::pnworker::core::{HalfJob, Job, JobClass, JobType, KeepRequest, KeycodeRequest, SmartcodeDriveName, Stage};
use crate::pnworker::link::spec::NodePurpose;
use crate::pnworker::server_effects::preset_from_name;
use crate::pnworker::acix::confirm_acix;
use crate::pnworker::batch::batch_job_for_token;
use crate::lib::http::acix::{AnimeCix, MediaType, MixedUpload};
use crate::lib::db::core::{JobDb, JobStatus};
use crate::lib::git::{
    attach_repo, attachment_health, channel_anime, destruct_repo, detach_channel, init_repo, list_attachments, set_source,
    smartcode_merge, ChannelAnime, Credits, RepoOutcome,
};
use crate::lib::p2p::nyaaise::nyaaise;
use crate::lib::p2p::nyaaise::TorrentType;
use crate::lib::env::core::get_pandora_env;
use crate::lib::env::standard::{
    API_AUTHOR_ID, API_HOST, API_RATE_LIMIT, API_RATE_WINDOW_SECS, API_TOKENS_PATH,
};

pub(super) const STUDIO_AUDIO_FILE_LIMIT: usize = 50 * 1024 * 1024;
const STUDIO_AUDIO_REQUEST_LIMIT: usize = 70 * 1024 * 1024;
const API_REQUEST_LIMIT: usize = 8 * 1024 * 1024;

#[derive(Clone)]
pub(super) struct AppState {
    pub(super) tx: Sender<JobClass>,
    pub(super) db: Arc<JobDb>,
    pub(super) api_author: u64,
    rate_limiter: Arc<ApiRateLimiter>,
}

#[derive(Clone)]
pub(super) struct ApiAuth {
    pub(super) local_server_id: Option<u64>,
    // Set by a `<token>|link|<node>` line. Such a token authorises node coordination plus the
    // identity-free read-only summary/identity/event routes; it cannot touch git or logs.
    pub(super) link_node: Option<String>,
    // The optional fourth field of that line, `<token>|link|<node>|gpu`. What a node is allowed to
    // run is decided here rather than by the node, so a machine cannot put itself in the way of
    // work it has no hardware for.
    pub(super) link_purpose: NodePurpose,
    // Whether this identity may see and operate on everything. It is a field — the trailing
    // `|witch` on a token line, or the account's own flag — and never a label somebody typed,
    // because a privilege inferred from free text is a privilege one rename away from vanishing
    // and one typo away from being granted.
    pub(super) privileged: bool,
    // Set when the request presented an account session rather than a token. The account is the
    // person; the token, when there is one, is only the secret they used to enrol.
    pub(super) account: Option<String>,
    // The token as presented. Request-scoped and never logged or serialised; the self-revoke route
    // needs the value itself, since the token file stores tokens and not their hashes. Empty for a
    // session, which is signed out rather than revoked.
    token: String,
    // The session as presented, and empty for a token, for the mirror-image reason: signing out
    // deletes a session row and must never be reachable with a credential that has no session.
    session: String,
    token_hash: String,
    label: Option<String>,
}

// How much of the pipeline an identity may see. Everything else about auth is about what a caller
// may *do*; this is the one axis about what exists for them at all.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Reach {
    // A privileged token or account: the whole queue, whoever submitted it.
    Everything,
    // A server-bound token or account: that server's work, which is what the people who share a
    // guild are actually collaborating on.
    Server(u64),
    // Everybody else: the jobs this identity submitted itself. A plain token is handed out for a
    // piece of work, so the work it did is exactly its business.
    Own,
}

impl ApiAuth {
    pub(super) fn reach(&self) -> Reach {
        if self.privileged {
            Reach::Everything
        } else if let Some(server_id) = self.local_server_id {
            Reach::Server(server_id)
        } else {
            Reach::Own
        }
    }

    // What a job submitted by this identity is stamped with. An account keeps its jobs across a
    // token rotation, which is the whole point of enrolling one; a bare token is keyed by a hash
    // of itself so the ownership table never stores a live credential.
    pub(super) fn identity_key(&self) -> String {
        match &self.account {
            Some(username) => format!("acct:{}", username),
            None => format!("token:{}", self.token_hash),
        }
    }

    // The label of the token this request presented, kept so an enrolling account can record where
    // it came from. It is a note for the Users page, never an authority.
    pub(super) fn token_label(&self) -> Option<String> {
        if self.account.is_some() {
            None
        } else {
            Some(self.label.clone().unwrap_or_else(|| "an unlabelled token".to_string()))
        }
    }

    pub(super) fn presented_session(&self) -> Option<String> {
        if self.session.is_empty() {
            None
        } else {
            Some(self.session.clone())
        }
    }

    pub(super) fn kind(&self) -> &'static str {
        if self.account.is_some() {
            "account"
        } else if self.link_node.is_some() {
            "link"
        } else if self.local_server_id.is_some() {
            "local"
        } else {
            "plain"
        }
    }
}

pub(super) fn presented_token(auth: &ApiAuth) -> Option<String> {
    if auth.token.is_empty() {
        None
    } else {
        Some(auth.token.clone())
    }
}

struct ApiRateLimiter {
    buckets: Mutex<std::collections::HashMap<String, RateBucket>>,
    max: u32,
    window: Duration,
}

struct RateBucket {
    start: Instant,
    count: u32,
}

impl ApiRateLimiter {
    fn new(max: u32, window: Duration) -> Self {
        Self {
            buckets: Mutex::new(std::collections::HashMap::new()),
            max: max.max(1),
            window,
        }
    }

    async fn check(&self, key: &str) -> Result<u32, u64> {
        let now = Instant::now();
        let mut buckets = self.buckets.lock().await;
        buckets.retain(|_, bucket| now.duration_since(bucket.start) < self.window);
        let bucket = buckets.entry(key.to_string()).or_insert(RateBucket {
            start: now,
            count: 0,
        });
        let elapsed = now.duration_since(bucket.start);
        if elapsed >= self.window {
            bucket.start = now;
            bucket.count = 0;
        }
        if bucket.count >= self.max {
            return Err(self.window.saturating_sub(elapsed).as_secs().max(1));
        }
        bucket.count += 1;
        Ok(self.max.saturating_sub(bucket.count))
    }
}

pub async fn serve(tx: Sender<JobClass>, port: u16) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let env = get_pandora_env();
    let db = Arc::new(JobDb::new().await?);
    db.init_schema().await?;
    db.migrate().await?;
    let api_author = env
        .get(API_AUTHOR_ID)
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(0);
    // Default to all interfaces so the public IP can reach it directly (no reverse
    // proxy required). Set `api_host` to `127.0.0.1` to keep it loopback-only.
    let host = env
        .get(API_HOST)
        .and_then(|s| s.trim().parse::<IpAddr>().ok())
        .unwrap_or(IpAddr::V4(Ipv4Addr::UNSPECIFIED));
    let rate_limit = env
        .get(API_RATE_LIMIT)
        .and_then(|s| s.trim().parse::<u32>().ok())
        .unwrap_or(1000);
    let rate_window = env
        .get(API_RATE_WINDOW_SECS)
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(60);
    let state = AppState {
        tx,
        db,
        api_author,
        rate_limiter: Arc::new(ApiRateLimiter::new(
            rate_limit,
            Duration::from_secs(rate_window.max(1)),
        )),
    };

    let protected = Router::new()
        .route("/jobs", get(list_jobs))
        .route("/jobs/:id", get(get_job))
        .route("/detailed-anime/:id", get(detailed_anime))
        .route("/jobs/encode", post(submit_encode))
        .route("/jobs/backup", post(submit_backup))
        .route("/jobs/probe", post(submit_probe))
        .route("/jobs/pancode", post(submit_pancode))
        .route("/jobs/gitcode", post(submit_gitcode))
        .route("/jobs/keycode", post(submit_keycode))
        .route("/jobs/:id/cancel", post(cancel_job))
        .route("/subs/media", post(super::subs::submit_media))
        .route("/jobs/caramel", post(super::caramel::submit))
        .route("/caramel/reports/:id", get(super::caramel::report))
        .route("/caramel/model", get(super::caramel::model).put(super::caramel::install_model))
        .route("/caramel/model/active", post(super::caramel::activate_model))
        .route("/caramel/research", get(super::caramel::research_status).post(super::caramel::research_settings))
        .route("/caramel/research/sources", post(super::caramel::research_add_source))
        .route("/caramel/research/sources/:id", delete(super::caramel::research_remove_source))
        .route("/caramel/dataset", get(super::caramel::dataset_list))
        .route("/caramel/dataset/:name", get(super::caramel::dataset_file))
        .route("/workers", get(super::workers::workers))
        .route("/workers/summary", get(super::workers::summary))
        .route("/events", get(super::workers::events))
        .route("/whoami", get(whoami))
        .route("/token/revoke", post(super::token::revoke))
        .route("/account/register", post(super::account::register))
        .route("/account/me", get(super::account::me))
        .route("/account/logout", post(super::account::logout))
        .route("/account/password", post(super::account::change_password))
        .route("/accounts", get(super::account::list).post(super::account::create))
        .route("/accounts/:username/update", post(super::account::update))
        .route("/accounts/:username/delete", post(super::account::remove))
        .route("/console", get(super::logs::console))
        .route("/jobs/:id/logs", get(super::logs::list_logs))
        .route("/jobs/:id/logs.zip", get(super::logs::download_logs))
        .route("/jobs/:id/logs/:name", get(super::logs::read_log))
        .route("/jobs/:id/acix/confirm", post(acix_confirm))
        .route("/studios", get(super::studio::list).post(super::studio::create))
        .route("/studios/current", get(super::studio::current))
        .route("/studios/current/disown", post(super::studio::disown))
        .route("/studios/current/keywords", post(super::studio::replace_keywords))
        .route(
            "/studios/current/tracks",
            post(super::studio::add_track)
                .layer(DefaultBodyLimit::max(STUDIO_AUDIO_REQUEST_LIMIT)),
        )
        .route("/studios/current/media/sources/:source_index", get(super::studio::source_media))
        .route("/studios/current/media/tracks/:track_id", get(super::studio::track_media))
        .route("/studios/current/tracks/:track_id/edit", post(super::studio::edit_track))
        .route("/studios/current/tracks/:track_id/move", post(super::studio::move_track))
        .route("/studios/current/tracks/:track_id/cut", post(super::studio::cut_track))
        .route("/studios/current/tracks/:track_id/remove", post(super::studio::remove_track))
        .route("/studios/current/timeline", post(super::studio::timeline))
        .route("/studios/current/preview", post(super::studio::preview))
        .route("/studios/current/render", post(super::studio::render))
        .route("/studios/:id", get(super::studio::details))
        .route("/studios/:id/switch", post(super::studio::switch))
        .route("/studios/:id/reown", post(super::studio::reown))
        .route("/git/attachments", get(git_attachments))
        .route("/git/attachments/:channel_id/health", get(git_attachment_health))
        .route("/git/channels", get(git_channels))
        .route("/git/readmebase", get(git_readmebase).post(git_readmebase_set))
        .route("/git/init", post(git_init))
        .route("/git/attach", post(git_attach))
        .route("/git/source", post(git_source))
        .route("/git/detach", post(git_detach))
        .route("/git/destruct", post(git_destruct))
        .route("/git/smartcode", post(git_smartcode))
        .route("/link/register", post(super::link::register))
        .route("/link/lease", get(super::link::lease))
        .route("/link/lease/:id/renew", post(super::link::renew))
        .route("/link/lease/:id/result", post(super::link::result))
        .route(
            "/link/lease/:id/output",
            // A finished episode, not a JSON payload: the 8 MiB request cap that protects every
            // other route would reject it outright. The body is streamed straight to disk.
            axum::routing::put(super::link::output).layer(DefaultBodyLimit::disable()),
        )
        .route("/link/release", get(super::link::release))
        .route("/link/binaries/:digest/:name", get(super::link::binary))
        .route("/link/assets/manifest", get(super::link::assets_manifest))
        .route("/link/assets/:hash", get(super::link::asset))
        .route("/gitsync", post(gitsync))
        .route("/acix/search", post(acix_search))
        .route("/acix/tmdb", post(acix_tmdb))
        .route("/acix/translators", get(acix_translators))
        .route("/acix/publish", post(acix_publish))
        .route("/openanime/settings", get(super::openanime::get_settings).post(super::openanime::set_settings))
        .route(
            "/trace",
            post(super::trace::run_trace)
                .layer(DefaultBodyLimit::max(crate::kagami_trace::MAX_ENCODED_BYTES)),
        )
        .route(
            "/trace/ass",
            post(super::trace::export_ass)
                .layer(DefaultBodyLimit::max(super::trace::ASS_REQUEST_LIMIT)),
        )
        .layer(DefaultBodyLimit::max(API_REQUEST_LIMIT))
        .layer(middleware::from_fn_with_state(state.clone(), auth));

    // Signing in cannot require being signed in, so these two sit outside the bearer middleware and
    // are merged into the same `/api/v1` prefix rather than nested under one of their own: the
    // console fetches relative paths, and a second prefix would be a second thing to keep in step.
    let public = Router::new()
        .route("/account/login", post(super::account::login))
        .route("/account/status", get(super::account::status))
        .layer(DefaultBodyLimit::max(API_REQUEST_LIMIT));

    let app = Router::new()
        // The console is one shell with four in-page views, so `/`, `/jobs`, `/encode` and
        // `/settings` are the same document picking its view from the path.
        .route("/", get(index))
        .route("/jobs", get(index))
        .route("/encode", get(index))
        .route("/settings", get(index))
        .route("/login", get(index))
        .route("/users", get(index))
        .route("/git", get(git_console))
        .route("/studio", get(studio_console))
        .route("/trace", get(super::trace::index))
        .route("/subs", get(subs_console))
        .route("/subs/ass.js", get(subs_ass_js))
        .route("/subs/render.js", get(subs_render_js))
        .route("/subs/app.js", get(subs_app_js))
        .route("/subs/manifest.webmanifest", get(subs_manifest))
        // Public on purpose: a `<video>` cannot send a bearer header, so the 256-bit token in the
        // path is the credential, the same as the Lumiere routes below.
        .route("/subs/media/:token/:file", get(super::subs::media_file))
        .route("/console.css", get(console_css))
        .route("/console.js", get(console_js))
        .route("/studio-sw.js", get(studio_service_worker))
        .route("/favicon", get(favicon))
        .route("/favicon.ico", get(favicon))
        .route("/health", get(health))
        .route("/batch/:token", get(batch_page))
        .route("/batch/:token/output", get(batch_output))
        .route(
            "/lumiere/v1/files/:token/:filename",
            get(crate::lumiere_broker::serve_transfer),
        )
        .route(
            "/lumiere/v1/hls/:token/*resource",
            get(crate::lumiere_broker::serve_hls),
        )
        .nest("/api/v1", public.merge(protected))
        .with_state(state);

    let addr = SocketAddr::new(host, port);
    let listener = TcpListener::bind(addr).await?;
    println!("[Pandora API] serving console + API on http://{}", addr);
    axum::serve(listener, app).await?;
    Ok(())
}

const INDEX_HTML: &str = include_str!("../../../../web/index.html");
const GIT_HTML: &str = include_str!("../../../../web/git.html");
const STUDIO_HTML: &str = include_str!("../../../../web/studio.html");
const STUDIO_SERVICE_WORKER: &str = include_str!("../../../../web/studio-sw.js");
// The design system and the shell that draws the rail and topbar. Every console page links
// these, so a change here reaches all of them at once instead of being copied four times.
const SHELL_CSS: &str = include_str!("../../../../web/shell.css");
const SHELL_JS: &str = include_str!("../../../../web/shell.js");

async fn console_css() -> Response {
    (
        [
            (header::CONTENT_TYPE, "text/css; charset=utf-8"),
            (header::CACHE_CONTROL, "no-cache"),
        ],
        SHELL_CSS,
    )
        .into_response()
}

async fn console_js() -> Response {
    (
        [
            (header::CONTENT_TYPE, "text/javascript; charset=utf-8"),
            (header::CACHE_CONTROL, "no-cache"),
        ],
        SHELL_JS,
    )
        .into_response()
}

async fn index() -> axum::response::Html<&'static str> {
    axum::response::Html(INDEX_HTML)
}

async fn git_console() -> axum::response::Html<&'static str> {
    axum::response::Html(GIT_HTML)
}

async fn studio_console() -> axum::response::Html<&'static str> {
    axum::response::Html(STUDIO_HTML)
}

async fn studio_service_worker() -> Response {
    (
        [
            (header::CONTENT_TYPE, "text/javascript; charset=utf-8"),
            (header::CACHE_CONTROL, "no-cache"),
        ],
        STUDIO_SERVICE_WORKER,
    ).into_response()
}

// The subtitle editor runs entirely in the browser — files are opened from and saved back to the
// device — so its page and scripts are public like the other console pages and it never calls the
// API. The scripts are separate files because ass.js is also loaded by its Node test suite.
const SUBS_HTML: &str = include_str!("../../../../web/subs.html");
const SUBS_ASS_JS: &str = include_str!("../../../../web/subs/ass.js");
const SUBS_RENDER_JS: &str = include_str!("../../../../web/subs/render.js");
const SUBS_APP_JS: &str = include_str!("../../../../web/subs/app.js");
const SUBS_MANIFEST: &str = include_str!("../../../../web/subs/manifest.webmanifest");

// The page's script and stylesheet URLs carry a hash of what this binary embeds. `no-cache` alone
// was not enough: Safari kept running the previous deploy's `app.js` across ordinary reloads, so a
// fixed editor looked unfixed until a reload-from-origin. A new build is a new URL, which no cache
// can answer with the old file.
async fn subs_console() -> Response {
    static PAGE: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    let page = PAGE.get_or_init(|| {
        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        for part in [SUBS_HTML, SUBS_ASS_JS, SUBS_RENDER_JS, SUBS_APP_JS, SUBS_MANIFEST, SHELL_CSS, SHELL_JS] {
            part.hash(&mut hasher);
        }
        versioned_subs_page(SUBS_HTML, &format!("{:016x}", hasher.finish()))
    });
    (
        [
            (header::CONTENT_TYPE, "text/html; charset=utf-8"),
            (header::CACHE_CONTROL, "no-cache"),
        ],
        page.as_str(),
    )
        .into_response()
}

fn versioned_subs_page(html: &str, version: &str) -> String {
    let mut out = html.to_string();
    for asset in [
        "/subs/ass.js", "/subs/render.js", "/subs/app.js", "/subs/manifest.webmanifest",
        "/console.css", "/console.js",
    ] {
        out = out.replace(&format!("\"{asset}\""), &format!("\"{asset}?v={version}\""));
    }
    out
}

fn subs_script(body: &'static str) -> Response {
    (
        [
            (header::CONTENT_TYPE, "text/javascript; charset=utf-8"),
            (header::CACHE_CONTROL, "no-cache"),
        ],
        body,
    )
        .into_response()
}

async fn subs_ass_js() -> Response {
    subs_script(SUBS_ASS_JS)
}

async fn subs_render_js() -> Response {
    subs_script(SUBS_RENDER_JS)
}

async fn subs_app_js() -> Response {
    subs_script(SUBS_APP_JS)
}

async fn subs_manifest() -> Response {
    (
        [
            (header::CONTENT_TYPE, "application/manifest+json"),
            (header::CACHE_CONTROL, "no-cache"),
        ],
        SUBS_MANIFEST,
    )
        .into_response()
}

const BATCH_HTML: &str = include_str!("../../../../web/batch.html");

// The batch page and its data are authorized by the token in the path, the same capability shape
// the Lumiere transfer routes use: the link is posted to Discord, where nobody has an API token.
async fn batch_page(Path(token): Path<String>) -> Response {
    if batch_job_for_token(&token).await.is_none() {
        return (StatusCode::NOT_FOUND, "no such batch").into_response();
    }
    (
        [
            (header::CONTENT_TYPE, "text/html; charset=utf-8"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        BATCH_HTML,
    )
        .into_response()
}

// Cloudflare caches HTML far more eagerly than it caches XHR, so the page ships static and asks
// for this separately with no-store rather than being rendered server-side.
async fn batch_output(State(st): State<AppState>, Path(token): Path<String>) -> Response {
    let Some(job_id) = batch_job_for_token(&token).await else {
        return (StatusCode::NOT_FOUND, "no such batch").into_response();
    };
    let parent = match st.db.get_job(job_id).await {
        Ok(Some(row)) => row,
        Ok(None) => return (StatusCode::NOT_FOUND, "no such batch").into_response(),
        Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    };
    let progress: serde_json::Value = parent
        .progress
        .as_deref()
        .and_then(|value| serde_json::from_str(value).ok())
        .unwrap_or_else(|| json!({}));
    let entries = progress
        .get("entries")
        .and_then(|value| value.as_array())
        .map(Vec::as_slice)
        .unwrap_or_default();
    let child_id = |entry: &serde_json::Value| {
        entry
            .get("job_id")
            .and_then(|value| value.as_str())
            .and_then(|value| value.parse::<u64>().ok())
    };
    // Every episode's row in one query: a lost child still renders as an entry with null stage and
    // progress, exactly as it did when each one was fetched on its own.
    let children = st
        .db
        .get_jobs_by_ids(&entries.iter().filter_map(child_id).collect::<Vec<_>>())
        .await
        .map(|rows| {
            rows.into_iter()
                .map(|row| (row.job_id, row))
                .collect::<std::collections::HashMap<_, _>>()
        })
        .unwrap_or_default();
    let mut episodes = Vec::with_capacity(entries.len());
    for entry in entries {
        let child = child_id(entry).and_then(|id| children.get(&(id as i64)));
        episodes.push(json!({
            "index": entry.get("index"),
            "label": entry.get("label"),
            "subtitle": entry.get("subtitle"),
            "job_id": entry.get("job_id"),
            "stage": child.map(|row| crate::lib::db::core::stage_label(row.stage)),
            "worker": child.map(|row| row.worker.clone()),
            "progress": child
                .and_then(|row| row.progress.as_deref())
                .and_then(|value| serde_json::from_str::<serde_json::Value>(value).ok()),
            "links": child
                .and_then(|row| row.uploaded_links.as_deref())
                .and_then(|value| serde_json::from_str::<serde_json::Value>(value).ok()),
        }));
    }
    (
        [(header::CACHE_CONTROL, "no-store")],
        Json(json!({
            "job_id": parent.job_id.to_string(),
            "stage": crate::lib::db::core::stage_label(parent.stage),
            "source": parent.link,
            "total": progress.get("total"),
            "finished": progress.get("finished"),
            "failed": progress.get("failed"),
            "current": progress.get("current"),
            "episodes": episodes,
        })),
    )
        .into_response()
}

const FAVICON_PNG: &[u8] = include_bytes!("../../../../web/favicon.png");

async fn favicon() -> Response {
    // Allow an operator override at DB/config/global/favicon.<ext>; otherwise serve
    // the bundled default.
    let exts = [
        ("png", "image/png"),
        ("ico", "image/x-icon"),
        ("svg", "image/svg+xml"),
        ("jpg", "image/jpeg"),
        ("jpeg", "image/jpeg"),
        ("webp", "image/webp"),
        ("gif", "image/gif"),
    ];
    for (ext, mime) in exts {
        let path = format!("DB/config/global/favicon.{}", ext);
        if let Ok(bytes) = tokio::fs::read(&path).await {
            return ([(header::CONTENT_TYPE, mime)], bytes).into_response();
        }
    }
    ([(header::CONTENT_TYPE, "image/png")], FAVICON_PNG).into_response()
}

async fn health() -> &'static str {
    "ok"
}

async fn auth(State(st): State<AppState>, mut req: Request, next: Next) -> Response {
    let presented = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|h| h.strip_prefix("Bearer "))
        .map(|t| t.trim().to_string());

    let token = match presented {
        Some(t) if !t.is_empty() => t,
        _ => return (StatusCode::UNAUTHORIZED, "missing bearer token").into_response(),
    };

    // A token first, then a session. Both arrive as `Authorization: Bearer`, and the token file is
    // the cheaper of the two lookups.
    let Some(auth) = api_auth_for_token(&token).or_else(|| api_auth_for_session(&token)) else {
        return (StatusCode::UNAUTHORIZED, "invalid token").into_response();
    };

    let remaining = if should_rate_limit(req.method(), req.uri().path()) {
        match st.rate_limiter.check(&auth.token_hash).await {
            Ok(remaining) => Some(remaining),
            Err(retry_after) => return (
                    StatusCode::TOO_MANY_REQUESTS,
                    [
                        (header::RETRY_AFTER, retry_after.to_string()),
                        (HeaderName::from_static("x-ratelimit-remaining"), "0".to_string()),
                    ],
                    "rate limit exceeded",
                ).into_response(),
        }
    } else {
        None
    };

    req.extensions_mut().insert(auth);
    let mut response = next.run(req).await;
    if let Some(remaining) = remaining {
        if let Ok(value) = HeaderValue::from_str(&remaining.to_string()) {
            response.headers_mut().insert(HeaderName::from_static("x-ratelimit-remaining"), value);
        }
    }
    response
}

fn should_rate_limit(method: &Method, path: &str) -> bool {
    if method == Method::GET || method == Method::HEAD {
        return false;
    }
    // A node renews every lease every ten seconds for as long as it is working. That is a
    // heartbeat on a fixed cadence, not user traffic, and throttling it would sever the cluster
    // rather than protect anything — the token is already restricted to these routes alone.
    if is_link_path(path) {
        return false;
    }
    !(method == Method::POST && is_cancel_path(path))
}

fn is_link_path(path: &str) -> bool {
    let path = path.strip_prefix("/api/v1").unwrap_or(path);
    path.trim_start_matches('/').starts_with("link/")
}

fn is_cancel_path(path: &str) -> bool {
    let path = path.strip_prefix("/api/v1").unwrap_or(path);
    let parts = path.trim_matches('/').split('/').collect::<Vec<_>>();
    parts.len() == 3
        && parts[0] == "jobs"
        && parts[1].parse::<u64>().is_ok()
        && parts[2] == "cancel"
}

struct TokenEntry {
    local_server_id: Option<u64>,
    link_node: Option<String>,
    link_purpose: NodePurpose,
    privileged: bool,
    label: Option<String>,
}

// The trailing marker that makes a token privileged: `<token>|witch`, or `<token>|local|<id>|witch`.
// It is a field rather than the `PNwitch` label the operator-only routes used to look for, because
// a label is a note somebody writes for themselves — renaming it silently took the privilege away,
// and typing it by accident silently handed it out.
const PRIVILEGE_FIELD: &str = "witch";

fn parse_token_file(contents: &str) -> std::collections::HashMap<String, TokenEntry> {
    let mut map = std::collections::HashMap::new();
    let mut pending_label: Option<String> = None;
    for line in contents.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with(';') {
            pending_label = parse_token_label(line);
            continue;
        }
        let mut fields = line.split('|').map(str::trim).collect::<Vec<_>>();
        // Stripped before the kind fields are read, so the marker composes with every line shape
        // instead of needing one spelling per kind. `both` is the only other word that can sit in
        // the last position and it is not this one.
        let privileged = fields.len() > 1
            && fields
                .last()
                .is_some_and(|field| field.eq_ignore_ascii_case(PRIVILEGE_FIELD));
        if privileged {
            fields.pop();
        }
        let stored = fields.first().copied().unwrap_or("");
        let label = pending_label.take();
        if stored.is_empty() {
            continue;
        }
        let (local_server_id, link_node, link_purpose) = match (fields.get(1), fields.get(2)) {
            (Some(&"local"), Some(server_id)) => {
                (server_id.parse::<u64>().ok(), None, NodePurpose::default())
            }
            (Some(&"link"), Some(node)) => {
                // A fourth field names what the node is for. Absent means CPU, which is what every
                // token minted before this field existed means too — those are the CPU boxes the
                // cluster was built out of, and reading them as "anything" would send the first
                // GPU preset to one of them.
                let purpose = fields
                    .get(3)
                    .map(|value| NodePurpose::parse(value))
                    .unwrap_or_default();
                (None, (!node.is_empty()).then(|| node.to_string()), purpose)
            }
            _ => (None, None, NodePurpose::default()),
        };
        map.entry(stored.to_string()).or_insert(TokenEntry {
            local_server_id,
            // A node is a machine, not a person: it can never hold the privilege that opens the
            // Users page, whatever its line says.
            privileged: privileged && link_node.is_none(),
            link_node,
            link_purpose,
            label,
        });
    }
    map
}

fn api_auth_for_token(token: &str) -> Option<ApiAuth> {
    static CACHE: std::sync::OnceLock<
        std::sync::Mutex<(Option<std::time::SystemTime>, std::collections::HashMap<String, TokenEntry>)>,
    > = std::sync::OnceLock::new();
    let cache = CACHE.get_or_init(|| std::sync::Mutex::new((None, std::collections::HashMap::new())));

    let mtime = std::fs::metadata(API_TOKENS_PATH)
        .and_then(|m| m.modified())
        .ok();

    let mut guard = cache.lock().unwrap();
    if guard.0 != mtime {
        let entries = std::fs::read_to_string(API_TOKENS_PATH)
            .map(|c| parse_token_file(&c))
            .unwrap_or_default();
        *guard = (mtime, entries);
    }

    let entry = guard.1.get(token)?;
    Some(ApiAuth {
        local_server_id: entry.local_server_id,
        link_node: entry.link_node.clone(),
        link_purpose: entry.link_purpose,
        privileged: entry.privileged,
        account: None,
        token: token.to_string(),
        session: String::new(),
        token_hash: format!("{:x}", md5::compute(token.as_bytes())),
        label: entry.label.clone(),
    })
}

// A signed-in account presented as the same bearer credential a token is, so every existing page,
// script and service worker keeps sending one header and nothing else had to learn a second scheme.
// Its reach and privilege come off the account record, so taking a privilege away on the Users page
// reaches the open browser on its next request rather than at its next sign-in.
pub(super) fn api_auth_for_session(session: &str) -> Option<ApiAuth> {
    let account = crate::lib::account::session_account(session)?;
    Some(ApiAuth {
        local_server_id: account.server_id,
        link_node: None,
        link_purpose: NodePurpose::default(),
        privileged: account.privileged,
        account: Some(account.username.clone()),
        // Deliberately empty: a session is ended by signing out, and `/token/revoke` must never be
        // able to take a line out of `api.pandora` on the strength of one.
        token: String::new(),
        session: session.to_string(),
        token_hash: format!("{:x}", md5::compute(session.as_bytes())),
        label: Some(account.username),
    })
}

fn parse_token_label(line: &str) -> Option<String> {
    let body = line.trim_start_matches(';').trim();
    if body.is_empty() {
        return None;
    }
    let label = body.split_once(" (added ")
        .map(|(l, _)| l)
        .unwrap_or(body)
        .trim();
    if label.is_empty() {
        None
    } else {
        Some(label.to_string())
    }
}

// The operator-only routes. This used to read the token's `;` label and accept exactly `PNwitch`;
// it now reads the privilege field, so an operator who renames a label keeps their access and a
// person who happens to write that word in one does not gain any.
pub(super) fn require_privileged(auth: &ApiAuth) -> Result<(), Response> {
    if auth.privileged {
        Ok(())
    } else {
        Err((
            StatusCode::FORBIDDEN,
            "privileged access required (mint one with `/genwitchtoken`)",
        )
            .into_response())
    }
}

// Link coordination routes are bound to the node named on the token line: a node cannot renew or
// finish a lease held by another. That binding is what makes
// the roster meaningful, since nothing else about a node is authenticated.
// What the presenting token says its node is for. Only `register` asks — the purpose decides
// scheduling, and scheduling happens on the coordinator's side of the roster, never per request.
pub(super) fn link_purpose(auth: &ApiAuth) -> NodePurpose {
    auth.link_purpose
}

pub(super) fn require_link(auth: &ApiAuth) -> Result<String, Response> {
    match auth.link_node.clone() {
        Some(node) => Ok(node),
        None => Err((
            StatusCode::FORBIDDEN,
            "this endpoint requires a link token (mint one with `/gentoken link`)",
        )
            .into_response()),
    }
}

pub(super) fn effective_server_id(auth: &ApiAuth, requested: Option<u64>) -> Option<u64> {
    auth.local_server_id.or(requested)
}

async fn whoami(Extension(auth): Extension<ApiAuth>) -> Response {
    let kind = auth.kind();
    Json(json!({
        "label": auth.label,
        "kind": kind,
        // Privilege is its own answer now rather than a `kind` of its own: a token can be local
        // *and* privileged, and the console needs both facts to decide what to draw.
        "privileged": auth.privileged,
        "reach": match auth.reach() {
            Reach::Everything => "everything",
            Reach::Server(_) => "server",
            Reach::Own => "own",
        },
        "account": auth.account,
        "server_id": auth.local_server_id.map(|id| id.to_string()),
        "node": auth.link_node,
        "purpose": (kind == "link").then(|| auth.link_purpose.label()),
    })).into_response()
}

#[derive(Deserialize)]
struct JobsQuery {
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    limit: Option<i64>,
    #[serde(default)]
    since: Option<u64>,
}

// Every job list goes through here. Reach is applied after the query rather than inside it because
// the three kinds of read (`ongoing`, `recent`, active) already have their own SQL, and one filter
// applied in one place cannot be the one somebody forgets to add to a fourth.
async fn visible_rows(
    st: &AppState,
    auth: &ApiAuth,
    rows: Vec<crate::lib::db::core::JobRow>,
) -> Result<Vec<crate::lib::db::core::JobRow>, sqlx::Error> {
    match auth.reach() {
        Reach::Everything => Ok(rows),
        Reach::Server(server_id) => Ok(rows
            .into_iter()
            .filter(|row| row.server_id == Some(server_id as i64))
            .collect()),
        Reach::Own => {
            let ids = rows.iter().map(|row| row.job_id as u64).collect::<Vec<_>>();
            let owners = st.db.job_owners(&ids).await?;
            let me = auth.identity_key();
            Ok(rows
                .into_iter()
                .filter(|row| owners.get(&row.job_id).map(String::as_str) == Some(me.as_str()))
                .collect())
        }
    }
}

// Whether one job is in reach. Answered on its own so a job out of reach is a `404` rather than a
// `403`: telling a caller that a job they cannot see exists is itself a fact about somebody else's
// work.
pub(super) async fn row_is_visible(st: &AppState, auth: &ApiAuth, row: &crate::lib::db::core::JobRow) -> bool {
    match auth.reach() {
        Reach::Everything => true,
        Reach::Server(server_id) => row.server_id == Some(server_id as i64),
        Reach::Own => {
            st.db.job_owner(row.job_id as u64).await.ok().flatten().as_deref()
                == Some(auth.identity_key().as_str())
        }
    }
}

async fn list_jobs(
    State(st): State<AppState>,
    Extension(auth): Extension<ApiAuth>,
    Query(q): Query<JobsQuery>,
) -> Response {
    let result = match q.status.as_deref() {
        Some("ongoing") => st.db.get_ongoing_jobs().await,
        Some("recent") => {
            let limit = q.limit.unwrap_or(50).clamp(1, 500);
            match q.since {
                Some(since) => st.db.get_recent_jobs_since(limit, since).await,
                None => st.db.get_recent_jobs(limit).await,
            }
        }
        _ => st.db.get_active_jobs().await,
    };
    let rows = match result {
        Ok(rows) => rows,
        Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    };
    match visible_rows(&st, &auth, rows).await {
        Ok(rows) => Json(rows.iter().map(JobStatus::from_row).collect::<Vec<_>>()).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

async fn get_job(
    State(st): State<AppState>,
    Extension(auth): Extension<ApiAuth>,
    Path(id): Path<u64>,
) -> Response {
    match st.db.get_job(id).await {
        Ok(Some(row)) if row_is_visible(&st, &auth, &row).await => {
            Json(JobStatus::from_row(&row)).into_response()
        }
        Ok(_) => (StatusCode::NOT_FOUND, "no such job").into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

// The anime and episode a smartcode job released, by its job id. The row records the channel and
// the episode at queue time; the anime is the one that channel's `meta.toml` is attached to now,
// which is also how `/smartlist` names a channel's releases. Reach is the same as `GET /jobs/:id`:
// a job the caller cannot see is a 404, not a 403, so ids cannot be probed.
async fn detailed_anime(
    State(st): State<AppState>,
    Extension(auth): Extension<ApiAuth>,
    Path(id): Path<u64>,
) -> Response {
    let row = match st.db.get_job(id).await {
        Ok(Some(row)) if row_is_visible(&st, &auth, &row).await => row,
        Ok(_) => return (StatusCode::NOT_FOUND, "no such job").into_response(),
        Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    };
    let anime = row
        .server_id
        .and_then(|server_id| channel_anime(server_id as u64, row.channel_id as u64));
    match detailed_anime_body(id, row.episode_number(), anime) {
        Ok(body) => Json(body).into_response(),
        Err(reason) => (StatusCode::NOT_FOUND, reason).into_response(),
    }
}

fn detailed_anime_body(
    job_id: u64,
    episode: Option<i64>,
    anime: Option<ChannelAnime>,
) -> Result<serde_json::Value, &'static str> {
    let episode = episode.ok_or("job is not an episode of an anime")?;
    let anime = anime.ok_or("the job's channel is not attached to an anime")?;
    Ok(json!({
        "job_id": job_id.to_string(),
        "anime_slug": anime.slug,
        "anime_name": anime.name,
        "episode": episode,
    }))
}

// A payload may name the preset its job encodes with, overriding the server default that
// `Job::new_api` has already resolved. The concat groups that default carries belong to the server
// rather than to the preset, so the override keeps it.
fn apply_preset(job: &mut Job, requested: Option<&str>) -> Result<(), Response> {
    if let Some(name) = requested.map(str::trim).filter(|name| !name.is_empty()) {
        let concat = job.preset.concat().clone();
        job.preset = preset_from_name(name, concat).ok_or_else(|| {
            (
                StatusCode::BAD_REQUEST,
                format!(
                    "preset `{name}` is not standard, veryslow, gpu, av1, pseudolossless, dummy, 720p, or 480p"
                ),
            )
                .into_response()
        })?;
    }
    let meta = job
        .server_id
        .and_then(|server_id| {
            std::fs::read_to_string(crate::pnworker::server_config::server_meta_path(server_id)).ok()
        })
        .unwrap_or_default();
    if let Err(reason) = crate::pnworker::server_config::validate_preset_delivery(
        &job.preset.name().unwrap_or_else(|| "copy".to_string()),
        crate::pnworker::server_config::drive_only_from_meta(&meta),
        crate::pnworker::server_config::hls_from_meta(&meta),
    ) {
        return Err((StatusCode::BAD_REQUEST, reason).into_response());
    }
    Ok(())
}

#[derive(Deserialize)]
struct EncodeReq {
    torrent: String,
    subtitle_b64: String,
    #[serde(default)]
    preset: Option<String>,
    #[serde(default)]
    lang: Option<String>,
    #[serde(default)]
    channel_id: Option<u64>,
    #[serde(default)]
    server_id: Option<u64>,
    #[serde(default)]
    keep: bool,
    #[serde(default)]
    keyword: Option<String>,
}

async fn submit_encode(State(st): State<AppState>, Extension(auth): Extension<ApiAuth>, Json(req): Json<EncodeReq>) -> Response {
    let subtitle = match base64_decode_bytes(&req.subtitle_b64) {
        Ok(b) => b,
        Err(e) => return (StatusCode::BAD_REQUEST, format!("subtitle_b64: {e}")).into_response(),
    };
    let mut job = Job::new_api(
        st.api_author,
        req.channel_id.unwrap_or(0),
        JobType::Encode,
        nyaaise(&req.torrent),
        subtitle,
        req.lang.unwrap_or_else(|| "EN".to_string()),
        effective_server_id(&auth, req.server_id),
    );
    if let Err(response) = apply_preset(&mut job, req.preset.as_deref()) {
        return response;
    }
    if req.keep {
        job.keep = Some(KeepRequest::new(req.keyword));
    } else if req.keyword.as_ref().map(|s| !s.trim().is_empty()).unwrap_or(false) {
        return (StatusCode::BAD_REQUEST, "keyword requires keep=true").into_response();
    }
    submit(&st, &auth, job).await
}

#[derive(Deserialize)]
struct BackupReq {
    torrent: String,
    #[serde(default)]
    lang: Option<String>,
    #[serde(default)]
    channel_id: Option<u64>,
    #[serde(default)]
    server_id: Option<u64>,
    #[serde(default)]
    all: bool,
    #[serde(default)]
    keep: bool,
    #[serde(default)]
    keyword: Option<String>,
}

async fn submit_backup(State(st): State<AppState>, Extension(auth): Extension<ApiAuth>, Json(req): Json<BackupReq>) -> Response {
    if req.keep && req.all {
        return (StatusCode::BAD_REQUEST, "keep is not supported with backup all").into_response();
    }
    if !req.keep && req.keyword.as_ref().map(|s| !s.trim().is_empty()).unwrap_or(false) {
        return (StatusCode::BAD_REQUEST, "keyword requires keep=true").into_response();
    }
    let job_type = if req.all { JobType::BackupAll } else { JobType::Backup };
    let mut job = Job::new_api(
        st.api_author,
        req.channel_id.unwrap_or(0),
        job_type,
        nyaaise(&req.torrent),
        vec![],
        req.lang.unwrap_or_else(|| "EN".to_string()),
        effective_server_id(&auth, req.server_id),
    );
    if req.keep {
        job.keep = Some(KeepRequest::new(req.keyword));
    }
    submit(&st, &auth, job).await
}

#[derive(Deserialize)]
struct ProbeReq {
    torrent: String,
}

async fn submit_probe(
    State(st): State<AppState>,
    Extension(auth): Extension<ApiAuth>,
    Json(req): Json<ProbeReq>,
) -> Response {
    let job = Job::new_api(
        st.api_author,
        0,
        JobType::Probe,
        nyaaise(&req.torrent),
        vec![],
        "EN".to_string(),
        // A probe has no server of its own, but a server-bound token still has to be able to find
        // the probe it just ran: without this its reach would hide it the moment it was submitted.
        effective_server_id(&auth, None),
    );
    submit(&st, &auth, job).await
}

#[derive(Deserialize)]
struct PancodeReq {
    probe_job_id: String,
    file_index: u64,
    subtitle_b64: String,
    #[serde(default)]
    keep: bool,
    #[serde(default)]
    keyword: Option<String>,
}

async fn submit_pancode(State(st): State<AppState>, Extension(auth): Extension<ApiAuth>, Json(req): Json<PancodeReq>) -> Response {
    let subtitle = match base64_decode_bytes(&req.subtitle_b64) {
        Ok(b) => b,
        Err(e) => return (StatusCode::BAD_REQUEST, format!("subtitle_b64: {e}")).into_response(),
    };
    let probe_id = match req.probe_job_id.trim().parse::<u64>() {
        Ok(v) => v,
        Err(_) => return (StatusCode::BAD_REQUEST, "probe_job_id must be a numeric string").into_response(),
    };
    let probe = match st.db.get_job(probe_id).await {
        Ok(Some(row)) => row,
        Ok(None) => return (StatusCode::NOT_FOUND, "no such probe job").into_response(),
        Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    };
    if probe.archived != 0 {
        return (StatusCode::CONFLICT, "probe job is no longer active").into_response();
    }
    if probe.stage != 21 {
        return (StatusCode::CONFLICT, "probe job is not ready yet").into_response();
    }
    let mut job = Job::new_api(
        st.api_author,
        0,
        JobType::Pancode,
        nyaaise(&probe.link),
        subtitle,
        "EN".to_string(),
        effective_server_id(&auth, None),
    );
    job.probe_job_id = Some(probe_id);
    job.probe_file_index = Some(req.file_index);
    job.display_link = Some(format!("{} : {}", probe.link, req.file_index));
    if req.keep {
        job.keep = Some(KeepRequest::new(req.keyword));
    } else if req.keyword.as_ref().map(|s| !s.trim().is_empty()).unwrap_or(false) {
        return (StatusCode::BAD_REQUEST, "keyword requires keep=true").into_response();
    }
    let progress = json!({
        "type": "pancode",
        "torrent": probe.link,
        "probe_job_id": probe_id.to_string(),
        "file_index": req.file_index,
    });
    submit_with_progress(&st, &auth, job, Some(progress)).await
}

#[derive(Deserialize)]
struct GitcodeReq {
    torrent: String,
    subtitle_url: String,
    #[serde(default)]
    preset: Option<String>,
    #[serde(default)]
    keep: bool,
    #[serde(default)]
    keyword: Option<String>,
}

async fn submit_gitcode(State(st): State<AppState>, Extension(auth): Extension<ApiAuth>, Json(req): Json<GitcodeReq>) -> Response {
    let url = github_blob_to_raw(&req.subtitle_url);
    let subtitle = match fetch_subtitle(&url).await {
        Ok(b) => b,
        Err(e) => return (StatusCode::BAD_REQUEST, format!("subtitle_url: {e}")).into_response(),
    };
    let mut job = Job::new_api(
        st.api_author,
        0,
        JobType::Encode,
        nyaaise(&req.torrent),
        subtitle,
        "EN".to_string(),
        effective_server_id(&auth, None),
    );
    if let Err(response) = apply_preset(&mut job, req.preset.as_deref()) {
        return response;
    }
    if req.keep {
        job.keep = Some(KeepRequest::new(req.keyword));
    } else if req.keyword.as_ref().map(|s| !s.trim().is_empty()).unwrap_or(false) {
        return (StatusCode::BAD_REQUEST, "keyword requires keep=true").into_response();
    }
    submit(&st, &auth, job).await
}

#[derive(Deserialize)]
struct KeycodeReq {
    keywords: Vec<String>,
    #[serde(default)]
    subtitle_b64: Option<String>,
    #[serde(default)]
    lang: Option<String>,
    #[serde(default)]
    channel_id: Option<u64>,
    #[serde(default)]
    server_id: Option<u64>,
}

async fn submit_keycode(State(st): State<AppState>, Extension(auth): Extension<ApiAuth>, Json(req): Json<KeycodeReq>) -> Response {
    let keywords = req
        .keywords
        .into_iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>();
    if keywords.is_empty() {
        return (StatusCode::BAD_REQUEST, "keywords must not be empty").into_response();
    }
    let subtitle = match req.subtitle_b64.as_deref() {
        Some(s) if !s.trim().is_empty() => match base64_decode_bytes(s) {
            Ok(b) => b,
            Err(e) => return (StatusCode::BAD_REQUEST, format!("subtitle_b64: {e}")).into_response(),
        },
        _ => Vec::new(),
    };
    let mut job = Job::new_api(
        st.api_author,
        req.channel_id.unwrap_or(0),
        JobType::Keycode,
        TorrentType::Link("keycode".to_string()),
        subtitle,
        req.lang.unwrap_or_else(|| "EN".to_string()),
        effective_server_id(&auth, req.server_id),
    );
    job.keycode = Some(KeycodeRequest { keywords });
    submit(&st, &auth, job).await
}

fn github_blob_to_raw(url: &str) -> String {
    if let Some(rest) = url.strip_prefix("https://github.com/") {
        if let Some((repo, path)) = rest.split_once("/blob/") {
            return format!("https://raw.githubusercontent.com/{}/{}", repo, path);
        }
    }
    url.to_string()
}

async fn fetch_subtitle(url: &str) -> Result<Vec<u8>, String> {
    let url = crate::lib::http::net::sanitize_fetch_url(url).await?;
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(std::time::Duration::from_secs(180))
        .build()
        .map_err(|e| e.to_string())?;
    let resp = client.get(&url).send().await.map_err(|e| e.to_string())?;
    if !resp.status().is_success() {
        return Err(format!("status {}", resp.status()));
    }
    let bytes = resp.bytes().await.map_err(|e| e.to_string())?;
    Ok(bytes.to_vec())
}

#[derive(Deserialize)]
struct CancelReq {
    #[serde(default)]
    reason: Option<String>,
}

async fn cancel_job(
    State(st): State<AppState>,
    Extension(auth): Extension<ApiAuth>,
    Path(id): Path<u64>,
    body: Option<Json<CancelReq>>,
) -> Response {
    let row = match st.db.get_job(id).await {
        Ok(Some(row)) => row,
        Ok(None) => return (StatusCode::NOT_FOUND, "no such job").into_response(),
        Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    };
    // Cancelling follows reach rather than a token kind of its own. A job nobody can see is a job
    // nobody can stop, and the same `404` answers both — a `403` here would confirm that somebody
    // else's job exists.
    if !row_is_visible(&st, &auth, &row).await {
        return (StatusCode::NOT_FOUND, "no such job").into_response();
    }
    let cancellable = [JobType::Encode, JobType::Studio, JobType::StudioPreview, JobType::SubsMedia, JobType::Caramel]
        .iter()
        .any(|job_type| row.job_type == *job_type as u16 as i64);
    if !cancellable {
        return (StatusCode::FORBIDDEN, "only encode, Studio, subtitle-editor video and Caramel Analysis jobs can be cancelled through the API").into_response();
    }
    if row.archived != 0 || matches!(row.stage, 6 | 7 | 8 | 9) {
        return (StatusCode::CONFLICT, "job is already terminal").into_response();
    }
    let hj = HalfJob::new_cancel(row.author as u64, row.channel_id as u64, id);
    if st.tx.send(JobClass::HalfJob(hj)).await.is_err() {
        return (StatusCode::SERVICE_UNAVAILABLE, "worker channel closed").into_response();
    }
    let supplied = body.and_then(|Json(body)| body.reason)
        .map(|reason| reason.split_whitespace().collect::<Vec<_>>().join(" "))
        .filter(|reason| !reason.is_empty())
        .map(|reason| reason.chars().take(240).collect::<String>());
    let actor = auth
        .account
        .as_deref()
        .or(auth.label.as_deref())
        .unwrap_or("an API token");
    let reason = match supplied {
        Some(reason) => format!("Cancelled by {}: {}", actor, reason),
        None => format!("Cancelled by {} through the API", actor),
    };
    if let Err(error) = st.db.set_cancel_reason(id, Some(&reason)).await {
        eprintln!("[api] failed to persist cancellation reason for job {}: {}", id, error);
    }
    (StatusCode::ACCEPTED, Json(json!({ "status": "accepted", "reason": reason }))).into_response()
}

async fn gitsync(State(st): State<AppState>, Extension(auth): Extension<ApiAuth>) -> Response {
    if let Err(resp) = require_privileged(&auth) {
        return resp;
    }
    let hj = HalfJob::new_gitsync_api(st.api_author, 0);
    let job_id = hj.job_id.to_string();
    if st.tx.send(JobClass::HalfJob(hj)).await.is_err() {
        return (StatusCode::SERVICE_UNAVAILABLE, "worker channel closed").into_response();
    }
    (StatusCode::ACCEPTED, Json(json!({ "job_id": job_id, "status": "accepted" }))).into_response()
}

pub(super) fn require_local(auth: &ApiAuth) -> Result<u64, Response> {
    match auth.local_server_id {
        Some(id) => Ok(id),
        None => Err((
            StatusCode::FORBIDDEN,
            "this endpoint requires a local token (mint one with `/gentoken local`)",
        ).into_response()),
    }
}

fn parse_channel_id(raw: &str) -> Result<u64, Response> {
    raw.trim().parse::<u64>()
        .map_err(|_| (StatusCode::BAD_REQUEST, "channel_id must be a numeric string").into_response())
}

fn validate_season(season: Option<u64>) -> Result<u16, Response> {
    let s = season.unwrap_or(1);
    if s < 1 || s > u16::MAX as u64 {
        return Err((StatusCode::BAD_REQUEST, "season must be between 1 and 65535").into_response());
    }
    Ok(s as u16)
}

fn credit_or_default(v: Option<String>) -> String {
    v.map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "---".to_string())
}

fn credits_from(tl: Option<String>, tlc: Option<String>, ts: Option<String>, qc: Option<String>) -> Credits {
    Credits {
        tl: credit_or_default(tl),
        tlc: credit_or_default(tlc),
        ts: credit_or_default(ts),
        qc: credit_or_default(qc),
    }
}

fn repo_outcome_response(out: RepoOutcome) -> Response {
    (StatusCode::OK, Json(json!({
        "label": out.label,
        "owner_repo": out.owner_repo,
        "repo_url": out.repo_url,
        "name": out.name,
        "slug": out.slug,
        "kind": out.kind,
        "episode_count": out.episode_count,
        "season": out.season,
        "created": out.created,
        "renamed_files": out.renamed_files,
    }))).into_response()
}

async fn git_attachments(Extension(auth): Extension<ApiAuth>) -> Response {
    let server_id = match require_local(&auth) { Ok(id) => id, Err(r) => return r };
    Json(list_attachments(server_id).await).into_response()
}

async fn git_attachment_health(
    Extension(auth): Extension<ApiAuth>,
    Path(channel_id): Path<String>,
) -> Response {
    let server_id = match require_local(&auth) { Ok(id) => id, Err(r) => return r };
    let channel_id = match parse_channel_id(&channel_id) { Ok(id) => id, Err(r) => return r };
    let (health, last_sync_at, error) = attachment_health(server_id, channel_id).await;
    Json(json!({
        "channel_id": channel_id.to_string(), "health": health,
        "last_sync_at": last_sync_at, "error": error,
    })).into_response()
}

async fn git_channels(Extension(auth): Extension<ApiAuth>) -> Response {
    let server_id = match require_local(&auth) { Ok(id) => id, Err(r) => return r };
    let path = format!("DB/config/{}/channels.json", server_id);
    match tokio::fs::read_to_string(&path).await {
        Ok(s) => match serde_json::from_str::<serde_json::Value>(&s) {
            Ok(v) => Json(v).into_response(),
            Err(_) => Json(json!([])).into_response(),
        },
        Err(_) => Json(json!([])).into_response(),
    }
}

async fn git_readmebase(Extension(auth): Extension<ApiAuth>) -> Response {
    let server_id = match require_local(&auth) { Ok(id) => id, Err(r) => return r };
    let server_path = format!("DB/config/{}/base.md", server_id);
    if let Ok(content) = tokio::fs::read_to_string(&server_path).await {
        return Json(json!({ "content": content, "is_guide": false })).into_response();
    }
    let content = tokio::fs::read_to_string("DB/config/global/base.md").await
        .unwrap_or_else(|_| crate::lib::git::README_BASE_GUIDE.to_string());
    Json(json!({ "content": content, "is_guide": true })).into_response()
}

#[derive(Deserialize)]
struct GitReadmebaseReq {
    content: String,
}

async fn git_readmebase_set(Extension(auth): Extension<ApiAuth>, Json(req): Json<GitReadmebaseReq>) -> Response {
    let server_id = match require_local(&auth) { Ok(id) => id, Err(r) => return r };
    let dir = format!("DB/config/{}", server_id);
    if let Err(e) = tokio::fs::create_dir_all(&dir).await {
        return (StatusCode::INTERNAL_SERVER_ERROR, format!("failed to create config dir: {}", e)).into_response();
    }
    let path = format!("{}/base.md", dir);
    match tokio::fs::write(&path, req.content.as_bytes()).await {
        Ok(()) => Json(json!({ "saved": true, "bytes": req.content.len() })).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, format!("failed to write base.md: {}", e)).into_response(),
    }
}

#[derive(Deserialize)]
struct GitInitReq {
    mal: String,
    channel_id: String,
    #[serde(default)]
    season: Option<u64>,
    #[serde(default)]
    tl: Option<String>,
    #[serde(default)]
    tlc: Option<String>,
    #[serde(default)]
    ts: Option<String>,
    #[serde(default)]
    qc: Option<String>,
}

async fn git_init(Extension(auth): Extension<ApiAuth>, Json(req): Json<GitInitReq>) -> Response {
    let server_id = match require_local(&auth) { Ok(id) => id, Err(r) => return r };
    let channel_id = match parse_channel_id(&req.channel_id) { Ok(c) => c, Err(r) => return r };
    let season = match validate_season(req.season) { Ok(s) => s, Err(r) => return r };
    let credits = credits_from(req.tl, req.tlc, req.ts, req.qc);
    match init_repo(server_id, channel_id, &req.mal, season, &credits).await {
        Ok(out) => repo_outcome_response(out),
        Err(e) => (StatusCode::BAD_GATEWAY, e).into_response(),
    }
}

#[derive(Deserialize)]
struct GitAttachReq {
    mal: String,
    repo: String,
    channel_id: String,
    #[serde(default)]
    season: Option<u64>,
    #[serde(default)]
    tl: Option<String>,
    #[serde(default)]
    tlc: Option<String>,
    #[serde(default)]
    ts: Option<String>,
    #[serde(default)]
    qc: Option<String>,
}

async fn git_attach(Extension(auth): Extension<ApiAuth>, Json(req): Json<GitAttachReq>) -> Response {
    let server_id = match require_local(&auth) { Ok(id) => id, Err(r) => return r };
    let channel_id = match parse_channel_id(&req.channel_id) { Ok(c) => c, Err(r) => return r };
    let season = match validate_season(req.season) { Ok(s) => s, Err(r) => return r };
    let credits = credits_from(req.tl, req.tlc, req.ts, req.qc);
    match attach_repo(server_id, channel_id, &req.mal, &req.repo, season, &credits).await {
        Ok(out) => repo_outcome_response(out),
        Err(e) => (StatusCode::BAD_GATEWAY, e).into_response(),
    }
}

#[derive(Deserialize)]
struct GitSourceReq {
    channel_id: String,
    episode: u32,
    link: String,
}

async fn git_source(Extension(auth): Extension<ApiAuth>, Json(req): Json<GitSourceReq>) -> Response {
    let server_id = match require_local(&auth) { Ok(id) => id, Err(r) => return r };
    let channel_id = match parse_channel_id(&req.channel_id) { Ok(c) => c, Err(r) => return r };
    match set_source(server_id, channel_id, req.episode, &req.link).await {
        Ok(out) => (StatusCode::OK, Json(json!({
            "path": out.path,
            "content": out.content,
        }))).into_response(),
        Err(e) => (StatusCode::BAD_GATEWAY, e).into_response(),
    }
}

#[derive(Deserialize)]
struct GitChannelReq {
    channel_id: String,
}

async fn git_detach(Extension(auth): Extension<ApiAuth>, Json(req): Json<GitChannelReq>) -> Response {
    let server_id = match require_local(&auth) { Ok(id) => id, Err(r) => return r };
    let channel_id = match parse_channel_id(&req.channel_id) { Ok(c) => c, Err(r) => return r };
    match detach_channel(server_id, channel_id).await {
        Ok(out) => (StatusCode::OK, Json(json!({
            "name": out.name,
            "repo_url": out.repo_url,
        }))).into_response(),
        Err(e) => (StatusCode::BAD_GATEWAY, e).into_response(),
    }
}

async fn git_destruct(Extension(auth): Extension<ApiAuth>, Json(req): Json<GitChannelReq>) -> Response {
    let server_id = match require_local(&auth) { Ok(id) => id, Err(r) => return r };
    let channel_id = match parse_channel_id(&req.channel_id) { Ok(c) => c, Err(r) => return r };
    match destruct_repo(server_id, channel_id).await {
        Ok(out) => (StatusCode::OK, Json(json!({
            "name": out.name,
            "owner_repo": out.owner_repo,
        }))).into_response(),
        Err(e) => (StatusCode::BAD_GATEWAY, e).into_response(),
    }
}

#[derive(Deserialize)]
struct GitSmartcodeReq {
    channel_id: String,
    episode: u32,
    #[serde(default)]
    link: Option<String>,
    #[serde(default)]
    keep: bool,
    #[serde(default)]
    keyword: Option<String>,
}

async fn git_smartcode(State(st): State<AppState>, Extension(auth): Extension<ApiAuth>, Json(req): Json<GitSmartcodeReq>) -> Response {
    let server_id = match require_local(&auth) { Ok(id) => id, Err(r) => return r };
    let channel_id = match parse_channel_id(&req.channel_id) { Ok(c) => c, Err(r) => return r };
    let link_opt = req.link.map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
    let merge = match smartcode_merge(server_id, channel_id, req.episode, link_opt).await {
        Ok(m) => m,
        Err(e) => return (StatusCode::BAD_GATEWAY, e).into_response(),
    };
    let mut job = Job::new_api(
        st.api_author,
        channel_id,
        JobType::Encode,
        nyaaise(&merge.link),
        merge.merged_bytes,
        "EN".to_string(),
        Some(server_id),
    );
    job.smartcode_drive_name = Some(SmartcodeDriveName::new(
        &merge.owner_repo,
        &merge.gdrive_folder_local,
        req.episode,
    ));
    job.gdrive_folder_global = Some(merge.gdrive_folder_global.clone());
    job.gdrive_folder_local = Some(merge.gdrive_folder_local.clone());
    if req.keep {
        job.keep = Some(KeepRequest::new(req.keyword));
    } else if req.keyword.as_ref().map(|s| !s.trim().is_empty()).unwrap_or(false) {
        return (StatusCode::BAD_REQUEST, "keyword requires keep=true").into_response();
    }
    let job_id = job.job_id;
    if let Err(e) = st.db.insert_job(&job).await {
        return (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response();
    }
    record_owner(&st, &auth, job_id).await;
    if st.tx.send(JobClass::Job(job)).await.is_err() {
        let _ = st.db.update_stage(job_id, Stage::Failed).await;
        let _ = st.db.archive_job(job_id).await;
        return (StatusCode::SERVICE_UNAVAILABLE, "worker channel closed").into_response();
    }
    (StatusCode::ACCEPTED, Json(json!({
        "job_id": job_id.to_string(),
        "link": merge.link,
        "owner_repo": merge.owner_repo,
        "release_path": merge.release_path,
        "source_path": merge.source_path,
        "gdrive_folder_global": merge.gdrive_folder_global,
        "gdrive_folder_local": merge.gdrive_folder_local,
        "warnings": merge.warnings,
    }))).into_response()
}

pub(super) async fn submit(st: &AppState, auth: &ApiAuth, job: Job) -> Response {
    submit_with_progress(st, auth, job, None).await
}

// Every HTTP submit passes through here, which is why the submitter is stamped here: a plain token
// or account sees `Reach::Own`, and a job that was never stamped is a job its own submitter cannot
// find afterwards.
pub(super) async fn record_owner(st: &AppState, auth: &ApiAuth, job_id: u64) {
    if let Err(error) = st.db.set_job_owner(job_id, &auth.identity_key()).await {
        eprintln!("[api] failed to record the submitter of job {}: {}", job_id, error);
    }
}

pub(super) async fn submit_with_progress(
    st: &AppState,
    auth: &ApiAuth,
    job: Job,
    progress: Option<serde_json::Value>,
) -> Response {
    let job_id = job.job_id;
    let directory = job.directory.clone();
    // A node token is a machine's credential for the link routes and nothing else. Every other
    // tier is refused by the route it asks for, but a submit asks for no tier at all — a link
    // token reaches `Reach::Own` like any plain one, and `effective_server_id` would then honour
    // whichever `server_id` the body named, which is what decides the Drive profile an upload
    // lands under. Refusing here closes every submit route at once rather than one at a time.
    if auth.link_node.is_some() {
        tokio::fs::remove_dir_all(&directory).await.ok();
        return (
            StatusCode::FORBIDDEN,
            "a link token cannot submit jobs; it opens the /link routes only",
        )
            .into_response();
    }
    if let Err(e) = st.db.insert_job(&job).await {
        tokio::fs::remove_dir_all(&directory).await.ok();
        return (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response();
    }
    record_owner(st, auth, job_id).await;
    if let Some(v) = progress {
        if let Err(e) = st.db.update_progress(job_id, &v.to_string()).await {
            return (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response();
        }
    }
    if st.tx.send(JobClass::Job(job)).await.is_err() {
        let _ = st.db.update_stage(job_id, Stage::Failed).await;
        let _ = st.db.archive_job(job_id).await;
        tokio::fs::remove_dir_all(directory).await.ok();
        return (StatusCode::SERVICE_UNAVAILABLE, "worker channel closed").into_response();
    }
    (StatusCode::ACCEPTED, Json(json!({ "job_id": job_id.to_string() }))).into_response()
}

async fn acix_confirm(State(st): State<AppState>, Path(id): Path<u64>) -> Response {
    match confirm_acix(&st.db, id).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => (StatusCode::BAD_GATEWAY, e).into_response(),
    }
}

fn acix_default_limit() -> u32 { 20 }

#[derive(Deserialize)]
struct AcixSearchQuery {
    q: String,
    #[serde(default = "acix_default_limit")]
    limit: u32,
}

async fn acix_search(Json(q): Json<AcixSearchQuery>) -> Response {
    let client = match AnimeCix::from_token_env() {
        Ok(c) => c,
        Err(e) => return (StatusCode::SERVICE_UNAVAILABLE, e).into_response(),
    };
    match client.search(&q.q, q.limit).await {
        Ok(hits) => Json(hits).into_response(),
        Err(e) => (StatusCode::BAD_GATEWAY, e).into_response(),
    }
}

#[derive(Deserialize)]
struct AcixTmdbReq {
    tmdb_id: String,
    #[serde(default)]
    media_type: Option<String>,
}

async fn acix_tmdb(Json(req): Json<AcixTmdbReq>) -> Response {
    let mt = match req.media_type.as_deref() {
        Some("movies") | Some("movie") => MediaType::Movies,
        _ => MediaType::Series,
    };
    let client = match AnimeCix::from_env() {
        Ok(c) => c,
        Err(e) => return (StatusCode::SERVICE_UNAVAILABLE, e).into_response(),
    };
    match client.tmdb_to_acix(&req.tmdb_id, mt).await {
        Ok(r) => Json(json!({ "status": r.status, "acix_id": r.acix_id, "body": r.body })).into_response(),
        Err(e) => (StatusCode::BAD_GATEWAY, e).into_response(),
    }
}

async fn acix_translators() -> Response {
    let client = match AnimeCix::from_token_env() {
        Ok(c) => c,
        Err(e) => return (StatusCode::SERVICE_UNAVAILABLE, e).into_response(),
    };
    match client.translators().await {
        Ok(v) => Json(v).into_response(),
        Err(e) => (StatusCode::BAD_GATEWAY, e).into_response(),
    }
}

#[derive(Deserialize)]
struct AcixPublishReq {
    extra: String,
    url: String,
    template: i64,
    title_id: i64,
    #[serde(default)]
    season_num: Option<i64>,
    #[serde(default)]
    episode_num: Option<i64>,
}

async fn acix_publish(Extension(auth): Extension<ApiAuth>, Json(req): Json<AcixPublishReq>) -> Response {
    if let Err(resp) = require_privileged(&auth) {
        return resp;
    }
    let client = match AnimeCix::from_env() {
        Ok(c) => c,
        Err(e) => return (StatusCode::SERVICE_UNAVAILABLE, e).into_response(),
    };
    let up = MixedUpload::new(req.extra, req.url, req.template, req.title_id, req.season_num, req.episode_num);
    match client.multishare_mixed(&up).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => (StatusCode::BAD_GATEWAY, e).into_response(),
    }
}

pub(super) fn base64_decode_bytes(input: &str) -> Result<Vec<u8>, String> {
    const ALPH: [u8; 128] = {
        let mut a = [255u8; 128];
        let chars = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut i = 0;
        while i < chars.len() {
            a[chars[i] as usize] = i as u8;
            i += 1;
        }
        a
    };
    let cleaned: Vec<u8> = input.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    if cleaned.len() % 4 != 0 {
        return Err(format!("invalid length {}", cleaned.len()));
    }
    let mut out: Vec<u8> = Vec::with_capacity(cleaned.len() / 4 * 3);
    let mut i = 0;
    while i < cleaned.len() {
        let c0 = cleaned[i];
        let c1 = cleaned[i + 1];
        let c2 = cleaned[i + 2];
        let c3 = cleaned[i + 3];
        let pad2 = c2 == b'=';
        let pad3 = c3 == b'=';
        let v0 = ALPH[c0 as usize % 128];
        let v1 = ALPH[c1 as usize % 128];
        if c0 > 127 || c1 > 127 || v0 == 255 || v1 == 255 {
            return Err(format!("invalid char at {}", i));
        }
        out.push((v0 << 2) | (v1 >> 4));
        if !pad2 {
            if c2 > 127 || ALPH[c2 as usize] == 255 {
                return Err(format!("invalid char at {}", i + 2));
            }
            let v2 = ALPH[c2 as usize];
            out.push((v1 << 4) | (v2 >> 2));
            if !pad3 {
                if c3 > 127 || ALPH[c3 as usize] == 255 {
                    return Err(format!("invalid char at {}", i + 3));
                }
                let v3 = ALPH[c3 as usize];
                out.push((v2 << 6) | v3);
            }
        }
        i += 4;
    }
    Ok(out)
}

#[cfg(test)]
mod tests {

    #[test]
    fn detailed_anime_names_the_slug_name_and_episode() {
        let anime = ChannelAnime { mal_id: 5081, name: "Bakemonogatari".into(), slug: "bakemonogatari".into() };
        let body = detailed_anime_body(9_007_199_254_740_993, Some(3), Some(anime.clone())).unwrap();
        assert_eq!(
            body,
            json!({
                "job_id": "9007199254740993",
                "anime_slug": "bakemonogatari",
                "anime_name": "Bakemonogatari",
                "episode": 3,
            })
        );
        assert!(detailed_anime_body(1, None, Some(anime)).is_err());
        assert!(detailed_anime_body(1, Some(3), None).is_err());
    }

    // Every asset the page loads gets the version, and nothing else in the page is touched — the
    // bare path appears once per tag, so a miss here would silently leave that file cacheable.
    #[test]
    fn the_subs_page_asks_for_this_builds_assets() {
        let page = versioned_subs_page(SUBS_HTML, "abc");
        for asset in ["/subs/ass.js", "/subs/render.js", "/subs/app.js", "/subs/manifest.webmanifest", "/console.css", "/console.js"] {
            assert!(page.contains(&format!("\"{asset}?v=abc\"")), "{asset}");
            assert!(!page.contains(&format!("\"{asset}\"")), "{asset}");
        }
        assert_eq!(page.len(), SUBS_HTML.len() + 6 * "?v=abc".len());
    }

    use super::*;

    // Node tokens share the token file with every other kind, so the parser has to keep the three
    // line shapes apart: a plain token, a server-bound one, and a node-bound one.
    #[test]
    fn the_token_file_keeps_link_local_and_plain_tokens_apart() {
        let entries = parse_token_file(
            "; PNwitch (added 1)\n\
             aaaa\n\
             ; console (added 2)\n\
             bbbb|local|1234\n\
             ; osaka box (added 3)\n\
             cccc|link|mini-osaka\n",
        );
        let plain = entries.get("aaaa").expect("plain token missing");
        assert_eq!(plain.local_server_id, None);
        assert_eq!(plain.link_node, None);
        assert_eq!(plain.label.as_deref(), Some("PNwitch"));

        let local = entries.get("bbbb").expect("local token missing");
        assert_eq!(local.local_server_id, Some(1234));
        assert_eq!(local.link_node, None);

        let link = entries.get("cccc").expect("link token missing");
        assert_eq!(link.local_server_id, None);
        assert_eq!(link.link_node.as_deref(), Some("mini-osaka"));
        // No fourth field: every token minted before the field existed belongs to a CPU box.
        assert_eq!(link.link_purpose, NodePurpose::Cpu);
    }

    // The fourth field is what keeps a GPU preset off a machine without one. It has to come from
    // the token rather than from the node, so a node cannot widen what it is offered.
    #[test]
    fn a_link_tokens_fourth_field_is_the_nodes_purpose() {
        let entries = parse_token_file(
            "aaaa|link|mini-gpu|gpu
             bbbb|link|mini-cpu|cpu
             cccc|link|mini-any|both
             dddd|link|mini-typo|gpus
",
        );
        assert_eq!(entries["aaaa"].link_purpose, NodePurpose::Gpu);
        assert_eq!(entries["bbbb"].link_purpose, NodePurpose::Cpu);
        assert_eq!(entries["cccc"].link_purpose, NodePurpose::Both);
        // A typo must narrow rather than widen: reading it as "anything" would put GPU work on a
        // box chosen by a misspelling.
        assert_eq!(entries["dddd"].link_purpose, NodePurpose::Cpu);
        // The node name is still the node name whatever follows it.
        assert_eq!(entries["aaaa"].link_node.as_deref(), Some("mini-gpu"));
    }

    // A node token must not be mistaken for a server-bound one: `require_local` gates the git
    // endpoints, and a node has no business there.
    #[test]
    fn a_link_token_is_not_a_local_token() {
        let entries = parse_token_file("dddd|link|mini-a\n");
        assert_eq!(entries["dddd"].local_server_id, None);
    }

    // Privilege is a field now, not the `PNwitch` label the operator-only routes used to match on.
    // A label is a note somebody writes for themselves; renaming it silently took the access away,
    // and typing it by accident silently handed it out.
    #[test]
    fn privilege_is_the_trailing_field_and_not_the_label() {
        let entries = parse_token_file(
            "; PNwitch (added 1)\n\
             aaaa\n\
             ; desk (added 2)\n\
             bbbb|witch\n\
             ; console (added 3)\n\
             cccc|local|1234|witch\n\
             ; console (added 4)\n\
             dddd|local|1234\n",
        );
        // The old label confers nothing on its own any more.
        assert!(!entries["aaaa"].privileged);
        assert_eq!(entries["aaaa"].label.as_deref(), Some("PNwitch"));
        // The marker composes with every line shape, and leaves the kind fields intact.
        assert!(entries["bbbb"].privileged);
        assert_eq!(entries["bbbb"].local_server_id, None);
        assert!(entries["cccc"].privileged);
        assert_eq!(entries["cccc"].local_server_id, Some(1234));
        assert!(!entries["dddd"].privileged);
    }

    // `both` is the only other word that can occupy the last position of a line, and reading it as
    // the privilege marker would hand every dual-purpose node the operator routes.
    #[test]
    fn a_node_never_holds_the_privilege_whatever_its_line_says() {
        let entries = parse_token_file(
            "aaaa|link|mini-any|both\n\
             bbbb|link|mini-odd|cpu|witch\n",
        );
        assert!(!entries["aaaa"].privileged);
        assert_eq!(entries["aaaa"].link_purpose, NodePurpose::Both);
        // Even spelled out, a machine is not a person.
        assert!(!entries["bbbb"].privileged);
        assert_eq!(entries["bbbb"].link_node.as_deref(), Some("mini-odd"));
    }

    fn token_auth(local_server_id: Option<u64>, privileged: bool) -> ApiAuth {
        ApiAuth {
            local_server_id,
            link_node: None,
            link_purpose: NodePurpose::default(),
            privileged,
            account: None,
            token: "aaaa".to_string(),
            session: String::new(),
            token_hash: "hash".to_string(),
            label: None,
        }
    }

    // The three reaches, in the order they take precedence. A privileged local token sees
    // everything rather than one server, because privilege is the wider answer.
    #[test]
    fn reach_is_privilege_then_server_then_self() {
        assert_eq!(token_auth(None, false).reach(), Reach::Own);
        assert_eq!(token_auth(Some(7), false).reach(), Reach::Server(7));
        assert_eq!(token_auth(Some(7), true).reach(), Reach::Everything);
        assert_eq!(token_auth(None, true).reach(), Reach::Everything);
    }

    // The ownership table must never store a live credential, and an account must keep its jobs
    // when the token it enrolled from is rotated or revoked.
    #[test]
    fn an_identity_key_names_the_account_and_never_the_token_itself() {
        let mut auth = token_auth(None, false);
        assert_eq!(auth.identity_key(), "token:hash");
        assert!(!auth.identity_key().contains("aaaa"));
        auth.account = Some("aya".to_string());
        assert_eq!(auth.identity_key(), "acct:aya");
        assert_eq!(auth.kind(), "account");
    }

    // A node renews every lease every ten seconds for as long as it works. Under the default
    // thirty-writes-per-minute limit that alone would start returning 429 and sever the cluster.
    #[test]
    fn link_traffic_is_not_rate_limited() {
        assert!(!should_rate_limit(&Method::POST, "/api/v1/link/lease/42/renew"));
        assert!(!should_rate_limit(&Method::POST, "/api/v1/link/register"));
        assert!(!should_rate_limit(&Method::POST, "/api/v1/link/lease/42/result"));
        // Everything else still is.
        assert!(should_rate_limit(&Method::POST, "/api/v1/jobs/encode"));
        // Including a path that merely mentions the word.
        assert!(should_rate_limit(&Method::POST, "/api/v1/jobs/linkedy"));
    }
}
