//! HTTP face of the always-on server peer. Browsers are thin clients of this API;
//! real peers sync with the embedded Node over iroh, not over HTTP.

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, Result};
use axum::body::Body;
use std::collections::HashMap;
use std::sync::Mutex as StdMutex;
use std::time::{Duration, Instant};

use axum::extract::{DefaultBodyLimit, Multipart, Path as UrlPath, Query, State};
use axum::http::HeaderValue;
use tower_http::set_header::SetResponseHeaderLayer;
use axum::http::{header, HeaderMap, Request, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use memorious_core::api_json::entry_json;
use memorious_core::event::{AudioKind, MediaKind};
use memorious_core::media::{is_mp4_family, normalize_photo, sniff_audio, AudioContainer};
use memorious_core::node::BlobOpenError;
use memorious_core::{Journal, Node};
use serde::{Deserialize, Serialize};

pub mod mcp;
pub mod oauth;
pub mod embed_sweeper;
mod ink;
mod exports;
pub mod eph_relay;
pub mod peer_ping;
pub mod sweeper;
use serde_json::json;

/// The router's actual axum state: a swappable pointer to the current
/// `AppState`, so a reset or a browser-driven re-pair can atomically replace
/// the running server's `Node` — new data dir, new identity, everything —
/// without restarting the process (the old exit-and-wait-for-an-operator
/// design was the reason a reset server couldn't recover itself; see
/// `docs/DEPLOY.md`). Only the handlers that swap it (`reset_device`,
/// `setup_join`) ask for `State<RouterState>` directly; every other handler
/// keeps asking for `State<SharedState>` — an `Arc<AppState>` resolved fresh
/// per request via the `FromRef` impl below — completely unchanged from
/// before this existed.
/// A newtype, not a plain type alias, so `impl FromRef` below is legal
/// (axum's trait + `Arc<...>` are both foreign to this crate — the orphan
/// rules need at least one local type in the `impl`).
#[derive(Clone)]
pub struct RouterState(pub Arc<std::sync::RwLock<Arc<AppState>>>);

/// What an ordinary handler extracts: today's `AppState`, snapshotted at the
/// start of the request. A swap mid-request finishes that request against
/// the old snapshot and the next request sees the new one — never a torn
/// read across the two.
pub type SharedState = Arc<AppState>;

impl axum::extract::FromRef<RouterState> for SharedState {
    fn from_ref(input: &RouterState) -> Self {
        input.0.read().unwrap().clone()
    }
}

pub struct AppState {
    pub node: Node,
    /// Directory of installable app builds served at /downloads (public — it
    /// holds software, never journal data).
    pub downloads_dir: Option<PathBuf>,
    /// Failed-passcode accounting; the default limits unless a test says otherwise.
    pub auth: AuthGuard,
    /// This peer's data directory (`MEMORIOUS_DATA`) — needed only by
    /// `reset_device`, to delete it after shutting the node down.
    pub data_dir: PathBuf,
    /// Pending OAuth authorization codes for the MCP endpoint (in memory, 60s).
    pub oauth_codes: oauth::Codes,
    /// Semantic-search model, on peers configured to run one. Set once at
    /// startup (`with_embedder`); `None` means keyword search only.
    pub embedder: Option<Arc<dyn memorious_core::search::Embedder>>,
    /// Archive downloads being built (see `exports.rs`).
    pub exports: exports::Exports,
    /// The slow status slices, each with when it was made (`status_part`).
    pub status_cache: std::sync::Mutex<HashMap<String, (std::time::Instant, serde_json::Value)>>,
    /// A slice already being computed. Overlapping polls (the header glyph, an open
    /// status page) wait on this instead of each starting a scan of their own.
    status_flight: StdMutex<HashMap<String, tokio::sync::watch::Receiver<Option<Result<Option<serde_json::Value>, String>>>>>,
}

impl AppState {
    pub fn new(node: Node, downloads_dir: Option<PathBuf>, data_dir: PathBuf) -> Self {
        Self {
            node,
            downloads_dir,
            auth: AuthGuard::new(AuthLimits::default()),
            data_dir,
            oauth_codes: Default::default(),
            embedder: None,
            exports: Default::default(),
            status_cache: Default::default(),
            status_flight: Default::default(),
        }
    }

    pub fn with_embedder(mut self, embedder: Arc<dyn memorious_core::search::Embedder>) -> Self {
        self.embedder = Some(embedder);
        self
    }

    fn journal(&self) -> &memorious_core::Journal {
        self.node.journal()
    }
}

/// How many wrong passcodes a client gets before it waits out the window, and
/// the pause every miss costs. The pause is serialized across all clients, so
/// rotating addresses buys nothing: at most one guess per `failure_delay`,
/// from anywhere.
#[derive(Clone, Copy, Debug)]
pub struct AuthLimits {
    pub max_failures: u32,
    pub window: Duration,
    pub failure_delay: Duration,
}

impl Default for AuthLimits {
    fn default() -> Self {
        Self {
            max_failures: 10,
            window: Duration::from_secs(15 * 60),
            failure_delay: Duration::from_millis(250),
        }
    }
}

struct Failures {
    count: u32,
    since: Instant,
}

/// Per-client failed-attempt accounting for the browser passcode. The passcode
/// is the only thing between the internet and the journal, and it may be
/// short, so guessing has to be slow: a client that misses `max_failures`
/// times inside `window` is refused (429, Retry-After) until the window
/// passes; a correct passcode clears its count.
pub struct AuthGuard {
    limits: AuthLimits,
    failures: StdMutex<HashMap<String, Failures>>,
    delay: tokio::sync::Mutex<()>,
}

impl AuthGuard {
    pub fn new(limits: AuthLimits) -> Self {
        Self {
            limits,
            failures: StdMutex::new(HashMap::new()),
            delay: tokio::sync::Mutex::new(()),
        }
    }

    /// Seconds the client still has to wait, if it is locked out.
    pub(crate) fn locked_for(&self, client: &str) -> Option<u64> {
        let mut map = self.failures.lock().unwrap();
        let expired = matches!(map.get(client), Some(f) if f.since.elapsed() >= self.limits.window);
        if expired {
            map.remove(client);
            return None;
        }
        match map.get(client) {
            Some(f) if f.count >= self.limits.max_failures => {
                Some((self.limits.window - f.since.elapsed()).as_secs().max(1))
            }
            _ => None,
        }
    }

    /// Count a miss, then hold the global gate for the delay.
    pub(crate) async fn failed(&self, client: &str) {
        {
            let mut map = self.failures.lock().unwrap();
            let now = Instant::now();
            let window = self.limits.window;
            let f = map
                .entry(client.to_string())
                .or_insert(Failures { count: 0, since: now });
            if now.duration_since(f.since) >= window {
                *f = Failures { count: 0, since: now };
            }
            f.count += 1;
            if map.len() > 10_000 {
                map.retain(|_, f| f.since.elapsed() < window);
            }
        }
        if !self.limits.failure_delay.is_zero() {
            let _gate = self.delay.lock().await;
            tokio::time::sleep(self.limits.failure_delay).await;
        }
    }

    pub(crate) fn succeeded(&self, client: &str) {
        self.failures.lock().unwrap().remove(client);
    }
}

/// The client behind Caddy. The listener is loopback-only, so X-Forwarded-For
/// is always Caddy's own header and can be trusted; without it (tests, a
/// direct local curl) everything is one client.
pub(crate) fn client_key(headers: &HeaderMap) -> String {
    headers
        .get("x-forwarded-for")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(',').next())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "local".into())
}

/// Browser hardening on every response: only our own bundle runs, media and
/// photos come as blobs we fetched ourselves, nothing frames us.
const CSP: &str = "default-src 'self'; script-src 'self'; style-src 'self' 'unsafe-inline'; \
img-src 'self' blob: data:; media-src 'self' blob:; connect-src 'self'; font-src 'self'; \
object-src 'none'; base-uri 'self'; form-action 'self'; frame-ancestors 'none'";

/// Build the full router: /api under bearer auth, static web UI for everything else.
pub fn app(state: RouterState, web_dist: Option<PathBuf>) -> Router {
    let authed = Router::new()
        .route("/capture/text", post(capture_text))
        .route("/capture/photo", post(capture_photo))
        .route("/capture/audio", post(capture_audio))
        .route("/capture/video", post(capture_video))
        .route("/feed", get(feed))
        .route("/media/{hash}", get(media))
        .route("/export", get(export_archive))
        .route("/exports", get(exports::list).post(exports::create))
        .route("/exports/{id}", axum::routing::delete(exports::delete))
        .route("/redact", post(redact))
        .route("/ink", get(ink::months))
        .route("/ink/stream", get(ink::stream))
        .route("/ink/{month}", get(ink::list).post(ink::append))
        .route("/trash", get(trash))
        .route("/search", get(search))
        .route("/search/related", get(search_related))
        .route("/status", get(status))
        .route("/status/{part}", get(status_part))
        .route("/peers/ping", post(ping_peers))
        .route("/peers/required", post(set_peer_required))
        .route("/peers/remove", post(remove_peer))
        .route("/peers/probe", post(probe_peer))
        .route("/network", get(network_info))
        .route("/ephemeral", get(eph_all))
        .route("/ephemeral/{key}", get(eph_get).put(eph_put))
        .route("/network/rotate", post(rotate_network))
        .route("/knocks/accept", post(accept_knock))
        .route("/knocks/reject", post(reject_knock))
        .route("/peers/history", get(peers_history))
        .route("/media/missing", get(missing_media))
        .route("/media/lost", post(mark_media_lost))
        .route("/media/accounting", get(media_accounting))
        .route("/media/gc", post(gc_voice))
        .route("/devices/retire", post(retire_device))
        .route("/isolate", post(isolate))
        .route("/migrate-ink", post(migrate_ink))
        .route("/retention", get(get_retention).post(set_retention))
        .route("/device-name", post(set_device_name))
        .route("/agents", get(list_agents).post(mint_agent))
        .route("/agents/{id}", axum::routing::delete(revoke_agent))
        .route("/net-config", post(set_net_config))
        .route("/passcode", post(change_passcode))
        .route("/master-password/rotate", post(rotate_master_password))
        .route("/master-password/adopt", post(adopt_master_password))
        .route("/reset", post(reset_device))
        .route("/downloads", get(downloads_list))
        .layer(middleware::from_fn_with_state(state.clone(), require_auth))
        .layer(DefaultBodyLimit::max(64 * 1024 * 1024));
    // Unauthenticated: checking a passcode obviously can't require one, and
    // setup/state|passcode|join have their own guard (`ensure_unprovisioned`)
    // that refuses once a passcode exists — see their doc comments.
    let open = Router::new()
        .route("/auth/check", post(auth_check))
        .route("/setup/state", get(setup_state))
        .route("/setup/passcode", post(setup_passcode))
        .route("/setup/join", post(setup_join))
        .route("/setup/join-progress", get(setup_join_progress))
        .route("/setup/join-cancel", post(setup_join_cancel))
        .route("/setup/join-passcode", post(setup_join_passcode))
        .layer(DefaultBodyLimit::max(4 * 1024));
    let api = authed.merge(open).with_state(state.clone());

    let mut app = Router::new()
        .nest("/api", api)
        .route("/mcp", post(mcp::endpoint).get(mcp::not_allowed))
        .route("/export/{id}/{secret}/{name}", get(exports::download))
        .route("/.well-known/oauth-protected-resource", get(oauth::protected_resource))
        .route("/.well-known/oauth-protected-resource/mcp", get(oauth::protected_resource))
        .route("/.well-known/oauth-authorization-server", get(oauth::server_metadata))
        .route("/oauth/register", post(oauth::register).layer(DefaultBodyLimit::max(8 * 1024)))
        .route("/oauth/authorize", get(oauth::authorize_page).post(oauth::authorize_submit))
        .route("/oauth/token", post(oauth::token))
        .with_state(state.clone());
    if let Some(dir) = &state.0.read().unwrap().downloads_dir {
        app = app.nest_service("/downloads", tower_http::services::ServeDir::new(dir));
    }
    if let Some(dist) = web_dist {
        let index = dist.join("index.html");
        app = app.fallback_service(
            tower_http::services::ServeDir::new(&dist)
                .fallback(tower_http::services::ServeFile::new(index)),
        );
    }
    // The page itself (index.html) must be re-checked on every load: without this a browser keeps showing the previous build after a
    // deploy ("the button does nothing"). Hashed assets under /assets are fine either way (their names change with their content).
    app.layer(SetResponseHeaderLayer::if_not_present(
        header::CACHE_CONTROL,
        HeaderValue::from_static("no-cache"),
    ))
    .layer(SetResponseHeaderLayer::if_not_present(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(CSP),
    ))
    .layer(SetResponseHeaderLayer::if_not_present(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    ))
    .layer(SetResponseHeaderLayer::if_not_present(
        header::X_FRAME_OPTIONS,
        HeaderValue::from_static("DENY"),
    ))
    .layer(SetResponseHeaderLayer::if_not_present(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    ))
}

/// Available app builds: name, size, and the public URL to fetch each one.
async fn downloads_list(State(state): State<SharedState>) -> Response {
    let Some(dir) = &state.downloads_dir else {
        return Json(json!({"files": []})).into_response();
    };
    let mut files = Vec::new();
    match std::fs::read_dir(dir) {
        Ok(entries) => {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().to_string();
                if name.starts_with('.') || !entry.path().is_file() {
                    continue;
                }
                let size = entry.metadata().map(|m| m.len()).unwrap_or(0);
                files.push(json!({
                    "name": name,
                    "size": size,
                    "url": format!("/downloads/{name}"),
                }));
            }
        }
        Err(e) => return internal(e.into()),
    }
    files.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
    Json(json!({"files": files})).into_response()
}

// ---- auth ----

fn bearer(headers: &HeaderMap) -> Option<String> {
    headers
        .get(header::AUTHORIZATION)?
        .to_str()
        .ok()?
        .strip_prefix("Bearer ")
        .map(|s| s.trim().to_string())
}

async fn require_auth(
    State(state): State<SharedState>,
    req: Request<Body>,
    next: Next,
) -> Response {
    let client = client_key(req.headers());
    if let Some(secs) = state.auth.locked_for(&client) {
        return too_many(secs);
    }
    match bearer(req.headers()) {
        None => return err(StatusCode::UNAUTHORIZED, "invalid or missing passcode"),
        Some(token) if state.journal().check_passcode(&token).unwrap_or(false) => {
            state.auth.succeeded(&client);
        }
        Some(_) => {
            state.auth.failed(&client).await;
            return err(StatusCode::UNAUTHORIZED, "invalid or missing passcode");
        }
    }
    next.run(req).await
}

pub(crate) fn too_many(retry_after_secs: u64) -> Response {
    (
        StatusCode::TOO_MANY_REQUESTS,
        [(header::RETRY_AFTER, retry_after_secs.to_string())],
        Json(json!({"error": "too many wrong passcodes — try again later"})),
    )
        .into_response()
}

#[derive(Deserialize)]
struct AuthCheck {
    passcode: String,
}

async fn auth_check(
    State(state): State<SharedState>,
    headers: HeaderMap,
    Json(body): Json<AuthCheck>,
) -> Response {
    let client = client_key(&headers);
    if let Some(secs) = state.auth.locked_for(&client) {
        return too_many(secs);
    }
    match state.journal().check_passcode(&body.passcode) {
        Ok(true) => {
            state.auth.succeeded(&client);
            StatusCode::NO_CONTENT.into_response()
        }
        Ok(false) => {
            state.auth.failed(&client).await;
            err(StatusCode::UNAUTHORIZED, "wrong passcode (or none set yet)")
        }
        Err(e) => internal(e),
    }
}

// ---- capture ----

#[derive(Deserialize)]
struct CaptureText {
    text: String,
}

/// New local data: push it to peers about five seconds after the last write (a burst of strokes or captures becomes one
/// push), instead of leaving it for the next scheduled ping. The Peers page shows the pending push.
pub(crate) fn nudge_sync(state: &SharedState) {
    nudge_sync_after(state, std::time::Duration::from_secs(5));
}

/// [`nudge_sync`] with its own delay (ephemeral state is pushed sooner than captures).
pub(crate) fn nudge_sync_after(state: &SharedState, delay: std::time::Duration) {
    let gen = state.node.nudge_begin(delay);
    let st = state.clone();
    tokio::spawn(async move {
        tokio::time::sleep(delay).await;
        if st.node.nudge_take(gen) {
            let _ = st.node.sync_saved_peers().await;
        }
    });
}

async fn capture_text(
    State(state): State<SharedState>,
    Json(body): Json<CaptureText>,
) -> Response {
    if body.text.trim().is_empty() {
        return err(StatusCode::BAD_REQUEST, "empty text");
    }
    match state.journal().capture_text(&body.text) {
        Ok(e) => {
            nudge_sync(&state);
            Json(entry_json(&e)).into_response()
        }
        Err(e) => internal(e),
    }
}

async fn read_upload(mut multipart: Multipart) -> Result<Vec<u8>> {
    while let Some(field) = multipart.next_field().await? {
        if field.name() == Some("file") || field.file_name().is_some() {
            return Ok(field.bytes().await?.to_vec());
        }
    }
    anyhow::bail!("no file field in upload");
}

async fn capture_photo(State(state): State<SharedState>, multipart: Multipart) -> Response {
    let bytes = match read_upload(multipart).await {
        Ok(b) => b,
        Err(e) => return err(StatusCode::BAD_REQUEST, &format!("{e:#}")),
    };
    let jpeg = match tokio::task::spawn_blocking(move || normalize_photo(&bytes)).await {
        Ok(Ok(j)) => j,
        Ok(Err(e)) => return err(StatusCode::UNPROCESSABLE_ENTITY, &format!("{e:#}")),
        Err(e) => return internal(e.into()),
    };
    match state.node.capture_blob_with_intent(MediaKind::Photo, jpeg, true).await {
        Ok(e) => {
            nudge_sync(&state);
            Json(entry_json(&e)).into_response()
        }
        Err(e) => internal(e),
    }
}

#[derive(Deserialize)]
struct AudioParams {
    /// "voice" (default) | "music" — decided at capture, see
    /// crates/core/src/retention.rs.
    kind: Option<String>,
}

async fn capture_audio(
    State(state): State<SharedState>,
    Query(p): Query<AudioParams>,
    multipart: Multipart,
) -> Response {
    let audio_kind = match p.kind.as_deref() {
        None => AudioKind::Voice,
        Some(k) => match AudioKind::parse(k) {
            Some(k) => k,
            None => return err(StatusCode::BAD_REQUEST, "kind must be voice or music"),
        },
    };
    let bytes = match read_upload(multipart).await {
        Ok(b) => b,
        Err(e) => return err(StatusCode::BAD_REQUEST, &format!("{e:#}")),
    };
    let m4a = match sniff_audio(&bytes) {
        AudioContainer::Mp4 => bytes,
        AudioContainer::Webm | AudioContainer::Ogg => {
            match transcode_to_m4a(bytes).await {
                Ok(b) => b,
                Err(e) => return err(StatusCode::UNPROCESSABLE_ENTITY, &format!("transcode: {e:#}")),
            }
        }
        AudioContainer::Unknown => {
            return err(StatusCode::UNPROCESSABLE_ENTITY, "unrecognized audio container")
        }
    };
    match state.node.capture_audio_with_intent(m4a, audio_kind, true).await {
        Ok(e) => {
            nudge_sync(&state);
            Json(entry_json(&e)).into_response()
        }
        Err(e) => internal(e),
    }
}

/// Probe every known peer: reachable = the ordinary sync handshake answered
/// (crates/core: Node::ping_peers). Cheap when converged; heals when behind.
async fn ping_peers(State(state): State<SharedState>) -> Response {
    match state.node.ping_peers(memorious_core::node::REACH_BUDGET).await {
        Ok(pings) => Json(json!({ "pings": pings })).into_response(),
        Err(e) => internal(e),
    }
}

async fn capture_video(State(state): State<SharedState>, multipart: Multipart) -> Response {
    let bytes = match read_upload(multipart).await {
        Ok(b) => b,
        Err(e) => return err(StatusCode::BAD_REQUEST, &format!("{e:#}")),
    };
    // Canonical video is H.264/AAC MP4. Browsers paste/drag mp4-family files
    // (mp4/mov) straight through; webm screen-recordings get transcoded.
    let mp4 = if is_mp4_family(&bytes) {
        bytes
    } else if bytes.starts_with(&[0x1A, 0x45, 0xDF, 0xA3]) {
        match transcode_to_mp4_video(bytes).await {
            Ok(b) => b,
            Err(e) => return err(StatusCode::UNPROCESSABLE_ENTITY, &format!("transcode: {e:#}")),
        }
    } else {
        return err(StatusCode::UNPROCESSABLE_ENTITY, "unrecognized video container");
    };
    // No enrichment engine for video: capture without the will-enrich flag so
    // peers don't hold a grace period for an annotation that never comes.
    match state.node.capture_blob(MediaKind::Video, mp4).await {
        Ok(e) => {
            nudge_sync(&state);
            Json(entry_json(&e)).into_response()
        }
        Err(e) => internal(e),
    }
}

/// A tempdir for plaintext media passing through subprocess pipelines
/// (ffmpeg/whisper/tesseract): 0700, and every file is zero-overwritten
/// before removal so plaintext doesn't linger on disk. Best-effort — the
/// journal's own stores are encrypted; this covers the scratch space.
pub(crate) struct ScrubDir(tempfile::TempDir);

impl ScrubDir {
    pub(crate) fn new() -> Result<Self> {
        let dir = tempfile::tempdir()?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700))?;
        }
        Ok(Self(dir))
    }

    pub(crate) fn path(&self) -> &std::path::Path {
        self.0.path()
    }
}

impl Drop for ScrubDir {
    fn drop(&mut self) {
        let Ok(entries) = std::fs::read_dir(self.0.path()) else { return };
        for entry in entries.flatten() {
            let Ok(meta) = entry.metadata() else { continue };
            if !meta.is_file() {
                continue;
            }
            if let Ok(mut f) = std::fs::OpenOptions::new().write(true).open(entry.path()) {
                use std::io::Write;
                let zeros = [0u8; 8192];
                let mut remaining = meta.len();
                while remaining > 0 {
                    let n = remaining.min(zeros.len() as u64) as usize;
                    if f.write_all(&zeros[..n]).is_err() {
                        break;
                    }
                    remaining -= n as u64;
                }
                let _ = f.sync_all();
            }
        }
    }
}

/// Browser MediaRecorder often yields webm/opus (Chrome) — one stored format means
/// transcoding to AAC/m4a here, via the system ffmpeg.
async fn transcode_to_m4a(input: Vec<u8>) -> Result<Vec<u8>> {
    let dir = ScrubDir::new()?;
    let in_path = dir.path().join("in");
    let out_path = dir.path().join("out.m4a");
    tokio::fs::write(&in_path, &input).await?;
    let output = tokio::process::Command::new("ffmpeg")
        .args(["-y", "-i"])
        .arg(&in_path)
        .args(["-vn", "-c:a", "aac", "-b:a", "96k"])
        .arg(&out_path)
        .output()
        .await
        .context("run ffmpeg (is it installed?)")?;
    if !output.status.success() {
        anyhow::bail!("ffmpeg failed: {}", String::from_utf8_lossy(&output.stderr));
    }
    Ok(tokio::fs::read(&out_path).await?)
}

/// Same idea for video: webm (Chrome screen/tab recordings) → H.264/AAC MP4.
async fn transcode_to_mp4_video(input: Vec<u8>) -> Result<Vec<u8>> {
    let dir = ScrubDir::new()?;
    let in_path = dir.path().join("in");
    let out_path = dir.path().join("out.mp4");
    tokio::fs::write(&in_path, &input).await?;
    let output = tokio::process::Command::new("ffmpeg")
        .args(["-y", "-i"])
        .arg(&in_path)
        .args(["-c:v", "libx264", "-preset", "fast", "-c:a", "aac", "-b:a", "96k", "-movflags", "+faststart"])
        .arg(&out_path)
        .output()
        .await
        .context("run ffmpeg (is it installed?)")?;
    if !output.status.success() {
        anyhow::bail!("ffmpeg failed: {}", String::from_utf8_lossy(&output.stderr));
    }
    Ok(tokio::fs::read(&out_path).await?)
}

// ---- reading ----

#[derive(Deserialize)]
struct FeedParams {
    /// Return entries strictly older than this recorded_at (ms).
    before: Option<i64>,
    limit: Option<usize>,
}


async fn feed(State(state): State<SharedState>, Query(p): Query<FeedParams>) -> Response {
    let limit = p.limit.unwrap_or(50).min(500);
    let annotations = state.journal().annotations().unwrap_or_default();
    match state.journal().list() {
        Ok(mut entries) => {
            entries.reverse(); // list() is oldest-first
            let page: Vec<_> = entries
                .iter()
                .filter(|e| p.before.map(|b| e.recorded_at < b).unwrap_or(true))
                .take(limit)
                .map(|e| {
                    let mut v = entry_json(e);
                    if let Some(text) = annotations.get(&e.event_id) {
                        if !text.is_empty() {
                            v["annotation"] = text.clone().into();
                        }
                    }
                    v
                })
                .collect();
            let next_before = page.last().and_then(|e| e["recorded_at"].as_i64());
            Json(json!({"entries": page, "next_before": next_before})).into_response()
        }
        Err(e) => internal(e),
    }
}

async fn media(State(state): State<SharedState>, UrlPath(hash): UrlPath<String>) -> Response {
    // One decrypted chunk in flight, not the whole file. The feed fires a
    // GET per mounted photo/audio/video; buffering each one is what crossed
    // the 192MB cgroup.
    let opened = match state.node.open_blob(&hash).await {
        Ok(opened) => opened,
        Err(BlobOpenError::Unreferenced) => {
            return err(StatusCode::NOT_FOUND, "no entry references this media");
        }
        Err(BlobOpenError::Unavailable(e)) => {
            return err(StatusCode::NOT_FOUND, &format!("blob unavailable: {e:#}"));
        }
    };
    let content_type = match opened.kind {
        MediaKind::Photo => "image/jpeg",
        MediaKind::Audio => "audio/mp4",
        MediaKind::Video => "video/mp4",
    };
    Response::builder()
        .header(header::CONTENT_TYPE, content_type)
        .header(header::CONTENT_LENGTH, opened.len.to_string())
        .header(header::CACHE_CONTROL, "private, max-age=31536000, immutable")
        .body(Body::from_stream(opened.plaintext))
        .expect("media response")
}

#[derive(Deserialize)]
struct ExportParams {
    /// `jsonl` (default) or `json`.
    format: Option<String>,
    /// `0` leaves the media out (events + schema + manifest only).
    media: Option<String>,
}

/// `GET /api/export?format=jsonl|json&media=1|0` — the lossless archive (`memorious_core::export_archive`) as a zip:
/// every event as JSON, the JSON Schemas, decrypted media. Built into an anonymous temp file (media is streamed through,
/// never held in memory) and then streamed back, so a big journal costs disk, not RSS.
async fn export_archive(State(state): State<SharedState>, Query(p): Query<ExportParams>) -> Response {
    use memorious_core::export_archive::{export_archive, stamp, ArchiveOpts, EventsEncoding, ZipSink};
    use std::io::{Seek, SeekFrom};
    let events = match p.format.as_deref() {
        None | Some("jsonl") => EventsEncoding::Jsonl,
        Some("json") => EventsEncoding::Json,
        Some(other) => return err(StatusCode::BAD_REQUEST, &format!("format must be jsonl or json, got {other:?}")),
    };
    let media = !matches!(p.media.as_deref(), Some("0" | "false"));
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0);
    let name = format!("memorious-archive-{}", stamp(now));
    let result: anyhow::Result<std::fs::File> = async {
        let file = tempfile::tempfile()?;
        let mut sink = ZipSink::new(file, &name);
        export_archive(&state.node, &mut sink, ArchiveOpts { events, media, progress: None }, now).await?;
        let mut file = sink.finish()?;
        file.seek(SeekFrom::Start(0))?;
        Ok(file)
    }
    .await;
    let file = match result {
        Ok(f) => f,
        Err(e) => return internal(e),
    };
    let len = file.metadata().map(|m| m.len()).unwrap_or(0);
    let stream = tokio_util::io::ReaderStream::new(tokio::fs::File::from_std(file));
    Response::builder()
        .header(header::CONTENT_TYPE, "application/zip")
        .header(header::CONTENT_LENGTH, len.to_string())
        .header(header::CONTENT_DISPOSITION, format!("attachment; filename=\"{name}.zip\""))
        .header(header::CACHE_CONTROL, "no-store")
        .body(Body::from_stream(stream))
        .expect("export response")
}

#[derive(Deserialize)]
struct RedactBody {
    event_id: String,
}

async fn redact(State(state): State<SharedState>, Json(body): Json<RedactBody>) -> Response {
    match state.journal().redact(&body.event_id) {
        Ok(_) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => err(StatusCode::BAD_REQUEST, &format!("{e:#}")),
    }
}

async fn trash(State(state): State<SharedState>) -> Response {
    match state.journal().trash() {
        Ok(entries) => {
            let mut entries = entries;
            entries.reverse();
            Json(json!({"entries": entries.iter().map(entry_json).collect::<Vec<_>>()}))
                .into_response()
        }
        Err(e) => internal(e),
    }
}

#[derive(Deserialize)]
struct SearchParams {
    q: String,
}

async fn search(State(state): State<SharedState>, Query(p): Query<SearchParams>) -> Response {
    let st = state.clone();
    let q = p.q.clone();
    let res = tokio::task::spawn_blocking(move || {
        search_entries(st.journal(), st.embedder.as_deref(), &q, &q, usize::MAX)
    })
    .await;
    match res.unwrap_or_else(|e| Err(e.into())) {
        Ok(entries) => Json(json!({"entries": entries})).into_response(),
        Err(e) => internal(e),
    }
}

/// Words from the journal near `q` in meaning. Empty on peers with no embedder.
async fn search_related(State(state): State<SharedState>, Query(p): Query<SearchParams>) -> Response {
    let st = state.clone();
    let res = tokio::task::spawn_blocking(move || match st.embedder.as_deref() {
        Some(e) => memorious_core::search::related_terms(&st.journal().store, e, &p.q, 8),
        None => Ok(Vec::new()),
    })
    .await;
    match res.unwrap_or_else(|e| Err(e.into())) {
        Ok(w) => Json(json!({"related": w.into_iter().map(|(word, similarity)| json!({"word": word, "similarity": similarity})).collect::<Vec<_>>()})).into_response(),
        Err(e) => internal(e),
    }
}

use memorious_core::mcp::search_entries;

async fn status(State(state): State<SharedState>) -> Response {
    // The whole status is the slices merged: each one cached and run off the request thread (an old page that polls this must not
    // pin the server's runtime with log scans).
    let mut out = serde_json::Map::new();
    for part in STATUS_PARTS {
        match status_slice(&state, part).await {
            Ok(Some(serde_json::Value::Object(m))) => out.extend(m),
            Ok(_) => {}
            Err(e) => return internal(e),
        }
    }
    Json(serde_json::Value::Object(out)).into_response()
}

const STATUS_PARTS: [&str; 8] = ["core", "health", "peers", "newest", "timeline", "trash", "media", "storage"];

fn status_ttl(part: &str) -> Duration {
    match part {
        "timeline" | "trash" | "media" | "storage" | "newest" => Duration::from_secs(15),
        "peers" | "health" => Duration::from_secs(2),
        _ => Duration::ZERO,
    }
}

fn drop_cached_status(state: &SharedState, parts: &[&str]) {
    let mut cache = state.status_cache.lock().unwrap();
    for part in parts {
        cache.remove(*part);
    }
}

fn cached_status(state: &SharedState, part: &str) -> Option<serde_json::Value> {
    let ttl = status_ttl(part);
    if ttl.is_zero() {
        return None;
    }
    let cache = state.status_cache.lock().unwrap();
    let (at, v) = cache.get(part)?;
    (at.elapsed() < ttl).then(|| v.clone())
}

/// One status slice, from the short-lived cache when fresh.
///
/// Sync slices run on a blocking thread via `status_part_sync` — not `Handle::block_on`
/// of the async method, which occupied a blocking-pool thread per poll and, under a
/// burst, a glibc arena per thread. `peers` and `media` await the endpoint, so they
/// stay on the runtime. A burst of the same slice shares one computation.
async fn status_slice(state: &SharedState, part: &str) -> Result<Option<serde_json::Value>> {
    if let Some(v) = cached_status(state, part) {
        return Ok(Some(v));
    }
    // The lock must not be held across an await (the future has to be Send).
    enum Flight {
        Lead(tokio::sync::watch::Sender<Option<Result<Option<serde_json::Value>, String>>>),
        Follow(tokio::sync::watch::Receiver<Option<Result<Option<serde_json::Value>, String>>>),
    }
    let flight = {
        let mut flights = state.status_flight.lock().unwrap();
        if let Some(rx) = flights.get(part) {
            Flight::Follow(rx.clone())
        } else {
            let (tx, rx) = tokio::sync::watch::channel(None);
            flights.insert(part.to_string(), rx);
            Flight::Lead(tx)
        }
    };
    match flight {
        Flight::Follow(mut rx) => loop {
            let ready = rx.borrow().clone();
            if let Some(ready) = ready {
                return ready.map_err(|e| anyhow::anyhow!(e));
            }
            if rx.changed().await.is_err() {
                anyhow::bail!("status {part} was dropped");
            }
        },
        Flight::Lead(tx) => {
            let result = compute_status(state, part).await;
            let shared = match &result {
                Ok(v) => Ok(v.clone()),
                Err(e) => Err(format!("{e:#}")),
            };
            if let (Ok(Some(v)), false) = (&result, status_ttl(part).is_zero()) {
                state.status_cache.lock().unwrap().insert(part.to_string(), (Instant::now(), v.clone()));
            }
            let _ = tx.send(Some(shared));
            state.status_flight.lock().unwrap().remove(part);
            result
        }
    }
}

async fn compute_status(state: &SharedState, part: &str) -> Result<Option<serde_json::Value>> {
    let st = state.clone();
    let p = part.to_string();
    match part {
        // These await the endpoint (live paths, blob store). The sqlite they do is a count, not a log decode.
        "peers" | "media" => st.node.status_part(&p).await,
        _ => tokio::task::spawn_blocking(move || st.node.status_part_sync(&p))
            .await
            .map_err(|e| anyhow::anyhow!("status {part}: {e}"))?,
    }
}

/// `GET /api/status/{part}` — one slice of the status (see core `Node::status_part`): `core`, `health`, `peers`, `newest`, `timeline`,
/// `trash`, `media`, `storage`. The page asks for the cheap ones first and fills in the slow ones as they arrive. The slow slices (they
/// scan the log, the blob store or the disk) run on a blocking thread and are kept for a few seconds, so a page that polls cannot pile up work.
async fn status_part(State(state): State<SharedState>, UrlPath(part): UrlPath<String>) -> Response {
    match status_slice(&state, &part).await {
        Ok(Some(v)) => Json(v).into_response(),
        Ok(None) => err(StatusCode::NOT_FOUND, "no such status part"),
        Err(e) => internal(e),
    }
}

/// `GET /api/peers/history` — per known peer, the last 7 days of alive slots (ours, theirs) and failed-contact slots, as
/// runs of absolute 5-minute slot numbers (see core `alive.rs`).
async fn peers_history(State(state): State<SharedState>) -> Response {
    match state.node.peers_history().await {
        Ok(v) => Json(v).into_response(),
        Err(e) => internal(e),
    }
}

#[derive(Deserialize)]
struct DeviceNameBody {
    device_id: String,
    name: String,
}

#[derive(Deserialize)]
struct PeerRequiredBody {
    endpoint_id: String,
    required: bool,
}

/// Mark a peer required (the default) or optional for this device's health
/// light. A local preference — never synced.
async fn set_peer_required(
    State(state): State<SharedState>,
    Json(body): Json<PeerRequiredBody>,
) -> Response {
    match state.journal().set_peer_required(&body.endpoint_id, body.required) {
        Ok(()) => {
            // The health light and the peer row are cached for a couple of seconds; a toggle has to show up on the next read.
            drop_cached_status(&state, &["peers", "health"]);
            Json(json!({"ok": true})).into_response()
        }
        Err(e) => err(StatusCode::BAD_REQUEST, &format!("{e:#}")),
    }
}

#[derive(Deserialize)]
struct RotateBody {
    members: Option<Vec<String>>,
}

#[derive(Deserialize)]
struct EndpointBody {
    endpoint_id: String,
}

/// `POST /api/knocks/accept {endpoint_id}` — the owner tapped accept: let that device in (trust.rs).
async fn accept_knock(State(state): State<SharedState>, Json(body): Json<EndpointBody>) -> Response {
    match state.node.accept_knock(&body.endpoint_id) {
        Ok(()) => Json(json!({"ok": true})).into_response(),
        Err(e) => internal(e),
    }
}

/// `POST /api/knocks/reject {endpoint_id}` — turn a knock away (it may knock again).
async fn reject_knock(State(state): State<SharedState>, Json(body): Json<EndpointBody>) -> Response {
    match state.node.reject_knock(&body.endpoint_id) {
        Ok(()) => Json(json!({"ok": true})).into_response(),
        Err(e) => internal(e),
    }
}

/// `POST /api/peers/probe {endpoint_id}` — try every way of reaching a peer, one at a time, and say what each found and did (Debug network).
/// Takes up to ~40 s when nothing answers. `{report, text}`: the structured report and the same thing as plain text.
async fn probe_peer(State(state): State<SharedState>, Json(body): Json<EndpointBody>) -> Response {
    match state.node.probe_peer(&body.endpoint_id).await {
        Ok(report) => Json(json!({ "text": report.to_text(), "report": report })).into_response(),
        Err(e) => internal(e),
    }
}

// ---- ephemeral shared state (ephemeral.rs): kept in step across peers, never in the event log ----

fn eph_json(i: &memorious_core::ephemeral::EphItem, me: &str) -> serde_json::Value {
    json!({ "key": i.key, "device": i.device, "at_ms": i.at_ms, "value": i.value, "mine": i.device == me })
}

/// `GET /api/ephemeral` — every live key.
async fn eph_all(State(state): State<SharedState>) -> Response {
    let me = state.journal().device_id().to_string();
    match state.journal().eph_all() {
        Ok(items) => Json(json!({ "items": items.iter().map(|i| eph_json(i, &me)).collect::<Vec<_>>() })).into_response(),
        Err(e) => internal(e),
    }
}

/// `GET /api/ephemeral/{key}` — one key: `{key, device, at_ms, value, mine}`, or `{item: null}`.
async fn eph_get(State(state): State<SharedState>, axum::extract::Path(key): axum::extract::Path<String>) -> Response {
    let me = state.journal().device_id().to_string();
    match state.journal().eph_get(&key) {
        Ok(Some(i)) => Json(json!({ "item": eph_json(&i, &me) })).into_response(),
        Ok(None) => Json(json!({ "item": null })).into_response(),
        Err(e) => internal(e),
    }
}

/// `PUT /api/ephemeral/{key}` with a JSON value — writes it here and pushes it to the other peers a moment later.
async fn eph_put(State(state): State<SharedState>, axum::extract::Path(key): axum::extract::Path<String>, Json(value): Json<serde_json::Value>) -> Response {
    let me = state.journal().device_id().to_string();
    match state.journal().eph_set(&key, value) {
        Ok(i) => {
            nudge_sync_after(&state, std::time::Duration::from_secs(2));
            Json(json!({ "item": eph_json(&i, &me) })).into_response()
        }
        Err(e) => err(StatusCode::BAD_REQUEST, &format!("{e:#}")),
    }
}

/// `GET /api/network` — how big the network is as the log knows it and how far the latest rotation has got (`waiting`: old endpoints
/// whose devices have not moved yet; they are dialled there until they do).
async fn network_info(State(state): State<SharedState>) -> Response {
    match state.journal().network_info() {
        Ok(info) => Json(info).into_response(),
        Err(e) => internal(e),
    }
}

/// `POST /api/network/rotate` — move every device that is let in to a new door secret and a new endpoint key. Whoever is not let in
/// (removed, never accepted) is not told and cannot find the others.
///
/// Body `{"members": [endpoint ids]}` keeps only those peers (this device always stays); the others are dropped. No body keeps everyone.
async fn rotate_network(State(state): State<SharedState>, body: Option<Json<RotateBody>>) -> Response {
    let result = match body.and_then(|Json(b)| b.members) {
        Some(keep) => state.node.rotate_network_keeping(&keep).await,
        None => state.node.rotate_network().await,
    };
    match result {
        Ok(n) => Json(json!({ "ok": true, "members": n })).into_response(),
        Err(e) => internal(e),
    }
}

/// `POST /api/peers/remove {endpoint_id}` — forget a peer entirely; if it syncs with us again it is a first knock.
async fn remove_peer(State(state): State<SharedState>, Json(body): Json<EndpointBody>) -> Response {
    match state.node.remove_peer(&body.endpoint_id) {
        Ok(()) => Json(json!({"ok": true})).into_response(),
        Err(e) => internal(e),
    }
}

/// `GET /api/setup/join-progress` — while a join waits for the other device's owner to accept it: `{progress: {code, since_ms}}`
/// (the code to compare with the knock on that device), else `{progress: null}`.
async fn setup_join_progress() -> Response {
    Json(json!({ "progress": memorious_core::node::join_progress(), "job": job_json() })).into_response()
}

/// `GET /api/media/missing` — blobs this device still waits for (each with its capture), and those already declared lost.
async fn missing_media(State(state): State<SharedState>) -> Response {
    match (state.node.missing_media().await, state.journal().lost_media()) {
        (Ok(missing), Ok(lost)) => Json(json!({"missing": missing, "lost": lost})).into_response(),
        (Err(e), _) | (_, Err(e)) => internal(e),
    }
}

#[derive(Deserialize)]
struct MediaLostBody {
    hash: String,
    reason: Option<String>,
}

/// `POST /api/media/lost {hash, reason?}` — declare a referenced blob lost for good (a synced `media_lost` event).
async fn mark_media_lost(State(state): State<SharedState>, Json(body): Json<MediaLostBody>) -> Response {
    match state.journal().mark_media_lost(&body.hash, body.reason.as_deref()) {
        Ok(ev) => Json(json!({"ok": true, "new": ev.is_some()})).into_response(),
        Err(e) => err(StatusCode::BAD_REQUEST, &format!("{e:#}")),
    }
}

/// `GET /api/media/accounting` — every referenced media file not declared lost: who made it, when, and for each device of the
/// network whether it has it, lacks it, released it or has not said; plus the verdict (held / nowhere / unknown).
async fn media_accounting(State(state): State<SharedState>) -> Response {
    match state.node.media_accounting().await {
        Ok(items) => Json(json!({"items": items, "self": state.journal().device_id()})).into_response(),
        Err(e) => internal(e),
    }
}

#[derive(Deserialize)]
struct GcBody {
    /// "oldest", "now", or unix ms.
    from: serde_json::Value,
    to: serde_json::Value,
    /// Only count what would go, change nothing.
    #[serde(default)]
    dry_run: bool,
}

fn gc_bound(v: &serde_json::Value) -> Option<memorious_core::release::GcBound> {
    use memorious_core::release::GcBound;
    match v {
        serde_json::Value::String(s) if s == "oldest" => Some(GcBound::Oldest),
        serde_json::Value::String(s) if s == "now" => Some(GcBound::Now),
        serde_json::Value::Number(n) => n.as_i64().map(GcBound::At),
        _ => None,
    }
}

/// `POST /api/media/gc {from, to, dry_run?}` — release this device's voice notes (not music, photos or video) recorded between
/// `from` and `to` ("oldest", "now" or unix ms): publishes `blobs_released`, so peers stop asking this device for them. The
/// entries and transcripts stay. With `dry_run` it only says how many would go.
async fn gc_voice(State(state): State<SharedState>, Json(body): Json<GcBody>) -> Response {
    let (Some(from), Some(to)) = (gc_bound(&body.from), gc_bound(&body.to)) else {
        return err(StatusCode::BAD_REQUEST, "from/to must be \"oldest\", \"now\" or a time in ms");
    };
    if body.dry_run {
        let now = memorious_core::store::now_ms();
        return match (state.journal().voice_blob_hashes_between(from.ms(now), to.ms(now)), state.journal().released_by_self()) {
            (Ok(hashes), Ok(already)) => {
                let new = hashes.iter().filter(|h| !already.contains(*h)).count();
                Json(json!({"released": new, "already": hashes.len() - new, "dry_run": true})).into_response()
            }
            (Err(e), _) | (_, Err(e)) => internal(e),
        };
    }
    match state.node.gc_voice(from, to) {
        Ok(report) => {
            nudge_sync(&state);
            Json(report).into_response()
        }
        Err(e) => internal(e),
    }
}

#[derive(Deserialize)]
struct RetireBody {
    device_id: String,
}

/// `POST /api/devices/retire {device_id}` — the network stops counting this device when it asks who still has a file (a synced
/// decision: use it for a device that is gone for good).
async fn retire_device(State(state): State<SharedState>, Json(body): Json<RetireBody>) -> Response {
    match state.journal().retire_device(&body.device_id) {
        Ok(new) => {
            nudge_sync(&state);
            Json(json!({"ok": true, "new": new})).into_response()
        }
        Err(e) => internal(e),
    }
}

#[derive(Deserialize)]
struct AgentBody {
    name: String,
}

/// Mint an MCP-over-QUIC agent ticket. The only place the key is ever shown.
async fn mint_agent(State(state): State<SharedState>, Json(body): Json<AgentBody>) -> Response {
    let name = body.name.trim();
    if name.is_empty() {
        return err(StatusCode::BAD_REQUEST, "name must not be empty");
    }
    match state.node.mint_agent_ticket(name).await {
        Ok(ticket) => Json(json!({"ticket": ticket})).into_response(),
        Err(e) => internal(e),
    }
}

async fn list_agents(State(state): State<SharedState>) -> Response {
    match state.node.agent_keys() {
        Ok(keys) => Json(keys).into_response(),
        Err(e) => internal(e),
    }
}

async fn revoke_agent(State(state): State<SharedState>, UrlPath(id): UrlPath<String>) -> Response {
    match state.node.revoke_agent_key(&id) {
        Ok(()) => Json(json!({"ok": true})).into_response(),
        Err(e) => internal(e),
    }
}

async fn set_device_name(
    State(state): State<SharedState>,
    Json(body): Json<DeviceNameBody>,
) -> Response {
    match state.journal().set_device_name(&body.device_id, &body.name) {
        Ok(_) => Json(json!({"ok": true})).into_response(),
        Err(e) => err(StatusCode::BAD_REQUEST, &format!("{e:#}")),
    }
}

/// Store the (per-device) network config. Applied on the next restart —
/// the running endpoint keeps its current relays.
async fn set_net_config(
    State(state): State<SharedState>,
    Json(cfg): Json<memorious_core::node::NetConfig>,
) -> Response {
    match state.journal().set_net_config(&cfg) {
        Ok(()) => Json(json!({"ok": true, "applies": "on restart"})).into_response(),
        Err(e) => err(StatusCode::BAD_REQUEST, &format!("{e:#}")),
    }
}

#[derive(Deserialize)]
struct PasscodeBody {
    passcode: String,
}

/// Change the browser passcode — a token-set event, "latest wins" across
/// every synced peer (`Journal::set_passcode`), same as when it's set for
/// the first time by `setup_passcode`. Deliberately not the same mechanism
/// as `rotate_master_password`: the passcode doesn't wrap or encrypt
/// anything, so there's nothing for other devices to "adopt" — they just
/// pick up the new value on their next sync, same as a device rename.
async fn change_passcode(State(state): State<SharedState>, Json(body): Json<PasscodeBody>) -> Response {
    // MCP tokens are bound to the passcode hash in force when issued, so this
    // (and a passcode set on any synced peer) signs every MCP client out.
    match state.journal().set_passcode(&body.passcode) {
        Ok(_) => Json(json!({"ok": true})).into_response(),
        Err(e) => err(StatusCode::BAD_REQUEST, &format!("{e:#}")),
    }
}

#[derive(Deserialize)]
struct MasterPasswordBody {
    password: String,
}

/// Originate a master-password change on this server. Re-keys its local
/// database immediately and moves the password proof forward for every
/// other peer to verify against — but the *next restart* still reads
/// `MEMORIOUS_PASSWORD` from the environment, so the deployed secret must
/// be updated too, or startup will fail to open the now-rekeyed database.
async fn rotate_master_password(
    State(state): State<SharedState>,
    Json(body): Json<MasterPasswordBody>,
) -> Response {
    match state.journal().rotate_master_password(&body.password) {
        Ok(()) => Json(json!({
            "ok": true,
            "note": "restart requires updating MEMORIOUS_PASSWORD to the new password",
        }))
        .into_response(),
        Err(e) => err(StatusCode::BAD_REQUEST, &format!("{e:#}")),
    }
}

/// Catch up to a rotation another device already published — verified
/// against that device's password proof, so a wrong guess is rejected. Same
/// restart caveat as `rotate_master_password`.
async fn adopt_master_password(
    State(state): State<SharedState>,
    Json(body): Json<MasterPasswordBody>,
) -> Response {
    match state.journal().adopt_master_password(&body.password) {
        Ok(()) => Json(json!({
            "ok": true,
            "note": "restart requires updating MEMORIOUS_PASSWORD to the new password",
        }))
        .into_response(),
        Err(e) => err(StatusCode::BAD_REQUEST, &format!("{e:#}")),
    }
}

/// Shut the node down, delete this peer's data directory, and open a fresh
/// empty journal in its place under the `MEMORIOUS_PASSWORD` this process
/// was started with. `pub` and returning the new `Node` (rather than just
/// wiping) is what lets `reset_device` hot-swap instead of exiting — see
/// its doc comment for why that matters. Unit-tested directly in
/// `tests/api.rs`.
pub async fn reset_journal(state: &AppState) -> Result<Node> {
    state.node.shutdown_ref().await;
    std::fs::remove_dir_all(&state.data_dir).context("delete data dir")?;
    // completely blank: a new identity, and back to the operator's configured master password
    memorious_core::node::forget_join_identity(&state.data_dir);
    forget_master_password(&state.data_dir);
    let password = master_password(&state.data_dir).context("MEMORIOUS_PASSWORD not set in this process's environment")?;
    let journal = Journal::init(&state.data_dir, &password)?;
    journal.ensure_device_name("web")?;
    journal.ensure_peer_join()?;
    journal.ensure_version_seen()?;
    Node::spawn(journal).await
}

/// A master password chosen at join (the web client joined a journal whose password is not the one in the environment) is kept
/// next to the data dir, owner-only, so a restart can open the journal again. Reset removes it.
pub fn master_password_path(data_dir: &std::path::Path) -> PathBuf {
    let mut n = data_dir.as_os_str().to_owned();
    n.push(".master-password");
    PathBuf::from(n)
}

/// The master password this server opens its journal with: the one kept at join, else `MEMORIOUS_PASSWORD`.
pub fn master_password(data_dir: &std::path::Path) -> Option<String> {
    std::fs::read_to_string(master_password_path(data_dir))
        .ok()
        .map(|s| s.trim_end_matches('\n').to_string())
        .filter(|p| !p.is_empty())
        .or_else(|| std::env::var("MEMORIOUS_PASSWORD").ok().filter(|p| !p.is_empty()))
}

fn forget_master_password(data_dir: &std::path::Path) {
    let _ = std::fs::remove_file(master_password_path(data_dir));
}

fn keep_master_password(data_dir: &std::path::Path, password: &str) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let mut f = std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(master_password_path(data_dir))?;
    f.write_all(password.as_bytes())
}

fn join_policy(keep: Option<&str>) -> memorious_core::retention::RetentionPolicy {
    use memorious_core::retention::RetentionPolicy;
    match keep {
        Some("visible") => RetentionPolicy::PHONE,
        _ => RetentionPolicy::KEEP_EVERYTHING,
    }
}

fn retention_view(state: &SharedState) -> anyhow::Result<serde_json::Value> {
    use memorious_core::retention::RetentionPolicy;
    let j = state.journal();
    Ok(json!({
        "policy": j.retention_policy()?,
        "presets": { "keep_everything": RetentionPolicy::KEEP_EVERYTHING, "phone": RetentionPolicy::PHONE },
    }))
}

/// `GET /api/retention` — this device's retention policy (what it keeps) and the presets.
async fn get_retention(State(state): State<SharedState>) -> Response {
    match retention_view(&state) {
        Ok(v) => Json(v).into_response(),
        Err(e) => internal(e),
    }
}

#[derive(Deserialize)]
struct RetentionBody {
    /// `"keep_everything"` or `"phone"`.
    preset: Option<String>,
    /// Or a full policy.
    policy: Option<memorious_core::retention::RetentionPolicy>,
}

/// `POST /api/retention {preset | policy}` — change what this device keeps.
async fn set_retention(State(state): State<SharedState>, Json(body): Json<RetentionBody>) -> Response {
    use memorious_core::retention::RetentionPolicy;
    let policy = match (body.preset.as_deref(), body.policy) {
        (Some("keep_everything"), _) => RetentionPolicy::KEEP_EVERYTHING,
        (Some("phone"), _) => RetentionPolicy::PHONE,
        (Some(other), _) => return err(StatusCode::BAD_REQUEST, &format!("unknown preset {other:?}")),
        (None, Some(p)) => p,
        (None, None) => return err(StatusCode::BAD_REQUEST, "send {preset} or {policy}"),
    };
    if let Err(e) = state.journal().set_retention_policy(&policy) {
        return internal(e);
    }
    get_retention(State(state)).await
}

/// `POST /api/migrate-ink` → `{migrated: n}`: rewrite this peer's legacy `infra`/`ink` canvas events as first-class `ink`
/// events, in place (ids, authors, seq, timestamps unchanged). Idempotent; take an archive first.
async fn migrate_ink(State(state): State<SharedState>) -> Response {
    match state.journal().migrate_ink() {
        Ok(n) => Json(json!({ "migrated": n })).into_response(),
        Err(e) => internal(e),
    }
}

#[derive(Deserialize)]
struct IsolateBody {
    /// `true` = isolate (new address, forget every peer, refuse all sync); `false` = end isolation (allow sync again).
    isolate: bool,
}

/// `POST /api/isolate {isolate: bool}` — take this peer out of the network without touching an event
/// (`memorious_core::isolate`). Isolating also restarts the node *in this process* so it comes back at a new address (the
/// endpoint key can't change in place); the browser keeps working and the journal keeps capturing, alone.
/// Ending isolation just lifts the block; pair with the network again afterwards to exchange what each side lacks.
async fn isolate(State(router_state): State<RouterState>, Json(body): Json<IsolateBody>) -> Response {
    let current = router_state.0.read().unwrap().clone();
    if !body.isolate {
        return match current.node.journal().end_isolation() {
            Ok(()) => Json(json!({"ok": true, "isolated": false})).into_response(),
            Err(e) => internal(e),
        };
    }
    let report = match current.node.journal().isolate() {
        Ok(r) => r,
        Err(e) => return internal(e),
    };
    let node = match restart_node(&current).await {
        Ok(n) => n,
        Err(e) => return internal(e),
    };
    let mut new_state = AppState::new(node, current.downloads_dir.clone(), current.data_dir.clone());
    new_state.embedder = current.embedder.clone();
    *router_state.0.write().unwrap() = Arc::new(new_state);
    Json(json!({
        "ok": true,
        "isolated": true,
        "peers_removed": report.peers_removed,
        "address_reset": report.address_reset,
    }))
    .into_response()
}

/// Stop the node and start it again on the same journal (a fresh endpoint key is generated if none is stored).
async fn restart_node(state: &AppState) -> Result<Node> {
    state.node.shutdown_ref().await;
    let password = std::env::var("MEMORIOUS_PASSWORD")
        .ok()
        .filter(|p| !p.is_empty())
        .context("MEMORIOUS_PASSWORD not set in this process's environment")?;
    let journal = Journal::open(&state.data_dir, &password)?;
    Node::spawn(journal).await
}

/// Delete this peer's own copy of the journal and swap in a fresh empty one
/// — every other peer keeps its copy, nothing else on this box restarts.
/// The first version of this exited the process instead (LOG.md
/// 2026-09-18) on the theory that reusing `main.rs`'s startup path beat
/// teaching every handler and background task to tolerate a swapped-out
/// `Node`. That theory didn't survive contact with reality: the Mac dev
/// app doesn't restart itself (devhost's `availability.restart` is off by
/// design) and has no ticket to rejoin with even if it did, so a real
/// reset left the founding device dead until someone ran the CLI by hand
/// to rejoin it — see the incident note in LOG.md. `RouterState` (above)
/// exists to fix exactly this: the browser that clicked reset lands
/// straight on an empty, ready-for-setup journal instead of a dead server.
async fn reset_device(State(router_state): State<RouterState>) -> Response {
    let current = router_state.0.read().unwrap().clone();
    let node = match reset_journal(&current).await {
        Ok(node) => node,
        Err(e) => return internal(e),
    };
    let mut new_state = AppState::new(node, current.downloads_dir.clone(), current.data_dir.clone());
    new_state.embedder = current.embedder.clone(); // the opt-in is per process, not per journal
    let new_state = Arc::new(new_state);
    *router_state.0.write().unwrap() = new_state;
    Json(json!({
        "ok": true,
        "note": "journal deleted — this server now has a fresh empty one; use \
                 setup to pick a passcode or join an existing journal",
    }))
    .into_response()
}

// ---- setup: only reachable while this peer has never had a passcode ----

/// True exactly in the window where `setup/passcode` and `setup/join` are
/// allowed to run: no passcode has ever been set on this peer. This is what
/// makes it safe for both routes to sit in the *unauthenticated* group —
/// before a passcode exists there's nothing here to protect (an empty
/// journal, or one about to be replaced by whatever the ticket points at:
/// same trust model as pairing anywhere else in this app, possession of the
/// ticket + the master password is what authorizes it). The instant a
/// passcode exists, both refuse — same closed door as every other route.
fn ensure_unprovisioned(state: &AppState) -> std::result::Result<(), Response> {
    match state.journal().active_passcode_hash() {
        Ok(None) => Ok(()),
        Ok(Some(_)) => Err(err(StatusCode::FORBIDDEN, "already set up — log in normally")),
        Err(e) => Err(internal(e)),
    }
}

#[derive(Serialize)]
struct SetupStateBody {
    state: &'static str,
}

/// "empty" (no passcode yet — offer setup) or "ready" (normal login).
async fn setup_state(State(state): State<SharedState>) -> Response {
    if matches!(*JOIN_JOB.lock().unwrap(), JoinJob::Running) {
        return Json(SetupStateBody { state: "empty" }).into_response(); // the old journal is gone, the new one not there yet
    }
    match state.journal().active_passcode_hash() {
        Ok(None) => Json(SetupStateBody { state: "empty" }).into_response(),
        Ok(Some(_)) => Json(SetupStateBody { state: "ready" }).into_response(),
        Err(e) => internal(e),
    }
}

#[derive(Deserialize)]
struct SetupPasscodeBody {
    passcode: String,
}

/// Start using the journal that's already here — freshly created at boot,
/// or left behind by a reset — by picking a passcode for it. There's no
/// separate "create" step: `main.rs` already creates an empty journal under
/// `MEMORIOUS_DATA`/`MEMORIOUS_PASSWORD` whenever none exists; this just
/// unlocks browser access to it.
async fn setup_passcode(State(state): State<SharedState>, Json(body): Json<SetupPasscodeBody>) -> Response {
    if let Err(resp) = ensure_unprovisioned(&state) {
        return resp;
    }
    match state.journal().set_passcode(&body.passcode) {
        Ok(_) => Json(json!({"ok": true})).into_response(),
        Err(e) => err(StatusCode::BAD_REQUEST, &format!("{e:#}")),
    }
}

#[derive(Deserialize)]
struct SetupJoinBody {
    ticket: String,
    /// What this device keeps, chosen at join: `"everything"` (default: it is a backup of the full history, revisions included)
    /// or `"visible"` (only what is visible; superseded canvas events are collected after a window). Changeable later.
    #[serde(default)]
    keep: Option<String>,
    /// The master password of the journal being joined, when it is not the one this server is configured with. Kept (owner-only)
    /// if the join works, so the server can reopen the journal after a restart.
    #[serde(default)]
    password: Option<String>,
    /// Set explicitly right after joining rather than left to arrive with
    /// the rest of the synced log — same belt-and-braces reasoning as the
    /// EC2 peers' compose entrypoint (`docs/DEPLOY.md`): this device is
    /// usable immediately instead of waiting on one specific event.
    passcode: String,
}

/// Where a web join stands. A join waits up to 15 minutes for the other peer (it may be off, its owner has to accept), far
/// longer than a browser request should stay open, so `POST /setup/join` only starts it and the page polls
/// `GET /setup/join-progress` (which carries this) until it is done or failed.
#[derive(Clone, Debug, PartialEq)]
enum JoinJob {
    Idle,
    Running,
    Done,
    Failed(String),
}
static JOIN_JOB: StdMutex<JoinJob> = StdMutex::new(JoinJob::Idle);

fn job_json() -> serde_json::Value {
    match &*JOIN_JOB.lock().unwrap() {
        JoinJob::Idle => json!({"state": "idle"}),
        JoinJob::Running => json!({"state": "running"}),
        JoinJob::Done => json!({"state": "done"}),
        JoinJob::Failed(e) => json!({"state": "failed", "error": e}),
    }
}

/// Start replacing this peer's empty journal with a synced copy of an existing one — the browser-driven equivalent of
/// `memorious --data <dir> join <ticket>`. Returns at once (202); progress and the outcome are on `join-progress`. Idempotent:
/// a second call while one runs changes nothing (no second knock). A ticket that does not decode is refused before anything
/// is touched; any later failure leaves a blank, working journal (not a half-deleted one), ready to try again.
async fn setup_join(State(router_state): State<RouterState>, Json(body): Json<SetupJoinBody>) -> Response {
    let current = router_state.0.read().unwrap().clone();
    {
        let job = JOIN_JOB.lock().unwrap();
        if *job == JoinJob::Running {
            return (StatusCode::ACCEPTED, Json(json!({"ok": true, "already": true}))).into_response();
        }
    }
    if let Err(resp) = ensure_unprovisioned(&current) {
        return resp;
    }
    if let Err(e) = memorious_core::node::JournalTicket::decode(&body.ticket) {
        return err(StatusCode::BAD_REQUEST, &format!("not a valid invite: {e:#}"));
    }
    if body.passcode.is_empty() {
        return err(StatusCode::BAD_REQUEST, "choose a passcode");
    }
    if master_password(&current.data_dir).is_none() && body.password.as_deref().unwrap_or("").is_empty() {
        return internal(anyhow::anyhow!("MEMORIOUS_PASSWORD not set in this process's environment"));
    }
    {
        let mut job = JOIN_JOB.lock().unwrap();
        if *job == JoinJob::Running {
            return (StatusCode::ACCEPTED, Json(json!({"ok": true, "already": true}))).into_response();
        }
        *job = JoinJob::Running;
    }
    tokio::spawn(async move {
        let outcome = run_join(&router_state, &current, body).await;
        *JOIN_JOB.lock().unwrap() = match outcome {
            Ok(()) => JoinJob::Done,
            Err(e) => JoinJob::Failed(e),
        };
    });
    (StatusCode::ACCEPTED, Json(json!({"ok": true}))).into_response()
}

async fn run_join(router_state: &RouterState, current: &Arc<AppState>, body: SetupJoinBody) -> std::result::Result<(), String> {
    // the typed master password if there is one, else the one this server is configured with
    let typed = body.password.clone().filter(|p| !p.is_empty());
    let password = typed.clone().or_else(|| master_password(&current.data_dir)).unwrap_or_default();
    current.node.shutdown_ref().await;
    std::fs::remove_dir_all(&current.data_dir).map_err(|e| format!("clear the old journal before joining: {e}"))?;
    // the server's own password is tried first, silently; if it does not decrypt that journal the join waits (accepted already)
    // for the encryption passcode to be typed (`setup_join_passcode`) instead of failing and starting over
    let joined = Node::join_from_ticket_prompting(&current.data_dir, &body.ticket, &password, typed.is_some()).await;
    let (node, used) = match joined {
        Ok((node, _report, used)) => (node, used),
        Err(e) => {
            // The old journal is gone; leave a blank working one so the page does not break, and say why the join failed.
            let _ = swap_blank(router_state, current).await;
            let msg = format!("{e:#}");
            return Err(msg);
        }
    };
    for step in [
        node.journal().ensure_device_name("web"),
        node.journal().ensure_peer_join(),
        node.journal().set_retention_policy(&join_policy(body.keep.as_deref())), // announces whether this device keeps revisions
        node.journal().ensure_version_seen(),
        node.journal().set_passcode(&body.passcode).map(|_| ()),
    ] {
        if let Err(e) = step {
            node.shutdown_ref().await;
            let _ = swap_blank(router_state, current).await;
            return Err(format!("{e:#}"));
        }
    }
    // opened with a password other than the configured one: keep it, so a restart can reopen this journal
    {
        let p = &used;
        let configured = std::env::var("MEMORIOUS_PASSWORD").ok();
        if configured.as_deref() == Some(p.as_str()) { forget_master_password(&current.data_dir) } else if let Err(e) = keep_master_password(&current.data_dir, p) {
            node.shutdown_ref().await;
            let _ = swap_blank(router_state, current).await;
            return Err(format!("keep the master password: {e}"));
        }
    }
    install(router_state, current, node);
    Ok(())
}

/// Put a new node in place of the running one (new `AppState`; a request already in flight finishes against the old one).
fn install(router_state: &RouterState, current: &Arc<AppState>, node: Node) {
    let mut new_state = AppState::new(node, current.downloads_dir.clone(), current.data_dir.clone());
    new_state.embedder = current.embedder.clone(); // the opt-in is per process, not per journal
    *router_state.0.write().unwrap() = Arc::new(new_state);
}

/// A new empty journal (no passcode, no peers, new identity) in the data dir, swapped in.
async fn swap_blank(router_state: &RouterState, current: &Arc<AppState>) -> Result<()> {
    let _ = std::fs::remove_dir_all(&current.data_dir);
    let password = master_password(&current.data_dir).context("MEMORIOUS_PASSWORD not set")?;
    let journal = Journal::init(&current.data_dir, &password)?;
    // still the same device to the peer it is asking: keep the identity of the attempt that just failed
    memorious_core::node::apply_join_identity(&journal, &current.data_dir, false)?;
    journal.ensure_device_name("web")?;
    journal.ensure_peer_join()?;
    journal.ensure_version_seen()?;
    install(router_state, current, Node::spawn(journal).await?);
    Ok(())
}

#[derive(Deserialize)]
struct JoinPasscodeBody {
    passcode: String,
}

/// `POST /api/setup/join-passcode {passcode}` — the encryption passcode (the journal's master password) for a join that was
/// accepted but is waiting for it (`progress.state == "needs_passcode"`).
async fn setup_join_passcode(Json(body): Json<JoinPasscodeBody>) -> Response {
    if !matches!(*JOIN_JOB.lock().unwrap(), JoinJob::Running) {
        return err(StatusCode::CONFLICT, "no join is waiting for a passcode");
    }
    memorious_core::node::provide_passcode(body.passcode);
    Json(json!({"ok": true})).into_response()
}

/// `POST /api/setup/join-cancel` — stop asking the other peer.
async fn setup_join_cancel() -> Response {
    memorious_core::node::cancel_ask();
    Json(json!({"ok": true})).into_response()
}

// ---- helpers ----

pub(crate) fn err(code: StatusCode, msg: &str) -> Response {
    (code, Json(json!({"error": msg}))).into_response()
}

pub(crate) fn internal(e: anyhow::Error) -> Response {
    tracing::error!("internal error: {e:#}");
    err(StatusCode::INTERNAL_SERVER_ERROR, "internal error")
}

#[derive(Serialize)]
pub struct Never {}
