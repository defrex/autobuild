//! Local HTTP + SSE API server and static SPA hosting (`ab ui` and `ab up`).
//!
//! Serves the read-heavy operational API and message-first control surface
//! documented in `docs/design/interface.md` Sections 3–4 and ADR 005.
//!
//! Per ADR 005, the only Board mutation endpoints exposed over HTTP are:
//! - `POST /api/channels/{id}/messages` (strictly authored as `user` via [`Service`])
//! - `POST /api/channels/{id}/ack` (monotonically advances `user`'s read cursor)

use std::collections::{BTreeMap, HashMap, HashSet};
use std::convert::Infallible;
use std::fs::{self, File};
use std::future::IntoFuture;
use std::io::{self, ErrorKind, Read};
use std::net::SocketAddr;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, mpsc as std_mpsc};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use axum::body::{Body, Bytes};
use axum::extract::{FromRequest, FromRequestParts, Path as AxumPath, Query, Request, State};
use axum::http::header::{CACHE_CONTROL, CONTENT_TYPE, HeaderName, HeaderValue};
use axum::http::request::Parts;
use axum::http::{Method, StatusCode, Uri};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{any, get, post};
use axum::{Json, Router};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use tokio::net::TcpListener;
use tokio::sync::{mpsc, watch};
use tokio_stream::wrappers::ReceiverStream;

use crate::board::{
    Board, BoardChangeSnapshot, Build, BuildTelemetry, Channel, ChannelUnread, REPO_CHANNELS,
    RunnerOverride, SpecialistJob, Ticket, TurnRun, VerifyReceipt, build_channel_id,
    normalize_channel_id, now_rfc3339,
};
use crate::config::{Config, DirectorMode, board_db_path, parse_bind_host};
use crate::runner_overrides::DirectorFallbackHold;
use crate::service::Service;
use crate::stream::{TurnStreamEvent, read_transcript_events_from_offset};

mod embedded_ui {
    include!(concat!(env!("OUT_DIR"), "/embedded_ui_assets.rs"));
}

const DEFAULT_SHUTDOWN_GRACE: Duration = Duration::from_secs(2);
const RUNTIME_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(1);
const RUN_STREAM_POLL_INTERVAL: Duration = Duration::from_millis(100);
const EVENTS_POLL_INTERVAL: Duration = Duration::from_millis(300);
const SSE_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(15);
const SSE_CHANNEL_CAPACITY: usize = 64;
const FILE_STREAM_CHUNK_BYTES: usize = 64 * 1024;
const FILE_STREAM_CHANNEL_CAPACITY: usize = 4;
const MAX_TRANSIENT_POLL_ERRORS: u32 = 10;

const X_CONTENT_TYPE_OPTIONS: HeaderName = HeaderName::from_static("x-content-type-options");
const NOSNIFF: HeaderValue = HeaderValue::from_static("nosniff");

#[derive(Debug, Clone)]
pub struct WebServerConfig {
    pub repo_root: PathBuf,
    pub host: String,
    pub port: u16,
    pub ui_dir: Option<PathBuf>,
}

#[derive(Debug, Clone)]
pub enum UiAssetSource {
    ExternalDir(PathBuf),
    Embedded(&'static [(&'static str, &'static [u8])]),
    FallbackSetupPage,
}

/// Handle to a running background HTTP + SSE server thread.
///
/// Dropping the handle triggers shutdown and joins the server thread within a
/// bounded deadline so tests and CLI exits never leak background threads.
pub struct RunningWebServer {
    pub addr: SocketAddr,
    pub url: String,
    shutdown_tx: watch::Sender<bool>,
    join_handle: Option<JoinHandle<Result<()>>>,
}

impl RunningWebServer {
    /// Returns a clone of the watch sender that triggers immediate graceful
    /// shutdown of the HTTP server and all active SSE / streaming responses.
    pub fn shutdown_trigger(&self) -> watch::Sender<bool> {
        self.shutdown_tx.clone()
    }

    /// Signals shutdown and waits for the background server thread to exit.
    pub fn shutdown_and_join(mut self) -> Result<()> {
        let _ = self.shutdown_tx.send(true);
        if let Some(handle) = self.join_handle.take() {
            match handle.join() {
                Ok(res) => res,
                Err(_) => bail!("web server thread panicked during shutdown"),
            }
        } else {
            Ok(())
        }
    }
}

impl Drop for RunningWebServer {
    fn drop(&mut self) {
        let _ = self.shutdown_tx.send(true);
        if let Some(handle) = self.join_handle.take() {
            let _ = handle.join();
        }
    }
}

pub fn format_http_url(addr: SocketAddr) -> String {
    match addr {
        SocketAddr::V4(v4) => format!("http://{}:{}", v4.ip(), v4.port()),
        SocketAddr::V6(v6) => format!("http://[{}]:{}", v6.ip(), v6.port()),
    }
}

/// Resolves static SPA asset precedence:
/// 1. Explicit CLI `--ui-dir`
/// 2. Non-empty `AB_UI_DIR` environment variable
/// 3. Compile-time embedded `web/dist/` assets (when `has_embedded` is true)
/// 4. Built-in friendly HTML setup fallback page
pub fn resolve_ui_asset_source(
    cli_ui_dir: Option<&Path>,
    env_ui_dir: Option<&str>,
    has_embedded: bool,
    embedded_assets: &'static [(&'static str, &'static [u8])],
) -> Result<UiAssetSource> {
    if let Some(dir) = cli_ui_dir {
        let canon = validate_ui_dir(dir, "--ui-dir")?;
        return Ok(UiAssetSource::ExternalDir(canon));
    }
    if let Some(raw) = env_ui_dir {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            let canon = validate_ui_dir(Path::new(trimmed), "AB_UI_DIR")?;
            return Ok(UiAssetSource::ExternalDir(canon));
        }
    }
    if has_embedded {
        Ok(UiAssetSource::Embedded(embedded_assets))
    } else {
        Ok(UiAssetSource::FallbackSetupPage)
    }
}

fn validate_ui_dir(dir: &Path, source_label: &str) -> Result<PathBuf> {
    let meta = fs::metadata(dir).with_context(|| {
        format!(
            "invalid {source_label} path `{}`: directory does not exist or is unreadable",
            dir.display()
        )
    })?;
    if !meta.is_dir() {
        bail!(
            "invalid {source_label} path `{}`: expected a directory",
            dir.display()
        );
    }
    fs::canonicalize(dir)
        .with_context(|| format!("failed to canonicalize {source_label} `{}`", dir.display()))
}

/// Spawns the local HTTP + SSE server on a background thread using default asset
/// source resolution (`--ui-dir` > `AB_UI_DIR` > compile-time embedded > setup page).
pub fn spawn_web_server(cfg: WebServerConfig) -> Result<RunningWebServer> {
    let env_ui_dir = std::env::var("AB_UI_DIR").ok();
    let asset_source = resolve_ui_asset_source(
        cfg.ui_dir.as_deref(),
        env_ui_dir.as_deref(),
        embedded_ui::HAS_EMBEDDED_UI,
        embedded_ui::EMBEDDED_UI_ASSETS,
    )?;
    spawn_web_server_with_options(cfg, asset_source, DEFAULT_SHUTDOWN_GRACE)
}

/// Spawns the local HTTP + SSE server with an explicit [`UiAssetSource`] and
/// bounded post-shutdown graceful drain timeout.
pub fn spawn_web_server_with_options(
    cfg: WebServerConfig,
    asset_source: UiAssetSource,
    shutdown_grace: Duration,
) -> Result<RunningWebServer> {
    spawn_web_server_internal(
        cfg,
        asset_source,
        shutdown_grace,
        #[cfg(test)]
        None,
        #[cfg(test)]
        None,
    )
}

#[cfg(test)]
type BaselineHook = Arc<dyn Fn() + Send + Sync>;

fn spawn_web_server_internal(
    cfg: WebServerConfig,
    asset_source: UiAssetSource,
    shutdown_grace: Duration,
    #[cfg(test)] events_baseline_before_hook: Option<BaselineHook>,
    #[cfg(test)] events_baseline_after_hook: Option<BaselineHook>,
) -> Result<RunningWebServer> {
    let db_path = board_db_path(&cfg.repo_root);
    // Initialize schema and default repo channels once at server startup.
    let _ = Board::open_and_init(&db_path)?;
    let startup_config = Config::load(&cfg.repo_root)?;
    let ip = parse_bind_host(&cfg.host)?;
    let bind_addr = SocketAddr::new(ip, cfg.port);

    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let (ready_tx, ready_rx) = std_mpsc::sync_channel::<Result<SocketAddr>>(1);

    let state = Arc::new(AppState {
        repo_root: cfg.repo_root,
        db_path,
        startup_config,
        asset_source,
        shutdown_rx: shutdown_rx.clone(),
        #[cfg(test)]
        events_baseline_before_hook,
        #[cfg(test)]
        events_baseline_after_hook,
    });

    let thread_shutdown_rx = shutdown_rx;
    let join_handle = thread::Builder::new()
        .name("ab-web-server".to_string())
        .spawn(move || -> Result<()> {
            let rt = match tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
            {
                Ok(rt) => rt,
                Err(err) => {
                    let _ = ready_tx.send(Err(anyhow!(
                        "failed to build tokio runtime for web server: {err}"
                    )));
                    return Ok(());
                }
            };

            let run_result = rt.block_on(async move {
                let listener = match TcpListener::bind(bind_addr).await {
                    Ok(l) => l,
                    Err(err) => {
                        let _ = ready_tx.send(Err(anyhow!(
                            "failed to bind web server on {bind_addr}: {err}"
                        )));
                        return Ok(());
                    }
                };

                let local_addr = match listener.local_addr() {
                    Ok(addr) => addr,
                    Err(err) => {
                        let _ = ready_tx.send(Err(anyhow!(
                            "failed to read local bind address for web server: {err}"
                        )));
                        return Ok(());
                    }
                };

                let _ = ready_tx.send(Ok(local_addr));

                let router = build_router(state);
                let mut serve_shutdown_rx = thread_shutdown_rx.clone();
                let mut trigger_rx = thread_shutdown_rx;

                let mut serve_fut = std::pin::pin!(
                    axum::serve(listener, router)
                        .with_graceful_shutdown(async move {
                            wait_for_shutdown(&mut serve_shutdown_rx).await;
                        })
                        .into_future()
                );

                let serve_res: io::Result<()> = tokio::select! {
                    res = &mut serve_fut => res,
                    _ = wait_for_shutdown(&mut trigger_rx) => {
                        match tokio::time::timeout(shutdown_grace, &mut serve_fut).await {
                            Ok(res) => res,
                            Err(_) => {
                                // Bounded grace period expired (e.g. non-reading client
                                // holding a full TCP send buffer); abort stalled connections.
                                Ok(())
                            }
                        }
                    }
                };

                serve_res.map_err(anyhow::Error::from)
            });

            rt.shutdown_timeout(RUNTIME_SHUTDOWN_TIMEOUT);
            run_result
        })
        .context("failed to spawn ab-web-server thread")?;

    let addr = match ready_rx.recv() {
        Ok(Ok(addr)) => addr,
        Ok(Err(err)) => {
            let _ = shutdown_tx.send(true);
            let _ = join_handle.join();
            return Err(err);
        }
        Err(_) => {
            let _ = shutdown_tx.send(true);
            let _ = join_handle.join();
            bail!("web server thread exited unexpectedly before binding");
        }
    };

    let url = format_http_url(addr);
    Ok(RunningWebServer {
        addr,
        url,
        shutdown_tx,
        join_handle: Some(join_handle),
    })
}

struct AppState {
    repo_root: PathBuf,
    db_path: PathBuf,
    startup_config: Config,
    asset_source: UiAssetSource,
    shutdown_rx: watch::Receiver<bool>,
    #[cfg(test)]
    events_baseline_before_hook: Option<BaselineHook>,
    #[cfg(test)]
    events_baseline_after_hook: Option<BaselineHook>,
}

fn build_router(state: Arc<AppState>) -> Router {
    Router::new()
        .route("/api/overview", get(get_overview))
        .route("/api/builds/{slug}", get(get_build_detail))
        .route(
            "/api/channels/{id}/messages",
            get(get_channel_messages).post(post_channel_message),
        )
        .route("/api/channels/{id}/ack", post(post_channel_ack))
        .route("/api/runs/{turn_id}", get(get_run_detail))
        .route("/api/runs/{turn_id}/stream", get(stream_run_events))
        .route("/api/receipts/{receipt_id}", get(get_receipt_detail))
        .route("/api/events", get(stream_board_events))
        .route("/api", any(api_not_found))
        .route("/api/{*rest}", any(api_not_found))
        .fallback(serve_static_asset)
        .with_state(state)
}

// --- Error & Custom Extractors ---

#[derive(Debug)]
enum ApiError {
    BadRequest(String),
    Forbidden(String),
    NotFound(String),
    Internal(String),
}

impl ApiError {
    fn from_anyhow(err: anyhow::Error) -> Self {
        Self::Internal(format!("{err:#}"))
    }
}

#[derive(Serialize)]
struct ErrorBody<'a> {
    error: &'a str,
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let (status, msg) = match self {
            Self::BadRequest(m) => (StatusCode::BAD_REQUEST, m),
            Self::Forbidden(m) => (StatusCode::FORBIDDEN, m),
            Self::NotFound(m) => (StatusCode::NOT_FOUND, m),
            Self::Internal(m) => (StatusCode::INTERNAL_SERVER_ERROR, m),
        };
        let mut resp = (status, Json(ErrorBody { error: &msg })).into_response();
        resp.headers_mut().insert(X_CONTENT_TYPE_OPTIONS, NOSNIFF);
        resp
    }
}

fn json_response<T: Serialize>(status: StatusCode, value: &T) -> Response {
    let mut resp = (status, Json(value)).into_response();
    resp.headers_mut().insert(X_CONTENT_TYPE_OPTIONS, NOSNIFF);
    resp
}

struct ApiJson<T>(T);

impl<S, T> FromRequest<S> for ApiJson<T>
where
    S: Send + Sync,
    T: DeserializeOwned,
{
    type Rejection = ApiError;

    async fn from_request(req: Request, state: &S) -> Result<Self, Self::Rejection> {
        match Json::<T>::from_request(req, state).await {
            Ok(Json(val)) => Ok(Self(val)),
            Err(rej) => Err(ApiError::BadRequest(rej.body_text())),
        }
    }
}

struct OptionalApiJson<T>(T);

impl<S, T> FromRequest<S> for OptionalApiJson<T>
where
    S: Send + Sync,
    T: DeserializeOwned + Default,
{
    type Rejection = ApiError;

    async fn from_request(req: Request, state: &S) -> Result<Self, Self::Rejection> {
        let bytes = Bytes::from_request(req, state)
            .await
            .map_err(|rej| ApiError::BadRequest(rej.body_text()))?;
        if bytes.iter().all(|b| b.is_ascii_whitespace()) {
            return Ok(Self(T::default()));
        }
        serde_json::from_slice::<T>(&bytes)
            .map(Self)
            .map_err(|e| ApiError::BadRequest(format!("invalid JSON body: {e}")))
    }
}

struct ApiQuery<T>(T);

impl<S, T> FromRequestParts<S> for ApiQuery<T>
where
    S: Send + Sync,
    T: DeserializeOwned,
{
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        match Query::<T>::from_request_parts(parts, state).await {
            Ok(Query(val)) => Ok(Self(val)),
            Err(rej) => Err(ApiError::BadRequest(rej.body_text())),
        }
    }
}

async fn api_not_found() -> ApiError {
    ApiError::NotFound("API endpoint not found".to_string())
}

// --- Watch Cancellation & Channel Helpers ---

async fn wait_for_shutdown(rx: &mut watch::Receiver<bool>) {
    if *rx.borrow() {
        return;
    }
    while rx.changed().await.is_ok() {
        if *rx.borrow() {
            return;
        }
    }
}

async fn sleep_or_shutdown(dur: Duration, shutdown_rx: &mut watch::Receiver<bool>) -> bool {
    if *shutdown_rx.borrow() {
        return false;
    }
    tokio::select! {
        biased;
        _ = wait_for_shutdown(shutdown_rx) => false,
        _ = tokio::time::sleep(dur) => !*shutdown_rx.borrow(),
    }
}

async fn send_sse_event(
    tx: &mpsc::Sender<Result<Event, Infallible>>,
    shutdown_rx: &mut watch::Receiver<bool>,
    event: Event,
) -> bool {
    if *shutdown_rx.borrow() || tx.is_closed() {
        return false;
    }
    tokio::select! {
        biased;
        _ = wait_for_shutdown(shutdown_rx) => false,
        res = tx.send(Ok(event)) => res.is_ok(),
    }
}

async fn send_body_chunk(
    tx: &mpsc::Sender<io::Result<Bytes>>,
    shutdown_rx: &mut watch::Receiver<bool>,
    chunk: io::Result<Bytes>,
) -> bool {
    if *shutdown_rx.borrow() || tx.is_closed() {
        return false;
    }
    tokio::select! {
        biased;
        _ = wait_for_shutdown(shutdown_rx) => false,
        res = tx.send(chunk) => res.is_ok(),
    }
}

fn is_transient_sqlite_error(err: &anyhow::Error) -> bool {
    for cause in err.chain() {
        if let Some(rusqlite::Error::SqliteFailure(sqlite_err, _)) =
            cause.downcast_ref::<rusqlite::Error>()
            && matches!(
                sqlite_err.code,
                rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked
            )
        {
            return true;
        }
    }
    false
}

// --- API Response DTOs ---

#[derive(Debug, Serialize)]
struct OverviewChannel {
    id: String,
    kind: String,
    build_id: Option<String>,
    pinned_summary: Option<String>,
    created_at: String,
    unread_count: i64,
    mention_count: i64,
    latest_message_id: i64,
    attention: bool,
    attention_reasons: Vec<&'static str>,
}

#[derive(Debug, Serialize)]
struct OverviewResponse {
    repo_root: String,
    repo_name: String,
    base_branch: String,
    director_mode: String,
    builds: Vec<Build>,
    build_telemetry: BTreeMap<String, BuildTelemetry>,
    tickets: Vec<Ticket>,
    channels: Vec<OverviewChannel>,
    active_turn_runs: Vec<TurnRun>,
    pending_wake_count: usize,
    pending_wakes_by_target: BTreeMap<String, usize>,
    /// Active runner overrides (ADR 009), including a pending Director failover row.
    runner_overrides: Vec<RunnerOverride>,
    /// Active Director fallback hold after a give-up.
    director_fallback_hold: Option<DirectorFallbackHold>,
}

#[derive(Debug, Serialize)]
struct BuildDetailApiResponse {
    build: Build,
    ticket: Option<Ticket>,
    channel: Option<Channel>,
    verify_receipts: Vec<VerifyReceipt>,
    specialist_jobs: Vec<SpecialistJob>,
    turn_runs: Vec<TurnRun>,
}

#[derive(Debug, Deserialize)]
struct MessagesQuery {
    thread: Option<i64>,
    since: Option<i64>,
    limit: Option<i64>,
}

#[derive(Debug, Serialize)]
struct ChannelMessagesResponse {
    channel: Channel,
    pinned_summary: Option<String>,
    last_read_message_id: i64,
    messages: Vec<crate::board::Message>,
}

#[derive(Debug, Deserialize)]
struct PostMessageRequest {
    body: String,
    thread_id: Option<i64>,
}

#[derive(Debug, Default, Deserialize)]
struct AckRequest {
    last_message_id: Option<i64>,
}

#[derive(Debug, Serialize)]
struct AckResponse {
    channel_id: String,
    actor: &'static str,
    last_read_message_id: i64,
    unread_count: i64,
}

#[derive(Debug, Deserialize)]
struct RunQuery {
    raw: Option<bool>,
}

#[derive(Debug, Serialize)]
struct RunDetailResponse {
    turn_run: TurnRun,
    transcript_available: bool,
    events: Vec<TurnStreamEvent>,
    next_offset: u64,
    raw_log: Option<String>,
}

#[derive(Debug, Serialize)]
struct ReceiptUnavailableResponse {
    receipt: VerifyReceipt,
    log_available: bool,
    log: Option<String>,
}

fn director_mode_str(mode: &DirectorMode) -> &'static str {
    match mode {
        DirectorMode::Interactive => "interactive",
        DirectorMode::Reactive => "reactive",
    }
}

fn config_overview_token(repo_root: &Path, fallback: &Config) -> (String, String) {
    let cfg = Config::load(repo_root).unwrap_or_else(|_| fallback.clone());
    (
        cfg.base_branch,
        director_mode_str(&cfg.director.mode).to_string(),
    )
}

fn channel_attention_reasons(
    channel_id: &str,
    unread_count: i64,
    mention_count: i64,
) -> Vec<&'static str> {
    let mut reasons = Vec::new();
    if channel_id == "escalations" && unread_count > 0 {
        reasons.push("escalation");
    }
    if channel_id == "merges" && unread_count > 0 {
        reasons.push("merge");
    }
    if mention_count > 0 {
        reasons.push("mention");
    }
    reasons
}

fn channel_sort_key(ch: &Channel) -> (u8, usize, &str) {
    if ch.kind == "repo" {
        if let Some(pos) = REPO_CHANNELS.iter().position(|&c| c == ch.id) {
            (0, pos, ch.id.as_str())
        } else {
            (1, 0, ch.id.as_str())
        }
    } else {
        (2, 0, ch.id.as_str())
    }
}

// --- REST Handlers ---

async fn get_overview(State(state): State<Arc<AppState>>) -> Result<Response, ApiError> {
    let repo_root = state.repo_root.clone();
    let db_path = state.db_path.clone();
    let startup_cfg = state.startup_config.clone();

    let resp = tokio::task::spawn_blocking(move || -> Result<OverviewResponse, ApiError> {
        let cfg = Config::load(&repo_root).unwrap_or(startup_cfg);
        let board = Board::open(&db_path).map_err(ApiError::from_anyhow)?;

        let all_builds = board.list_builds(true).map_err(ApiError::from_anyhow)?;
        let mut finished_seen = 0usize;
        let mut builds = Vec::with_capacity(all_builds.len());
        for b in all_builds {
            if matches!(b.status.as_str(), "merged" | "aborted") {
                if finished_seen < 50 {
                    finished_seen += 1;
                    builds.push(b);
                }
            } else {
                builds.push(b);
            }
        }

        let tickets = board.list_tickets(None).map_err(ApiError::from_anyhow)?;
        let mut raw_channels = board.list_channels().map_err(ApiError::from_anyhow)?;
        raw_channels.sort_by(|a, b| channel_sort_key(a).cmp(&channel_sort_key(b)));

        let unread_map: HashMap<String, ChannelUnread> = board
            .list_channel_unreads("user")
            .map_err(ApiError::from_anyhow)?
            .into_iter()
            .map(|u| (u.channel_id.clone(), u))
            .collect();

        let channels = raw_channels
            .into_iter()
            .map(|ch| {
                let (unread_count, mention_count, latest_message_id) = unread_map
                    .get(&ch.id)
                    .map(|u| (u.unread_count, u.mention_count, u.latest_message_id))
                    .unwrap_or((0, 0, 0));
                let attention_reasons =
                    channel_attention_reasons(&ch.id, unread_count, mention_count);
                let attention = !attention_reasons.is_empty();
                OverviewChannel {
                    id: ch.id,
                    kind: ch.kind,
                    build_id: ch.build_id,
                    pinned_summary: ch.pinned_summary,
                    created_at: ch.created_at,
                    unread_count,
                    mention_count,
                    latest_message_id,
                    attention,
                    attention_reasons,
                }
            })
            .collect();

        let active_turn_runs = board
            .list_active_turn_runs()
            .map_err(ApiError::from_anyhow)?;
        let runner_overrides = board
            .list_runner_overrides(false)
            .map_err(ApiError::from_anyhow)?;
        let director_fallback_hold = board
            .director_fallback_hold()
            .map_err(ApiError::from_anyhow)?
            .as_ref()
            .map(DirectorFallbackHold::from_lease);
        let build_telemetry = board
            .list_build_telemetry()
            .map_err(ApiError::from_anyhow)?;
        let pending_wakes = board
            .list_pending_wakes(None)
            .map_err(ApiError::from_anyhow)?;
        let pending_wake_count = pending_wakes.len();
        let mut pending_wakes_by_target = BTreeMap::new();
        for w in pending_wakes {
            *pending_wakes_by_target.entry(w.target).or_insert(0) += 1;
        }

        let repo_name = repo_root
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_string();

        Ok(OverviewResponse {
            repo_root: repo_root.display().to_string(),
            repo_name,
            base_branch: cfg.base_branch,
            director_mode: director_mode_str(&cfg.director.mode).to_string(),
            builds,
            build_telemetry,
            tickets,
            channels,
            active_turn_runs,
            pending_wake_count,
            pending_wakes_by_target,
            runner_overrides,
            director_fallback_hold,
        })
    })
    .await
    .map_err(|e| ApiError::Internal(format!("overview task failed: {e}")))??;

    Ok(json_response(StatusCode::OK, &resp))
}

async fn get_build_detail(
    State(state): State<Arc<AppState>>,
    AxumPath(slug): AxumPath<String>,
) -> Result<Response, ApiError> {
    let db_path = state.db_path.clone();

    let resp = tokio::task::spawn_blocking(move || -> Result<BuildDetailApiResponse, ApiError> {
        let board = Board::open(&db_path).map_err(ApiError::from_anyhow)?;
        let Some(build) = board
            .get_build_by_slug(&slug)
            .map_err(ApiError::from_anyhow)?
        else {
            return Err(ApiError::NotFound(format!("build not found: {slug}")));
        };

        let ticket = match build.ticket_id.as_deref() {
            Some(tid) => board.get_ticket(tid).map_err(ApiError::from_anyhow)?,
            None => None,
        };
        let channel = board
            .get_channel(&build_channel_id(&build.slug))
            .map_err(ApiError::from_anyhow)?;
        let verify_receipts = board
            .list_verify_receipts(&build.id, 50)
            .map_err(ApiError::from_anyhow)?;
        let specialist_jobs = board
            .list_specialist_jobs(Some(&build.id), None)
            .map_err(ApiError::from_anyhow)?;
        let turn_runs = board
            .list_turn_runs(Some(&build.id), 100)
            .map_err(ApiError::from_anyhow)?;

        Ok(BuildDetailApiResponse {
            build,
            ticket,
            channel,
            verify_receipts,
            specialist_jobs,
            turn_runs,
        })
    })
    .await
    .map_err(|e| ApiError::Internal(format!("build detail task failed: {e}")))??;

    Ok(json_response(StatusCode::OK, &resp))
}

async fn get_channel_messages(
    State(state): State<Arc<AppState>>,
    AxumPath(id): AxumPath<String>,
    ApiQuery(query): ApiQuery<MessagesQuery>,
) -> Result<Response, ApiError> {
    let limit = match query.limit {
        Some(l) if l <= 0 => {
            return Err(ApiError::BadRequest(
                "query parameter `limit` must be a positive integer".to_string(),
            ));
        }
        Some(l) => l.min(1000),
        None => 200,
    };
    if let Some(since) = query.since
        && since < 0
    {
        return Err(ApiError::BadRequest(
            "query parameter `since` must be >= 0".to_string(),
        ));
    }
    if let Some(thread) = query.thread
        && thread <= 0
    {
        return Err(ApiError::BadRequest(
            "query parameter `thread` must be a positive integer".to_string(),
        ));
    }

    let cid = normalize_channel_id(&id);
    let db_path = state.db_path.clone();

    let resp = tokio::task::spawn_blocking(move || -> Result<ChannelMessagesResponse, ApiError> {
        let board = Board::open(&db_path).map_err(ApiError::from_anyhow)?;
        let Some(channel) = board.get_channel(&cid).map_err(ApiError::from_anyhow)? else {
            return Err(ApiError::NotFound(format!("channel not found: #{cid}")));
        };

        if let Some(tid) = query.thread {
            let parent = board.get_message(tid).map_err(ApiError::from_anyhow)?;
            match parent {
                Some(m) if m.channel_id == cid => {}
                _ => {
                    return Err(ApiError::NotFound(format!(
                        "thread message #{tid} not found in #{cid}"
                    )));
                }
            }
        }

        let last_read_message_id = board
            .get_cursor("user", &cid)
            .map_err(ApiError::from_anyhow)?;
        let messages = board
            .read_messages(Some(&cid), query.thread, query.since, limit)
            .map_err(ApiError::from_anyhow)?;
        let pinned_summary = channel.pinned_summary.clone();

        Ok(ChannelMessagesResponse {
            channel,
            pinned_summary,
            last_read_message_id,
            messages,
        })
    })
    .await
    .map_err(|e| ApiError::Internal(format!("channel messages task failed: {e}")))??;

    Ok(json_response(StatusCode::OK, &resp))
}

async fn post_channel_message(
    State(state): State<Arc<AppState>>,
    AxumPath(id): AxumPath<String>,
    ApiJson(req): ApiJson<PostMessageRequest>,
) -> Result<Response, ApiError> {
    if req.body.trim().is_empty() {
        return Err(ApiError::BadRequest(
            "message `body` must not be empty".to_string(),
        ));
    }
    if let Some(tid) = req.thread_id
        && tid <= 0
    {
        return Err(ApiError::BadRequest(
            "`thread_id` must be a positive integer".to_string(),
        ));
    }

    let cid = normalize_channel_id(&id);
    let repo_root = state.repo_root.clone();
    let db_path = state.db_path.clone();

    let message =
        tokio::task::spawn_blocking(move || -> Result<crate::board::Message, ApiError> {
            let board = Board::open(&db_path).map_err(ApiError::from_anyhow)?;
            if board
                .get_channel(&cid)
                .map_err(ApiError::from_anyhow)?
                .is_none()
            {
                return Err(ApiError::NotFound(format!("channel not found: #{cid}")));
            }

            let resolved_thread_id = if let Some(tid) = req.thread_id {
                let Some(parent) = board.get_message(tid).map_err(ApiError::from_anyhow)? else {
                    return Err(ApiError::BadRequest(format!(
                        "parent thread message #{tid} does not exist"
                    )));
                };
                if parent.channel_id != cid {
                    return Err(ApiError::BadRequest(format!(
                        "parent thread message #{tid} does not belong to #{cid}"
                    )));
                }
                Some(parent.thread_id.unwrap_or(parent.id))
            } else {
                None
            };
            drop(board);

            // Always enforce `actor = "user"` regardless of AB_ACTOR in process env.
            let svc = Service::for_repo(repo_root, "user".to_string(), None)
                .map_err(ApiError::from_anyhow)?;
            svc.msg_post(&cid, &req.body, resolved_thread_id, &[])
                .map_err(ApiError::from_anyhow)
        })
        .await
        .map_err(|e| ApiError::Internal(format!("post message task failed: {e}")))??;

    Ok(json_response(StatusCode::CREATED, &message))
}

async fn post_channel_ack(
    State(state): State<Arc<AppState>>,
    AxumPath(id): AxumPath<String>,
    OptionalApiJson(req): OptionalApiJson<AckRequest>,
) -> Result<Response, ApiError> {
    if let Some(last_id) = req.last_message_id
        && last_id < 0
    {
        return Err(ApiError::BadRequest(
            "`last_message_id` must be >= 0".to_string(),
        ));
    }

    let cid = normalize_channel_id(&id);
    let db_path = state.db_path.clone();

    let resp = tokio::task::spawn_blocking(move || -> Result<AckResponse, ApiError> {
        let mut board = Board::open(&db_path).map_err(ApiError::from_anyhow)?;
        if board
            .get_channel(&cid)
            .map_err(ApiError::from_anyhow)?
            .is_none()
        {
            return Err(ApiError::NotFound(format!("channel not found: #{cid}")));
        }

        let latest = board
            .latest_message_id(&cid)
            .map_err(ApiError::from_anyhow)?;
        // Clamp requested cursor to the channel's latest message so a bogus huge ID
        // cannot permanently silence future messages.
        let target_id = req.last_message_id.map(|v| v.min(latest)).unwrap_or(latest);
        board
            .set_cursor("user", &cid, target_id)
            .map_err(ApiError::from_anyhow)?;
        let last_read_message_id = board
            .get_cursor("user", &cid)
            .map_err(ApiError::from_anyhow)?;
        let unread_count = board
            .unread_count_for_channel("user", &cid)
            .map_err(ApiError::from_anyhow)?;

        Ok(AckResponse {
            channel_id: cid,
            actor: "user",
            last_read_message_id,
            unread_count,
        })
    })
    .await
    .map_err(|e| ApiError::Internal(format!("ack task failed: {e}")))??;

    Ok(json_response(StatusCode::OK, &resp))
}

async fn get_run_detail(
    State(state): State<Arc<AppState>>,
    AxumPath(turn_id): AxumPath<String>,
    ApiQuery(query): ApiQuery<RunQuery>,
) -> Result<Response, ApiError> {
    let include_raw = query.raw.unwrap_or(false);
    let repo_root = state.repo_root.clone();
    let db_path = state.db_path.clone();

    enum RunOutcome {
        Json(RunDetailResponse),
        StreamRaw {
            turn_run: TurnRun,
            events: Vec<TurnStreamEvent>,
            next_offset: u64,
            file: File,
        },
    }

    let outcome = tokio::task::spawn_blocking(move || -> Result<RunOutcome, ApiError> {
        let board = Board::open(&db_path).map_err(ApiError::from_anyhow)?;
        let Some(turn_run) = board
            .get_turn_run(&turn_id)
            .map_err(ApiError::from_anyhow)?
        else {
            return Err(ApiError::NotFound(format!("turn run not found: {turn_id}")));
        };

        let Some(rel_path) = turn_run.transcript_path.as_deref() else {
            return Ok(RunOutcome::Json(RunDetailResponse {
                turn_run,
                transcript_available: false,
                events: Vec::new(),
                next_offset: 0,
                raw_log: None,
            }));
        };

        let full_path = resolve_artifact_path(&repo_root, rel_path)?;
        match fs::metadata(&full_path) {
            Ok(_) => {}
            Err(err) if err.kind() == ErrorKind::NotFound => {
                return Ok(RunOutcome::Json(RunDetailResponse {
                    turn_run,
                    transcript_available: false,
                    events: Vec::new(),
                    next_offset: 0,
                    raw_log: None,
                }));
            }
            Err(err) => {
                return Err(ApiError::Internal(format!(
                    "failed to stat transcript: {err}"
                )));
            }
        }

        let (events, next_offset) =
            read_transcript_events_from_offset(&full_path, &turn_run.runner, 0)
                .map_err(ApiError::from_anyhow)?;

        if include_raw {
            // Revalidate containment immediately before opening for streaming.
            let verified_path = resolve_artifact_path(&repo_root, rel_path)?;
            match File::open(&verified_path) {
                Ok(file) => Ok(RunOutcome::StreamRaw {
                    turn_run,
                    events,
                    next_offset,
                    file,
                }),
                Err(err) if err.kind() == ErrorKind::NotFound => {
                    Ok(RunOutcome::Json(RunDetailResponse {
                        turn_run,
                        transcript_available: false,
                        events: Vec::new(),
                        next_offset: 0,
                        raw_log: None,
                    }))
                }
                Err(err) => Err(ApiError::Internal(format!(
                    "failed to open transcript: {err}"
                ))),
            }
        } else {
            Ok(RunOutcome::Json(RunDetailResponse {
                turn_run,
                transcript_available: true,
                events,
                next_offset,
                raw_log: None,
            }))
        }
    })
    .await
    .map_err(|e| ApiError::Internal(format!("run detail task failed: {e}")))??;

    match outcome {
        RunOutcome::Json(resp) => Ok(json_response(StatusCode::OK, &resp)),
        RunOutcome::StreamRaw {
            turn_run,
            events,
            next_offset,
            file,
        } => {
            let turn_json = serde_json::to_string(&turn_run)
                .map_err(|e| ApiError::Internal(format!("failed to serialize turn_run: {e}")))?;
            let events_json = serde_json::to_string(&events)
                .map_err(|e| ApiError::Internal(format!("failed to serialize events: {e}")))?;
            let prefix = format!(
                "{{\"turn_run\":{turn_json},\"transcript_available\":true,\"events\":{events_json},\"next_offset\":{next_offset},\"raw_log\":\""
            );
            Ok(stream_json_with_escaped_file(
                prefix,
                "\"}".to_string(),
                file,
                state.shutdown_rx.clone(),
            ))
        }
    }
}

async fn get_receipt_detail(
    State(state): State<Arc<AppState>>,
    AxumPath(receipt_id): AxumPath<String>,
) -> Result<Response, ApiError> {
    let repo_root = state.repo_root.clone();
    let db_path = state.db_path.clone();

    enum ReceiptOutcome {
        Unavailable(VerifyReceipt),
        Stream { receipt: VerifyReceipt, file: File },
    }

    let outcome = tokio::task::spawn_blocking(move || -> Result<ReceiptOutcome, ApiError> {
        let board = Board::open(&db_path).map_err(ApiError::from_anyhow)?;
        let Some(receipt) = board
            .get_verify_receipt(&receipt_id)
            .map_err(ApiError::from_anyhow)?
        else {
            return Err(ApiError::NotFound(format!(
                "verify receipt not found: {receipt_id}"
            )));
        };

        let full_path = resolve_artifact_path(&repo_root, &receipt.log_path)?;
        match File::open(&full_path) {
            Ok(file) => Ok(ReceiptOutcome::Stream { receipt, file }),
            Err(err) if err.kind() == ErrorKind::NotFound => {
                Ok(ReceiptOutcome::Unavailable(receipt))
            }
            Err(err) => Err(ApiError::Internal(format!(
                "failed to open receipt log: {err}"
            ))),
        }
    })
    .await
    .map_err(|e| ApiError::Internal(format!("receipt detail task failed: {e}")))??;

    match outcome {
        ReceiptOutcome::Unavailable(receipt) => Ok(json_response(
            StatusCode::OK,
            &ReceiptUnavailableResponse {
                receipt,
                log_available: false,
                log: None,
            },
        )),
        ReceiptOutcome::Stream { receipt, file } => {
            let receipt_json = serde_json::to_string(&receipt)
                .map_err(|e| ApiError::Internal(format!("failed to serialize receipt: {e}")))?;
            let prefix = format!("{{\"receipt\":{receipt_json},\"log_available\":true,\"log\":\"");
            Ok(stream_json_with_escaped_file(
                prefix,
                "\"}".to_string(),
                file,
                state.shutdown_rx.clone(),
            ))
        }
    }
}

// --- Chunked JSON String File Streamer ---

/// Streams a JSON object response whose final string field contains the complete,
/// untruncated contents of `file` (UTF-8 multi-byte boundary safe and RFC 8259
/// JSON-escaped).
///
/// Each 64 KiB read executes in `spawn_blocking` without calling `blocking_send`,
/// while the async producer loop performs shutdown-aware / receiver-closure-aware
/// channel sends so runtime shutdown never hangs.
fn stream_json_with_escaped_file(
    prefix: String,
    suffix: String,
    file: File,
    mut shutdown_rx: watch::Receiver<bool>,
) -> Response {
    let (tx, rx) = mpsc::channel::<io::Result<Bytes>>(FILE_STREAM_CHANNEL_CAPACITY);

    tokio::spawn(async move {
        if !send_body_chunk(&tx, &mut shutdown_rx, Ok(Bytes::from(prefix))).await {
            return;
        }

        let mut file_opt = Some(file);
        let mut read_buf = vec![0u8; FILE_STREAM_CHUNK_BYTES];
        let mut encoder = JsonStringStreamEncoder::default();

        loop {
            if *shutdown_rx.borrow() || tx.is_closed() {
                return;
            }
            let Some(mut f) = file_opt.take() else {
                return;
            };
            let mut buf = std::mem::take(&mut read_buf);
            let read_res = tokio::task::spawn_blocking(move || {
                let n = f.read(&mut buf);
                (f, buf, n)
            })
            .await;

            let (f, buf, n_res) = match read_res {
                Ok(tuple) => tuple,
                Err(join_err) => {
                    let _ = send_body_chunk(
                        &tx,
                        &mut shutdown_rx,
                        Err(io::Error::other(format!(
                            "file reader task failed: {join_err}"
                        ))),
                    )
                    .await;
                    return;
                }
            };
            file_opt = Some(f);
            read_buf = buf;

            match n_res {
                Ok(0) => {
                    let mut final_chunk = Vec::new();
                    encoder.finish(&mut final_chunk);
                    final_chunk.extend_from_slice(suffix.as_bytes());
                    let _ =
                        send_body_chunk(&tx, &mut shutdown_rx, Ok(Bytes::from(final_chunk))).await;
                    return;
                }
                Ok(n) => {
                    let mut encoded = Vec::with_capacity(n + 64);
                    encoder.encode_chunk(&read_buf[..n], &mut encoded);
                    if !encoded.is_empty()
                        && !send_body_chunk(&tx, &mut shutdown_rx, Ok(Bytes::from(encoded))).await
                    {
                        return;
                    }
                }
                Err(err) if err.kind() == ErrorKind::Interrupted => continue,
                Err(err) => {
                    // Abort chunked body on mid-stream I/O error rather than
                    // closing the JSON string with silently truncated content.
                    let _ = send_body_chunk(&tx, &mut shutdown_rx, Err(err)).await;
                    return;
                }
            }
        }
    });

    let body = Body::from_stream(ReceiverStream::new(rx));
    let mut resp = Response::new(body);
    *resp.status_mut() = StatusCode::OK;
    resp.headers_mut()
        .insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    resp.headers_mut().insert(X_CONTENT_TYPE_OPTIONS, NOSNIFF);
    resp
}

#[derive(Default)]
struct JsonStringStreamEncoder {
    pending_utf8: Vec<u8>,
}

impl JsonStringStreamEncoder {
    fn encode_chunk(&mut self, mut chunk: &[u8], out: &mut Vec<u8>) {
        if !self.pending_utf8.is_empty() {
            while !self.pending_utf8.is_empty() && !chunk.is_empty() {
                let take = chunk.len().min(4);
                self.pending_utf8.extend_from_slice(&chunk[..take]);
                chunk = &chunk[take..];

                let mut drained = false;
                loop {
                    match std::str::from_utf8(&self.pending_utf8) {
                        Ok(s) => {
                            write_json_escaped(s, out);
                            self.pending_utf8.clear();
                            drained = true;
                            break;
                        }
                        Err(err) => {
                            let valid = err.valid_up_to();
                            if valid > 0 {
                                let valid_str = std::str::from_utf8(&self.pending_utf8[..valid])
                                    .expect("valid_up_to prefix is valid UTF-8");
                                write_json_escaped(valid_str, out);
                            }
                            if let Some(err_len) = err.error_len() {
                                out.extend_from_slice("\u{FFFD}".as_bytes());
                                self.pending_utf8.drain(..valid + err_len);
                            } else {
                                if valid > 0 {
                                    self.pending_utf8.drain(..valid);
                                }
                                break;
                            }
                        }
                    }
                }
                if drained {
                    break;
                }
            }
        }

        if chunk.is_empty() {
            return;
        }

        let mut slice = chunk;
        while !slice.is_empty() {
            match std::str::from_utf8(slice) {
                Ok(s) => {
                    write_json_escaped(s, out);
                    break;
                }
                Err(err) => {
                    let valid = err.valid_up_to();
                    if valid > 0 {
                        let valid_str = std::str::from_utf8(&slice[..valid])
                            .expect("valid_up_to prefix is valid UTF-8");
                        write_json_escaped(valid_str, out);
                    }
                    if let Some(err_len) = err.error_len() {
                        out.extend_from_slice("\u{FFFD}".as_bytes());
                        slice = &slice[valid + err_len..];
                    } else {
                        self.pending_utf8.extend_from_slice(&slice[valid..]);
                        break;
                    }
                }
            }
        }
    }

    fn finish(&mut self, out: &mut Vec<u8>) {
        if !self.pending_utf8.is_empty() {
            let lossy = String::from_utf8_lossy(&self.pending_utf8);
            write_json_escaped(&lossy, out);
            self.pending_utf8.clear();
        }
    }
}

fn write_json_escaped(s: &str, out: &mut Vec<u8>) {
    let bytes = s.as_bytes();
    let mut start = 0usize;
    for (i, &b) in bytes.iter().enumerate() {
        let escaped: Option<&[u8]> = match b {
            b'"' => Some(b"\\\""),
            b'\\' => Some(b"\\\\"),
            0x08 => Some(b"\\b"),
            0x0c => Some(b"\\f"),
            b'\n' => Some(b"\\n"),
            b'\r' => Some(b"\\r"),
            b'\t' => Some(b"\\t"),
            0x00..=0x1f => None,
            _ => continue,
        };
        if start < i {
            out.extend_from_slice(&bytes[start..i]);
        }
        if let Some(seq) = escaped {
            out.extend_from_slice(seq);
        } else {
            const HEX: &[u8; 16] = b"0123456789abcdef";
            out.extend_from_slice(&[
                b'\\',
                b'u',
                b'0',
                b'0',
                HEX[(b >> 4) as usize],
                HEX[(b & 0x0f) as usize],
            ]);
        }
        start = i + 1;
    }
    if start < bytes.len() {
        out.extend_from_slice(&bytes[start..]);
    }
}

// --- SSE Handlers ---

async fn stream_run_events(
    State(state): State<Arc<AppState>>,
    AxumPath(turn_id): AxumPath<String>,
) -> Result<Response, ApiError> {
    let repo_root = state.repo_root.clone();
    let db_path = state.db_path.clone();
    let check_turn_id = turn_id.clone();

    // Pre-validate turn existence (404) and artifact containment (403) before opening SSE.
    tokio::task::spawn_blocking(move || -> Result<(), ApiError> {
        let board = Board::open(&db_path).map_err(ApiError::from_anyhow)?;
        let Some(turn_run) = board
            .get_turn_run(&check_turn_id)
            .map_err(ApiError::from_anyhow)?
        else {
            return Err(ApiError::NotFound(format!(
                "turn run not found: {check_turn_id}"
            )));
        };
        if let Some(rel) = turn_run.transcript_path.as_deref() {
            let _ = resolve_artifact_path(&repo_root, rel)?;
        }
        Ok(())
    })
    .await
    .map_err(|e| ApiError::Internal(format!("run stream precheck failed: {e}")))??;

    let (tx, rx) = mpsc::channel::<Result<Event, Infallible>>(SSE_CHANNEL_CAPACITY);
    let mut shutdown_rx = state.shutdown_rx.clone();
    let repo_root = state.repo_root.clone();
    let db_path = state.db_path.clone();

    tokio::spawn(async move {
        if !send_sse_event(&tx, &mut shutdown_rx, Event::default().comment("connected")).await {
            return;
        }

        let mut offset = 0u64;
        let mut seq = 0u64;
        let mut consecutive_transient = 0u32;

        loop {
            if *shutdown_rx.borrow() || tx.is_closed() {
                break;
            }

            let db_clone = db_path.clone();
            let repo_clone = repo_root.clone();
            let tid_clone = turn_id.clone();
            let poll_offset = offset;

            enum PollError {
                Transient(String),
                Fatal(String),
            }

            let poll_res = tokio::task::spawn_blocking(
                move || -> Result<(TurnRun, Vec<TurnStreamEvent>, u64), PollError> {
                    let board = Board::open(&db_clone).map_err(|e| {
                        if is_transient_sqlite_error(&e) {
                            PollError::Transient(format!("{e:#}"))
                        } else {
                            PollError::Fatal(format!("{e:#}"))
                        }
                    })?;

                    // Read turn_run FIRST so that if ended_at is set, any transcript bytes
                    // flushed prior to finish_turn_run are guaranteed visible below.
                    let turn_run = match board.get_turn_run(&tid_clone) {
                        Ok(Some(r)) => r,
                        Ok(None) => {
                            return Err(PollError::Fatal(format!(
                                "turn run `{tid_clone}` no longer exists"
                            )));
                        }
                        Err(e) => {
                            return Err(if is_transient_sqlite_error(&e) {
                                PollError::Transient(format!("{e:#}"))
                            } else {
                                PollError::Fatal(format!("{e:#}"))
                            });
                        }
                    };

                    let mut next_offset = poll_offset;
                    let mut events = Vec::new();

                    if let Some(rel) = turn_run.transcript_path.as_deref() {
                        // Revalidate containment on every poll in case a symlink appeared.
                        let full_path = match resolve_artifact_path(&repo_clone, rel) {
                            Ok(p) => p,
                            Err(ApiError::Forbidden(m)) => return Err(PollError::Fatal(m)),
                            Err(ApiError::Internal(m)) => return Err(PollError::Fatal(m)),
                            Err(ApiError::BadRequest(m) | ApiError::NotFound(m)) => {
                                return Err(PollError::Fatal(m));
                            }
                        };

                        match fs::metadata(&full_path) {
                            Ok(meta) => {
                                let file_len = meta.len();
                                let read_from = if file_len < poll_offset {
                                    0
                                } else {
                                    poll_offset
                                };
                                if file_len > read_from {
                                    let (parsed, new_off) = read_transcript_events_from_offset(
                                        &full_path,
                                        &turn_run.runner,
                                        read_from,
                                    )
                                    .map_err(|e| PollError::Fatal(format!("{e:#}")))?;
                                    events = parsed;
                                    next_offset = new_off;
                                } else {
                                    next_offset = read_from;
                                }
                            }
                            Err(err) if err.kind() == ErrorKind::NotFound => {}
                            Err(err) => {
                                return Err(PollError::Fatal(format!(
                                    "failed to stat transcript: {err}"
                                )));
                            }
                        }
                    }

                    Ok((turn_run, events, next_offset))
                },
            )
            .await;

            match poll_res {
                Ok(Ok((turn_run, events, next_offset))) => {
                    consecutive_transient = 0;
                    offset = next_offset;

                    for ev in events {
                        seq += 1;
                        let data = match serde_json::to_string(&ev) {
                            Ok(s) => s,
                            Err(e) => {
                                let err_payload = serde_json::json!({
                                    "error": format!("failed to serialize turn event: {e}")
                                });
                                let _ = send_sse_event(
                                    &tx,
                                    &mut shutdown_rx,
                                    Event::default()
                                        .event("stream_error")
                                        .data(err_payload.to_string()),
                                )
                                .await;
                                return;
                            }
                        };
                        let sse_ev = Event::default()
                            .id(seq.to_string())
                            .event("turn_event")
                            .data(data);
                        if !send_sse_event(&tx, &mut shutdown_rx, sse_ev).await {
                            return;
                        }
                    }

                    if turn_run.ended_at.is_some() {
                        let done_payload = serde_json::json!({
                            "turn_run": turn_run,
                            "events_emitted": seq,
                        });
                        let _ = send_sse_event(
                            &tx,
                            &mut shutdown_rx,
                            Event::default()
                                .event("turn_done")
                                .data(done_payload.to_string()),
                        )
                        .await;
                        return;
                    }
                }
                Ok(Err(PollError::Transient(msg))) => {
                    consecutive_transient += 1;
                    if consecutive_transient > MAX_TRANSIENT_POLL_ERRORS {
                        let err_payload = serde_json::json!({ "error": msg });
                        let _ = send_sse_event(
                            &tx,
                            &mut shutdown_rx,
                            Event::default()
                                .event("stream_error")
                                .data(err_payload.to_string()),
                        )
                        .await;
                        return;
                    }
                }
                Ok(Err(PollError::Fatal(msg))) => {
                    let err_payload = serde_json::json!({ "error": msg });
                    let _ = send_sse_event(
                        &tx,
                        &mut shutdown_rx,
                        Event::default()
                            .event("stream_error")
                            .data(err_payload.to_string()),
                    )
                    .await;
                    return;
                }
                Err(join_err) => {
                    let err_payload = serde_json::json!({
                        "error": format!("run stream poller failed: {join_err}")
                    });
                    let _ = send_sse_event(
                        &tx,
                        &mut shutdown_rx,
                        Event::default()
                            .event("stream_error")
                            .data(err_payload.to_string()),
                    )
                    .await;
                    return;
                }
            }

            if !sleep_or_shutdown(RUN_STREAM_POLL_INTERVAL, &mut shutdown_rx).await {
                break;
            }
        }
    });

    let mut resp = Sse::new(ReceiverStream::new(rx))
        .keep_alive(
            KeepAlive::new()
                .interval(SSE_HEARTBEAT_INTERVAL)
                .text("heartbeat"),
        )
        .into_response();
    resp.headers_mut().insert(X_CONTENT_TYPE_OPTIONS, NOSNIFF);
    Ok(resp)
}

struct EventsBaseline {
    snapshot: BoardChangeSnapshot,
    config_token: (String, String),
    tracked_active: HashMap<String, TurnRun>,
    seen_recent: HashMap<String, TurnRun>,
}

struct EventsPollBatch {
    snapshot: BoardChangeSnapshot,
    config_token: (String, String),
    new_messages: Vec<crate::board::Message>,
    current_active: Vec<TurnRun>,
    current_recent: Vec<TurnRun>,
    resolved_missing_active: HashMap<String, TurnRun>,
}

fn load_events_baseline(
    db_path: &Path,
    repo_root: &Path,
    startup_cfg: &Config,
) -> Result<EventsBaseline> {
    let board = Board::open(db_path)?;
    let (snapshot, active_runs, recent_runs) = board.events_baseline_snapshot("user")?;
    let config_token = config_overview_token(repo_root, startup_cfg);
    let tracked_active = active_runs.into_iter().map(|r| (r.id.clone(), r)).collect();
    let seen_recent = recent_runs.into_iter().map(|r| (r.id.clone(), r)).collect();
    Ok(EventsBaseline {
        snapshot,
        config_token,
        tracked_active,
        seen_recent,
    })
}

async fn stream_board_events(State(state): State<Arc<AppState>>) -> Result<Response, ApiError> {
    let mut shutdown_rx = state.shutdown_rx.clone();
    let repo_root = state.repo_root.clone();
    let db_path = state.db_path.clone();
    let startup_cfg = state.startup_config.clone();

    let (tx, rx) = mpsc::channel::<Result<Event, Infallible>>(SSE_CHANNEL_CAPACITY);

    if !*shutdown_rx.borrow() {
        // Establish the initial Board baseline BEFORE returning the HTTP SSE response
        // headers or emitting `: connected`, so mutations arriving immediately after
        // the client observes the stream are never silently absorbed into the baseline.
        let init_db = db_path.clone();
        let init_repo = repo_root.clone();
        let init_cfg = startup_cfg.clone();
        #[cfg(test)]
        let before_hook = state.events_baseline_before_hook.clone();
        #[cfg(test)]
        let after_hook = state.events_baseline_after_hook.clone();

        let baseline_handle = tokio::task::spawn_blocking(move || -> Result<EventsBaseline> {
            #[cfg(test)]
            if let Some(hook) = before_hook {
                hook();
            }
            let baseline = load_events_baseline(&init_db, &init_repo, &init_cfg)?;
            #[cfg(test)]
            if let Some(hook) = after_hook {
                hook();
            }
            Ok(baseline)
        });

        let mut init_shutdown = shutdown_rx.clone();
        let baseline_opt = tokio::select! {
            biased;
            _ = wait_for_shutdown(&mut init_shutdown) => None,
            res = baseline_handle => {
                let baseline = res
                    .map_err(|e| ApiError::Internal(format!("events baseline task failed: {e}")))?
                    .map_err(ApiError::from_anyhow)?;
                Some(baseline)
            }
        };

        if let Some(baseline) = baseline_opt
            && !*shutdown_rx.borrow()
        {
            // Queue the initial `: connected` comment synchronously now that the
            // baseline is established; the freshly created channel has capacity 64.
            let _ = tx.try_send(Ok(Event::default().comment("connected")));

            tokio::spawn(async move {
                let mut last_snapshot = baseline.snapshot;
                let mut last_config_token = baseline.config_token;
                let mut last_message_id = last_snapshot.latest_message_id;
                let mut tracked_active = baseline.tracked_active;
                let mut seen_recent = baseline.seen_recent;
                let mut consecutive_transient = 0u32;

                loop {
                    if !sleep_or_shutdown(EVENTS_POLL_INTERVAL, &mut shutdown_rx).await {
                        break;
                    }
                    if *shutdown_rx.borrow() || tx.is_closed() {
                        break;
                    }

                    let poll_db = db_path.clone();
                    let poll_repo = repo_root.clone();
                    let poll_cfg = startup_cfg.clone();
                    let since_msg_id = last_message_id;
                    let active_ids: Vec<String> = tracked_active.keys().cloned().collect();

                    let poll_res =
                        tokio::task::spawn_blocking(move || -> Result<EventsPollBatch> {
                            let board = Board::open(&poll_db)?;
                            let snapshot = board.change_snapshot("user")?;
                            let config_token = config_overview_token(&poll_repo, &poll_cfg);

                            let mut new_messages = Vec::new();
                            if snapshot.latest_message_id > since_msg_id {
                                let mut cursor = since_msg_id;
                                loop {
                                    let page =
                                        board.read_messages(None, None, Some(cursor), 500)?;
                                    let page_len = page.len();
                                    if let Some(last) = page.last() {
                                        cursor = last.id;
                                    }
                                    new_messages.extend(page);
                                    if page_len < 500 {
                                        break;
                                    }
                                }
                            }

                            let current_active = board.list_active_turn_runs()?;
                            let current_recent = board.list_turn_runs(None, 50)?;

                            let active_set: HashSet<&str> =
                                current_active.iter().map(|r| r.id.as_str()).collect();
                            let recent_map: HashMap<&str, &TurnRun> =
                                current_recent.iter().map(|r| (r.id.as_str(), r)).collect();

                            let mut resolved_missing_active = HashMap::new();
                            let mut need_db_lookup = Vec::new();
                            for id in active_ids {
                                if !active_set.contains(id.as_str()) {
                                    if let Some(&run) = recent_map.get(id.as_str()) {
                                        resolved_missing_active.insert(id, run.clone());
                                    } else {
                                        need_db_lookup.push(id);
                                    }
                                }
                            }
                            if !need_db_lookup.is_empty() {
                                for run in board.get_turn_runs_by_ids(&need_db_lookup)? {
                                    resolved_missing_active.insert(run.id.clone(), run);
                                }
                            }

                            Ok(EventsPollBatch {
                                snapshot,
                                config_token,
                                new_messages,
                                current_active,
                                current_recent,
                                resolved_missing_active,
                            })
                        })
                        .await;

                    match poll_res {
                        Ok(Ok(batch)) => {
                            consecutive_transient = 0;

                            // 1. Emit `event: message` for new messages.
                            for msg in batch.new_messages {
                                let data = match serde_json::to_string(&msg) {
                                    Ok(s) => s,
                                    Err(e) => {
                                        let payload = serde_json::json!({
                                            "error": format!("failed to serialize message: {e}")
                                        });
                                        let _ = send_sse_event(
                                            &tx,
                                            &mut shutdown_rx,
                                            Event::default()
                                                .event("stream_error")
                                                .data(payload.to_string()),
                                        )
                                        .await;
                                        return;
                                    }
                                };
                                let ev = Event::default()
                                    .id(msg.id.to_string())
                                    .event("message")
                                    .data(data);
                                if !send_sse_event(&tx, &mut shutdown_rx, ev).await {
                                    return;
                                }
                                last_message_id = last_message_id.max(msg.id);
                            }

                            // 2. Emit `event: turn_update` for active turns, completed tracked active
                            //    turns (even past the recent-50 window), and fast recent turns.
                            let mut emitted_ids: HashSet<String> = HashSet::new();
                            let current_active_ids: HashSet<String> =
                                batch.current_active.iter().map(|r| r.id.clone()).collect();

                            for run in batch.current_active {
                                if tracked_active.get(&run.id) != Some(&run) {
                                    let data = serde_json::to_string(&run).unwrap_or_default();
                                    if !send_sse_event(
                                        &tx,
                                        &mut shutdown_rx,
                                        Event::default().event("turn_update").data(data),
                                    )
                                    .await
                                    {
                                        return;
                                    }
                                    emitted_ids.insert(run.id.clone());
                                    tracked_active.insert(run.id.clone(), run);
                                }
                            }

                            let mut missing_active_ids: Vec<String> = tracked_active
                                .keys()
                                .filter(|id| !current_active_ids.contains(*id))
                                .cloned()
                                .collect();
                            missing_active_ids.sort();

                            for id in missing_active_ids {
                                if let Some(completed_run) = batch.resolved_missing_active.get(&id)
                                {
                                    let data =
                                        serde_json::to_string(completed_run).unwrap_or_default();
                                    if !send_sse_event(
                                        &tx,
                                        &mut shutdown_rx,
                                        Event::default().event("turn_update").data(data),
                                    )
                                    .await
                                    {
                                        return;
                                    }
                                    emitted_ids.insert(id.clone());
                                }
                                tracked_active.remove(&id);
                            }

                            let mut next_seen_recent =
                                HashMap::with_capacity(batch.current_recent.len());
                            for run in batch.current_recent {
                                if !emitted_ids.contains(&run.id)
                                    && seen_recent.get(&run.id) != Some(&run)
                                {
                                    let data = serde_json::to_string(&run).unwrap_or_default();
                                    if !send_sse_event(
                                        &tx,
                                        &mut shutdown_rx,
                                        Event::default().event("turn_update").data(data),
                                    )
                                    .await
                                    {
                                        return;
                                    }
                                    emitted_ids.insert(run.id.clone());
                                }
                                next_seen_recent.insert(run.id.clone(), run);
                            }
                            seen_recent = next_seen_recent;

                            // 3. Emit `event: board_update` when any tracked snapshot slice or config changed.
                            let reasons = diff_snapshot_reasons(
                                &last_snapshot,
                                &batch.snapshot,
                                &last_config_token,
                                &batch.config_token,
                            );
                            if !reasons.is_empty() {
                                let payload = serde_json::json!({
                                    "ts": now_rfc3339(),
                                    "reasons": reasons,
                                });
                                if !send_sse_event(
                                    &tx,
                                    &mut shutdown_rx,
                                    Event::default()
                                        .event("board_update")
                                        .data(payload.to_string()),
                                )
                                .await
                                {
                                    return;
                                }
                                last_snapshot = batch.snapshot;
                                last_config_token = batch.config_token;
                            }
                        }
                        Ok(Err(err)) => {
                            if is_transient_sqlite_error(&err) {
                                consecutive_transient += 1;
                                if consecutive_transient <= MAX_TRANSIENT_POLL_ERRORS {
                                    continue;
                                }
                            }
                            let payload = serde_json::json!({ "error": format!("{err:#}") });
                            let _ = send_sse_event(
                                &tx,
                                &mut shutdown_rx,
                                Event::default()
                                    .event("stream_error")
                                    .data(payload.to_string()),
                            )
                            .await;
                            return;
                        }
                        Err(join_err) => {
                            let payload = serde_json::json!({
                                "error": format!("events poller failed: {join_err}")
                            });
                            let _ = send_sse_event(
                                &tx,
                                &mut shutdown_rx,
                                Event::default()
                                    .event("stream_error")
                                    .data(payload.to_string()),
                            )
                            .await;
                            return;
                        }
                    }
                }
            });
        }
    }

    let mut resp = Sse::new(ReceiverStream::new(rx))
        .keep_alive(
            KeepAlive::new()
                .interval(SSE_HEARTBEAT_INTERVAL)
                .text("heartbeat"),
        )
        .into_response();
    resp.headers_mut().insert(X_CONTENT_TYPE_OPTIONS, NOSNIFF);
    Ok(resp)
}

fn diff_snapshot_reasons(
    prev: &BoardChangeSnapshot,
    curr: &BoardChangeSnapshot,
    prev_cfg: &(String, String),
    curr_cfg: &(String, String),
) -> Vec<&'static str> {
    let mut reasons = Vec::new();
    if prev.latest_message_id != curr.latest_message_id || prev.message_count != curr.message_count
    {
        reasons.push("messages");
    }
    if prev.builds_digest != curr.builds_digest {
        reasons.push("builds");
    }
    if prev.tickets_digest != curr.tickets_digest {
        reasons.push("tickets");
    }
    if prev.channels_digest != curr.channels_digest {
        reasons.push("channels");
    }
    if prev.wakes_digest != curr.wakes_digest {
        reasons.push("wakes");
    }
    if prev.jobs_digest != curr.jobs_digest {
        reasons.push("jobs");
    }
    if prev.receipts_digest != curr.receipts_digest {
        reasons.push("receipts");
    }
    if prev.turns_digest != curr.turns_digest {
        reasons.push("turns");
    }
    if prev.user_cursors_digest != curr.user_cursors_digest {
        reasons.push("cursors");
    }
    if prev_cfg != curr_cfg {
        reasons.push("config");
    }
    reasons
}

// --- Artifact & Static Path Containment ---

/// Resolves an artifact-relative path strictly inside `<repo_root>/.autobuild/artifacts/`.
///
/// Rejects absolute paths, `..`/`.` segments, NULs, backslashes, symlink escapes,
/// and dangling symlinks with `403 Forbidden`. For not-yet-created targets, validates
/// the nearest existing ancestor inside `.autobuild/artifacts/`.
fn resolve_artifact_path(repo_root: &Path, rel_path: &str) -> Result<PathBuf, ApiError> {
    if rel_path.is_empty()
        || rel_path.contains('\0')
        || rel_path.contains('\\')
        || rel_path.starts_with('/')
    {
        return Err(ApiError::Forbidden(
            "artifact path must be a safe relative path".to_string(),
        ));
    }

    let mut normal_parts = Vec::new();
    for comp in Path::new(rel_path).components() {
        match comp {
            Component::Normal(seg) => normal_parts.push(seg),
            _ => {
                return Err(ApiError::Forbidden(
                    "artifact path contains forbidden path components".to_string(),
                ));
            }
        }
    }
    if normal_parts.is_empty() {
        return Err(ApiError::Forbidden(
            "artifact path must not be empty".to_string(),
        ));
    }

    let canon_repo = fs::canonicalize(repo_root)
        .map_err(|e| ApiError::Internal(format!("failed to canonicalize repo_root: {e}")))?;

    let state_dir = canon_repo.join(".autobuild");
    let canon_state = match fs::symlink_metadata(&state_dir) {
        Ok(_) => {
            let c = fs::canonicalize(&state_dir).map_err(|_| {
                ApiError::Forbidden("cannot verify .autobuild directory containment".to_string())
            })?;
            if !c.starts_with(&canon_repo) {
                return Err(ApiError::Forbidden(
                    ".autobuild directory escapes repository root".to_string(),
                ));
            }
            c
        }
        Err(err) if err.kind() == ErrorKind::NotFound => state_dir,
        Err(err) => {
            return Err(ApiError::Internal(format!(
                "failed to stat .autobuild directory: {err}"
            )));
        }
    };

    let artifacts_root = canon_state.join("artifacts");
    let (canon_artifacts, artifacts_exists) = match fs::symlink_metadata(&artifacts_root) {
        Ok(_) => {
            let c = fs::canonicalize(&artifacts_root).map_err(|_| {
                ApiError::Forbidden(
                    "cannot verify .autobuild/artifacts directory containment".to_string(),
                )
            })?;
            if !c.starts_with(&canon_repo) {
                return Err(ApiError::Forbidden(
                    ".autobuild/artifacts escapes repository root".to_string(),
                ));
            }
            (c, true)
        }
        Err(err) if err.kind() == ErrorKind::NotFound => (artifacts_root, false),
        Err(err) => {
            return Err(ApiError::Internal(format!(
                "failed to stat .autobuild/artifacts: {err}"
            )));
        }
    };

    if !artifacts_exists {
        let mut target = canon_artifacts;
        for part in normal_parts {
            target.push(part);
        }
        return Ok(target);
    }

    verify_path_within_root(&canon_artifacts, &normal_parts, ".autobuild/artifacts")
}

/// Walks `normal_parts` under an already-canonicalized `canon_root`, validating
/// every existing prefix (including symlinks) stays inside `canon_root`.
///
/// If a component does not yet exist, all existing ancestors up to that point
/// have already been canonicalized and verified inside `canon_root`.
fn verify_path_within_root(
    canon_root: &Path,
    normal_parts: &[&std::ffi::OsStr],
    root_label: &str,
) -> Result<PathBuf, ApiError> {
    let mut cur = canon_root.to_path_buf();
    for (idx, part) in normal_parts.iter().enumerate() {
        cur.push(part);
        match fs::symlink_metadata(&cur) {
            Ok(_) => {
                let canon = fs::canonicalize(&cur).map_err(|_| {
                    ApiError::Forbidden(format!(
                        "path component cannot be verified inside {root_label}"
                    ))
                })?;
                if !canon.starts_with(canon_root) {
                    return Err(ApiError::Forbidden(format!("path escapes {root_label}")));
                }
                cur = canon;
            }
            Err(err) if err.kind() == ErrorKind::NotFound => {
                for rest in &normal_parts[idx + 1..] {
                    cur.push(rest);
                }
                return Ok(cur);
            }
            Err(err) => {
                return Err(ApiError::Internal(format!(
                    "failed to stat path inside {root_label}: {err}"
                )));
            }
        }
    }
    Ok(cur)
}

/// Validates and decodes a static HTTP request URI path into a safe relative path
/// (empty string for `/`), rejecting traversal segments, mixed percent-encoded dot
/// segments, encoded separators (`%2f`/`%5c`), backslashes, and NUL bytes with 403.
fn validate_static_rel_path(raw_uri_path: &str) -> Result<String, ApiError> {
    if raw_uri_path.contains('\0') || raw_uri_path.contains('\\') {
        return Err(ApiError::Forbidden(
            "forbidden character in request path".to_string(),
        ));
    }

    let lower = raw_uri_path.to_ascii_lowercase();
    if lower.contains("%00")
        || lower.contains("%5c")
        || lower.contains("%2f")
        || lower.contains("%2e%2e")
    {
        return Err(ApiError::Forbidden(
            "forbidden percent-encoded sequence in request path".to_string(),
        ));
    }

    let decoded = percent_decode_utf8(raw_uri_path).ok_or_else(|| {
        ApiError::Forbidden("invalid percent-encoding in request path".to_string())
    })?;

    if decoded.contains('\0') || decoded.contains('\\') {
        return Err(ApiError::Forbidden(
            "forbidden character in decoded request path".to_string(),
        ));
    }

    let stripped = decoded.trim_start_matches('/').trim_end_matches('/');
    if stripped.is_empty() {
        return Ok(String::new());
    }

    let mut segments = Vec::new();
    for seg in stripped.split('/') {
        if seg.is_empty() {
            continue;
        }
        if seg == "." || seg == ".." {
            return Err(ApiError::Forbidden(
                "path traversal is forbidden".to_string(),
            ));
        }
        segments.push(seg);
    }

    let rel = segments.join("/");
    for comp in Path::new(&rel).components() {
        if !matches!(comp, Component::Normal(_)) {
            return Err(ApiError::Forbidden(
                "forbidden path component in request path".to_string(),
            ));
        }
    }

    Ok(rel)
}

fn percent_decode_utf8(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return None;
            }
            let hi = hex_val(bytes[i + 1])?;
            let lo = hex_val(bytes[i + 2])?;
            out.push((hi << 4) | lo);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn has_known_static_asset_extension(rel: &str) -> bool {
    let Some(ext) = Path::new(rel).extension().and_then(|e| e.to_str()) else {
        return false;
    };
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "js" | "mjs"
            | "css"
            | "map"
            | "wasm"
            | "png"
            | "jpg"
            | "jpeg"
            | "gif"
            | "svg"
            | "ico"
            | "webp"
            | "woff"
            | "woff2"
            | "ttf"
    )
}

fn mime_type_for_path(rel: &str) -> &'static str {
    let Some(ext) = Path::new(rel).extension().and_then(|e| e.to_str()) else {
        return "application/octet-stream";
    };
    match ext.to_ascii_lowercase().as_str() {
        "html" | "htm" => "text/html; charset=utf-8",
        "js" | "mjs" => "text/javascript; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "json" | "map" => "application/json; charset=utf-8",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "ico" => "image/x-icon",
        "webp" => "image/webp",
        "woff" => "font/woff",
        "woff2" => "font/woff2",
        "ttf" => "font/ttf",
        "wasm" => "application/wasm",
        "txt" => "text/plain; charset=utf-8",
        _ => "application/octet-stream",
    }
}

fn cache_control_for_asset(rel: &str, is_spa_fallback: bool) -> &'static str {
    if is_spa_fallback || rel == "index.html" {
        "no-cache"
    } else if rel.starts_with("assets/") {
        "public, max-age=31536000, immutable"
    } else {
        "no-cache"
    }
}

fn static_file_response(
    method: &Method,
    status: StatusCode,
    content_type: &'static str,
    cache_control: &'static str,
    body: Vec<u8>,
) -> Response {
    let body = if *method == Method::HEAD {
        Body::empty()
    } else {
        Body::from(body)
    };
    let mut resp = Response::new(body);
    *resp.status_mut() = status;
    resp.headers_mut()
        .insert(CONTENT_TYPE, HeaderValue::from_static(content_type));
    resp.headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static(cache_control));
    resp.headers_mut().insert(X_CONTENT_TYPE_OPTIONS, NOSNIFF);
    resp
}

async fn serve_static_asset(
    method: Method,
    State(state): State<Arc<AppState>>,
    uri: Uri,
) -> Response {
    let raw_path = uri.path();
    if raw_path == "/api" || raw_path.starts_with("/api/") {
        return ApiError::NotFound("API endpoint not found".to_string()).into_response();
    }

    if method != Method::GET && method != Method::HEAD {
        let mut resp = StatusCode::METHOD_NOT_ALLOWED.into_response();
        resp.headers_mut().insert(X_CONTENT_TYPE_OPTIONS, NOSNIFF);
        return resp;
    }

    let rel = match validate_static_rel_path(raw_path) {
        Ok(r) => r,
        Err(err) => return err.into_response(),
    };

    match &state.asset_source {
        UiAssetSource::ExternalDir(canon_dir) => {
            let canon_dir = canon_dir.clone();
            let rel_clone = rel.clone();

            enum DiskAsset {
                Found {
                    key: String,
                    bytes: Vec<u8>,
                    is_spa_fallback: bool,
                },
                NotFound,
            }

            let res = tokio::task::spawn_blocking(move || -> Result<DiskAsset, ApiError> {
                let requested = if rel_clone.is_empty() {
                    "index.html".to_string()
                } else {
                    rel_clone.clone()
                };
                let parts: Vec<&std::ffi::OsStr> = Path::new(&requested)
                    .components()
                    .filter_map(|c| match c {
                        Component::Normal(s) => Some(s),
                        _ => None,
                    })
                    .collect();

                // Always validate containment along existing ancestors before any NotFound fallback.
                let verified = verify_path_within_root(&canon_dir, &parts, "ui_dir")?;

                if let Ok(meta) = fs::metadata(&verified)
                    && meta.is_file()
                {
                    let bytes = fs::read(&verified).map_err(|e| {
                        ApiError::Internal(format!("failed to read static asset: {e}"))
                    })?;
                    return Ok(DiskAsset::Found {
                        key: requested,
                        bytes,
                        is_spa_fallback: false,
                    });
                }

                // Missing known static asset extensions return 404 instead of index.html.
                if !rel_clone.is_empty() && has_known_static_asset_extension(&rel_clone) {
                    return Ok(DiskAsset::NotFound);
                }

                // SPA fallback to index.html inside canon_dir.
                let index_parts = [std::ffi::OsStr::new("index.html")];
                let verified_index = verify_path_within_root(&canon_dir, &index_parts, "ui_dir")?;
                match fs::read(&verified_index) {
                    Ok(bytes) => Ok(DiskAsset::Found {
                        key: "index.html".to_string(),
                        bytes,
                        is_spa_fallback: true,
                    }),
                    Err(err) if err.kind() == ErrorKind::NotFound => Ok(DiskAsset::NotFound),
                    Err(err) => Err(ApiError::Internal(format!(
                        "failed to read index.html: {err}"
                    ))),
                }
            })
            .await;

            match res {
                Ok(Ok(DiskAsset::Found {
                    key,
                    bytes,
                    is_spa_fallback,
                })) => static_file_response(
                    &method,
                    StatusCode::OK,
                    mime_type_for_path(&key),
                    cache_control_for_asset(&key, is_spa_fallback),
                    bytes,
                ),
                Ok(Ok(DiskAsset::NotFound)) => static_file_response(
                    &method,
                    StatusCode::NOT_FOUND,
                    "text/plain; charset=utf-8",
                    "no-cache",
                    b"Not Found".to_vec(),
                ),
                Ok(Err(err)) => err.into_response(),
                Err(e) => {
                    ApiError::Internal(format!("static file task failed: {e}")).into_response()
                }
            }
        }
        UiAssetSource::Embedded(assets) => {
            let requested = if rel.is_empty() {
                "index.html"
            } else {
                rel.as_str()
            };
            if let Some(bytes) = lookup_embedded_asset(assets, requested) {
                return static_file_response(
                    &method,
                    StatusCode::OK,
                    mime_type_for_path(requested),
                    cache_control_for_asset(requested, false),
                    bytes.to_vec(),
                );
            }
            if !rel.is_empty() && has_known_static_asset_extension(&rel) {
                return static_file_response(
                    &method,
                    StatusCode::NOT_FOUND,
                    "text/plain; charset=utf-8",
                    "no-cache",
                    b"Not Found".to_vec(),
                );
            }
            if let Some(index_bytes) = lookup_embedded_asset(assets, "index.html") {
                static_file_response(
                    &method,
                    StatusCode::OK,
                    "text/html; charset=utf-8",
                    "no-cache",
                    index_bytes.to_vec(),
                )
            } else {
                static_file_response(
                    &method,
                    StatusCode::NOT_FOUND,
                    "text/plain; charset=utf-8",
                    "no-cache",
                    b"Not Found".to_vec(),
                )
            }
        }
        UiAssetSource::FallbackSetupPage => {
            if !rel.is_empty() && has_known_static_asset_extension(&rel) {
                return static_file_response(
                    &method,
                    StatusCode::NOT_FOUND,
                    "text/plain; charset=utf-8",
                    "no-cache",
                    b"Not Found".to_vec(),
                );
            }
            static_file_response(
                &method,
                StatusCode::OK,
                "text/html; charset=utf-8",
                "no-cache",
                FALLBACK_SETUP_HTML.as_bytes().to_vec(),
            )
        }
    }
}

fn lookup_embedded_asset(
    assets: &'static [(&'static str, &'static [u8])],
    key: &str,
) -> Option<&'static [u8]> {
    assets
        .binary_search_by_key(&key, |(k, _)| *k)
        .ok()
        .or_else(|| assets.iter().position(|(k, _)| *k == key))
        .map(|idx| assets[idx].1)
}

const FALLBACK_SETUP_HTML: &str = r#"<!doctype html>
<html lang="en">
<head>
  <meta charset="utf-8" />
  <meta name="viewport" content="width=device-width, initial-scale=1" />
  <title>Autobuild 2.0 — Local API Server</title>
  <style>
    body { font-family: system-ui, -apple-system, sans-serif; max-width: 48rem; margin: 3rem auto; padding: 0 1.25rem; line-height: 1.6; color: #1f2937; }
    h1 { margin-bottom: 0.25rem; }
    code, pre { font-family: ui-monospace, SFMono-Regular, Menlo, monospace; background: #f3f4f6; border-radius: 4px; }
    code { padding: 0.15rem 0.35rem; }
    pre { padding: 0.9rem 1rem; overflow-x: auto; }
    a { color: #2563eb; }
  </style>
</head>
<body>
  <h1>Autobuild 2.0 Local API Server</h1>
  <p>The local HTTP + SSE API is running, but compiled frontend assets (<code>web/dist/</code>) were not embedded into this binary.</p>
  <p>Inspect the live API directly: <a href="/api/overview">/api/overview</a></p>
  <h2>Option 1: Build and embed the frontend</h2>
  <pre>cd web &amp;&amp; npm install &amp;&amp; npm run build &amp;&amp; cd .. &amp;&amp; cargo build</pre>
  <h2>Option 2: Serve an external built directory</h2>
  <pre>ab ui --ui-dir ./web/dist
# or set AB_UI_DIR=./web/dist</pre>
  <h2>Option 3: Run Vite dev server with API proxy</h2>
  <pre>cd web &amp;&amp; npm run dev</pre>
</body>
</html>
"#;

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
    use tempfile::TempDir;

    mod build_ui_embed_test {
        include!(concat!(env!("CARGO_MANIFEST_DIR"), "/build_ui_embed.rs"));
    }

    #[test]
    fn format_http_url_handles_ipv4_and_ipv6() {
        let v4 = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 4242);
        assert_eq!(format_http_url(v4), "http://127.0.0.1:4242");

        let v6 = SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), 8080);
        assert_eq!(format_http_url(v6), "http://[::1]:8080");
    }

    #[test]
    fn validate_static_rel_path_blocks_traversal_and_encoded_separators() {
        assert_eq!(validate_static_rel_path("/").unwrap(), "");
        assert_eq!(
            validate_static_rel_path("/builds/v2.0").unwrap(),
            "builds/v2.0"
        );
        assert_eq!(
            validate_static_rel_path("/assets/app.js").unwrap(),
            "assets/app.js"
        );
        assert_eq!(
            validate_static_rel_path("/builds/my-slug/").unwrap(),
            "builds/my-slug"
        );

        for forbidden in [
            "/../secret",
            "/foo/../secret",
            "/%2e%2e/secret",
            "/%2E%2e/secret",
            "/.%2e/secret",
            "/%2e./secret",
            "/foo/.%2e/secret",
            "/foo/%2e./secret",
            "/%2e%2e%2fsecret",
            "/assets%2fsecret",
            "/foo%5csecret",
            "/foo\\secret",
            "/foo%00bar",
            "/foo\0bar",
            "/./index.html",
            "/foo/%2e/bar",
        ] {
            let err = validate_static_rel_path(forbidden).unwrap_err();
            assert!(
                matches!(err, ApiError::Forbidden(_)),
                "expected 403 Forbidden for `{forbidden}`, got {err:?}"
            );
        }
    }

    #[test]
    fn resolve_artifact_path_blocks_escape_and_validates_nearest_ancestor() {
        let tmp = TempDir::new().unwrap();
        let repo_root = tmp.path().join("repo");
        let outside = tmp.path().join("outside");
        let artifacts = repo_root.join(".autobuild").join("artifacts");
        fs::create_dir_all(artifacts.join("runs")).unwrap();
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("secret.txt"), "secret").unwrap();

        // Valid existing and not-yet-created paths under .autobuild/artifacts/.
        let pending = resolve_artifact_path(&repo_root, "runs/trn_future.log").unwrap();
        assert!(pending.ends_with(Path::new("runs/trn_future.log")));

        // Direct traversal and absolute paths rejected.
        for bad in [
            "",
            "/etc/passwd",
            "../board.db",
            "runs/../../autobuild.toml",
            "runs\\trn_1.log",
            "runs/trn_\0.log",
            "./runs/trn_1.log",
        ] {
            assert!(
                matches!(
                    resolve_artifact_path(&repo_root, bad),
                    Err(ApiError::Forbidden(_))
                ),
                "expected Forbidden for `{bad}`"
            );
        }

        // Symlinked file and symlinked ancestor directory (even for non-existent child) rejected.
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            symlink(outside.join("secret.txt"), artifacts.join("leak.log")).unwrap();
            assert!(matches!(
                resolve_artifact_path(&repo_root, "leak.log"),
                Err(ApiError::Forbidden(_))
            ));

            symlink(&outside, artifacts.join("escape_dir")).unwrap();
            assert!(matches!(
                resolve_artifact_path(&repo_root, "escape_dir/not_yet_created.log"),
                Err(ApiError::Forbidden(_))
            ));

            symlink(
                outside.join("dangling_target.log"),
                artifacts.join("dangling.log"),
            )
            .unwrap();
            assert!(matches!(
                resolve_artifact_path(&repo_root, "dangling.log"),
                Err(ApiError::Forbidden(_))
            ));
        }
    }

    #[test]
    fn resolve_ui_asset_source_precedence_and_validation() {
        let tmp = TempDir::new().unwrap();
        let cli_dir = tmp.path().join("cli_dist");
        let env_dir = tmp.path().join("env_dist");
        fs::create_dir_all(&cli_dir).unwrap();
        fs::create_dir_all(&env_dir).unwrap();

        static FAKE_EMBEDDED: &[(&str, &[u8])] = &[("index.html", b"<html>embedded</html>")];

        // 1. CLI --ui-dir wins over AB_UI_DIR and embedded.
        let src = resolve_ui_asset_source(
            Some(&cli_dir),
            Some(env_dir.to_str().unwrap()),
            true,
            FAKE_EMBEDDED,
        )
        .unwrap();
        match src {
            UiAssetSource::ExternalDir(p) => assert_eq!(p, fs::canonicalize(&cli_dir).unwrap()),
            other => panic!("expected ExternalDir(cli_dir), got {other:?}"),
        }

        // 2. AB_UI_DIR wins over embedded when --ui-dir is absent.
        let src =
            resolve_ui_asset_source(None, Some(env_dir.to_str().unwrap()), true, FAKE_EMBEDDED)
                .unwrap();
        match src {
            UiAssetSource::ExternalDir(p) => assert_eq!(p, fs::canonicalize(&env_dir).unwrap()),
            other => panic!("expected ExternalDir(env_dir), got {other:?}"),
        }

        // 3. Empty/whitespace AB_UI_DIR is ignored -> falls through to Embedded.
        let src = resolve_ui_asset_source(None, Some("   "), true, FAKE_EMBEDDED).unwrap();
        assert!(matches!(src, UiAssetSource::Embedded(_)));

        // 4. Without embedded assets -> FallbackSetupPage.
        let src = resolve_ui_asset_source(None, None, false, &[]).unwrap();
        assert!(matches!(src, UiAssetSource::FallbackSetupPage));

        // 5. Missing directory fails fast.
        let missing = tmp.path().join("does_not_exist");
        assert!(resolve_ui_asset_source(Some(&missing), None, false, &[]).is_err());
        assert!(
            resolve_ui_asset_source(None, Some(missing.to_str().unwrap()), false, &[]).is_err()
        );
    }

    #[test]
    fn build_ui_embed_handles_absent_and_present_web_dist_without_node() {
        let tmp = TempDir::new().unwrap();

        // Absent web/dist -> HAS_EMBEDDED_UI = false.
        let absent = build_ui_embed_test::generate_embedded_ui_assets(tmp.path()).unwrap();
        assert!(!absent.has_embedded_ui);
        assert!(absent.asset_keys.is_empty());
        assert!(absent.rust_source.contains("HAS_EMBEDDED_UI: bool = false"));
        assert!(absent.rerun_paths.contains(&"web/dist".to_string()));
        assert!(
            absent
                .rerun_paths
                .contains(&"web/dist/index.html".to_string())
        );

        // Present web/dist with nested assets and a symlink (which must be skipped).
        let dist = tmp.path().join("web").join("dist");
        fs::create_dir_all(dist.join("assets")).unwrap();
        fs::write(dist.join("index.html"), "<!doctype html>").unwrap();
        fs::write(dist.join("assets").join("app.js"), "console.log(1);").unwrap();
        fs::write(dist.join("assets").join("style.css"), "body{}").unwrap();

        let outside_file = tmp.path().join("outside.txt");
        fs::write(&outside_file, "secret").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside_file, dist.join("leak.txt")).unwrap();

        let present = build_ui_embed_test::generate_embedded_ui_assets(tmp.path()).unwrap();
        assert!(present.has_embedded_ui);
        assert_eq!(
            present.asset_keys,
            vec!["assets/app.js", "assets/style.css", "index.html"]
        );
        assert!(present.rust_source.contains("HAS_EMBEDDED_UI: bool = true"));
        assert!(present.rust_source.contains("\"assets/app.js\""));
        assert!(!present.rust_source.contains("leak.txt"));
        assert!(present.rerun_paths.contains(&"web/dist/assets".to_string()));
        assert!(
            present
                .rerun_paths
                .contains(&"web/dist/assets/app.js".to_string())
        );
    }

    #[test]
    fn chunked_json_string_encoder_handles_split_utf8_invalid_bytes_and_escapes() {
        // Includes 1/2/3/4-byte UTF-8, quotes, backslashes, control chars, and invalid UTF-8 bytes.
        let mut raw = Vec::new();
        raw.extend_from_slice("hello \"world\" \\ \n\r\t\x08\x0c\x01 ".as_bytes());
        raw.extend_from_slice("é € 🚀 ".as_bytes());
        raw.extend_from_slice(&[0xff, 0xfe]); // invalid UTF-8 bytes -> U+FFFD each
        raw.extend_from_slice(" tail 🚀".as_bytes());
        raw.push(0xe2); // incomplete trailing 3-byte UTF-8 sequence at EOF -> U+FFFD

        // Feed in 1-byte and 2-byte chunks to split every multi-byte character across boundaries.
        for chunk_size in [1usize, 2, 3, 7] {
            let mut enc = JsonStringStreamEncoder::default();
            let mut out = Vec::from(b"\"");
            for chunk in raw.chunks(chunk_size) {
                enc.encode_chunk(chunk, &mut out);
            }
            enc.finish(&mut out);
            out.push(b'"');

            let decoded: String = serde_json::from_slice(&out).unwrap_or_else(|e| {
                panic!(
                    "chunk_size={chunk_size} produced invalid JSON: {e}; raw={}",
                    String::from_utf8_lossy(&out)
                )
            });
            let expected = String::from_utf8_lossy(&raw);
            assert_eq!(decoded, expected, "mismatch for chunk_size={chunk_size}");
        }
    }

    #[test]
    fn mime_types_and_channel_attention_flags() {
        assert_eq!(mime_type_for_path("index.html"), "text/html; charset=utf-8");
        assert_eq!(
            mime_type_for_path("assets/app.js"),
            "text/javascript; charset=utf-8"
        );
        assert_eq!(mime_type_for_path("style.css"), "text/css; charset=utf-8");
        assert_eq!(mime_type_for_path("logo.svg"), "image/svg+xml");
        assert_eq!(mime_type_for_path("font.woff2"), "font/woff2");
        assert_eq!(
            mime_type_for_path("unknown.bin"),
            "application/octet-stream"
        );

        assert!(has_known_static_asset_extension("assets/missing.js"));
        assert!(!has_known_static_asset_extension("builds/v2.0"));

        assert_eq!(
            channel_attention_reasons("escalations", 2, 1),
            vec!["escalation", "mention"]
        );
        assert_eq!(channel_attention_reasons("merges", 1, 0), vec!["merge"]);
        assert_eq!(
            channel_attention_reasons("general", 3, 0),
            Vec::<&str>::new()
        );
        assert_eq!(channel_attention_reasons("general", 3, 1), vec!["mention"]);
        assert_eq!(
            channel_attention_reasons("escalations", 0, 0),
            Vec::<&str>::new()
        );
    }

    async fn connect_raw_sse(
        addr: SocketAddr,
        path: &str,
    ) -> (u16, tokio::io::BufReader<tokio::net::TcpStream>) {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

        let mut stream = tokio::net::TcpStream::connect(addr)
            .await
            .expect("connect to test server");
        let req = format!(
            "GET {path} HTTP/1.1\r\nHost: {addr}\r\nAccept: text/event-stream\r\nConnection: close\r\n\r\n"
        );
        stream.write_all(req.as_bytes()).await.unwrap();
        stream.flush().await.unwrap();

        let mut reader = tokio::io::BufReader::new(stream);
        let mut status_line = String::new();
        reader.read_line(&mut status_line).await.unwrap();
        let status: u16 = status_line
            .split_whitespace()
            .nth(1)
            .expect("HTTP status code")
            .parse()
            .expect("numeric HTTP status");
        loop {
            let mut line = String::new();
            reader.read_line(&mut line).await.unwrap();
            if line == "\r\n" || line == "\n" || line.is_empty() {
                break;
            }
        }
        (status, reader)
    }

    async fn read_sse_until(
        reader: &mut tokio::io::BufReader<tokio::net::TcpStream>,
        timeout: Duration,
        mut done: impl FnMut(&str) -> bool,
    ) -> String {
        use tokio::io::AsyncReadExt;

        let mut collected = String::new();
        let mut buf = [0u8; 4096];
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            if done(&collected) {
                return collected;
            }
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            assert!(
                !remaining.is_zero(),
                "timed out waiting for expected SSE output; collected so far:\n{collected}"
            );
            let n = tokio::time::timeout(remaining, reader.read(&mut buf))
                .await
                .unwrap_or_else(|_| {
                    panic!("timed out reading SSE stream; collected so far:\n{collected}")
                })
                .expect("read SSE stream");
            if n == 0 {
                return collected;
            }
            collected.push_str(&String::from_utf8_lossy(&buf[..n]));
        }
    }

    #[tokio::test]
    async fn events_sse_establishes_baseline_before_headers_and_never_drops_init_mutations() {
        use std::sync::Mutex;

        // Scenario A: HTTP headers are NOT sent while baseline setup is still running.
        // A message committed before baseline is absorbed; one committed immediately after
        // headers arrive is reliably emitted.
        {
            let tmp = TempDir::new().unwrap();
            let db_path = board_db_path(tmp.path());
            let mut board = Board::open_and_init(&db_path).unwrap();

            let (entered_tx, entered_rx) = tokio::sync::oneshot::channel::<()>();
            let entered_tx = Mutex::new(Some(entered_tx));
            let (release_tx, release_rx) = std_mpsc::sync_channel::<()>(1);
            let release_rx = Mutex::new(release_rx);
            let before_hook: BaselineHook = Arc::new(move || {
                if let Some(tx) = entered_tx.lock().unwrap().take() {
                    let _ = tx.send(());
                }
                let _ = release_rx
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(5));
            });

            let server = spawn_web_server_internal(
                WebServerConfig {
                    repo_root: tmp.path().to_path_buf(),
                    host: "127.0.0.1".to_string(),
                    port: 0,
                    ui_dir: None,
                },
                UiAssetSource::FallbackSetupPage,
                Duration::from_secs(2),
                Some(before_hook),
                None,
            )
            .unwrap();

            let addr = server.addr;
            let mut connect_task =
                tokio::spawn(async move { connect_raw_sse(addr, "/api/events").await });

            tokio::time::timeout(Duration::from_secs(5), entered_rx)
                .await
                .expect("timed out waiting for baseline setup")
                .expect("handler entered baseline setup");

            // While baseline is blocked, HTTP 200 headers must NOT have been returned yet.
            assert!(
                tokio::time::timeout(Duration::from_millis(120), &mut connect_task)
                    .await
                    .is_err(),
                "/api/events must not send HTTP headers before baseline completes"
            );

            // Commit a message strictly BEFORE baseline executes -> absorbed into baseline.
            let pre_msg = board
                .post_message("general", None, "user", "committed before baseline", &[])
                .unwrap();

            // Release baseline and await HTTP 200 headers.
            release_tx.send(()).unwrap();
            let (status, mut reader) = tokio::time::timeout(Duration::from_secs(5), connect_task)
                .await
                .expect("headers after baseline released")
                .expect("connect task join");
            assert_eq!(status, 200);

            // Immediately commit a message after receiving headers (zero sleep).
            let post_msg = board
                .post_message(
                    "general",
                    None,
                    "user",
                    "committed right after headers",
                    &[],
                )
                .unwrap();

            let stream_text = read_sse_until(&mut reader, Duration::from_secs(5), |s| {
                s.contains("event: message")
                    && s.contains("committed right after headers")
                    && s.contains("event: board_update")
                    && s.contains("\"messages\"")
            })
            .await;

            assert!(
                stream_text.contains(": connected"),
                "expected : connected comment: {stream_text}"
            );
            assert!(
                !stream_text.contains("committed before baseline")
                    && !stream_text.contains(&format!("\"id\":{}", pre_msg.id)),
                "pre-baseline message must not be replayed: {stream_text}"
            );
            assert!(
                stream_text.contains(&format!("\"id\":{}", post_msg.id)),
                "post-headers message must be emitted: {stream_text}"
            );

            server.shutdown_and_join().unwrap();
        }

        // Scenario B: A mutation committed strictly AFTER baseline completes and BEFORE
        // HTTP headers / `: connected` are returned is NEVER lost and IS emitted.
        {
            let tmp = TempDir::new().unwrap();
            let db_path = board_db_path(tmp.path());
            let mut board = Board::open_and_init(&db_path).unwrap();

            let (entered_tx, entered_rx) = tokio::sync::oneshot::channel::<()>();
            let entered_tx = Mutex::new(Some(entered_tx));
            let (release_tx, release_rx) = std_mpsc::sync_channel::<()>(1);
            let release_rx = Mutex::new(release_rx);
            let after_hook: BaselineHook = Arc::new(move || {
                if let Some(tx) = entered_tx.lock().unwrap().take() {
                    let _ = tx.send(());
                }
                let _ = release_rx
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(5));
            });

            let server = spawn_web_server_internal(
                WebServerConfig {
                    repo_root: tmp.path().to_path_buf(),
                    host: "127.0.0.1".to_string(),
                    port: 0,
                    ui_dir: None,
                },
                UiAssetSource::FallbackSetupPage,
                Duration::from_secs(2),
                None,
                Some(after_hook),
            )
            .unwrap();

            let addr = server.addr;
            let mut connect_task =
                tokio::spawn(async move { connect_raw_sse(addr, "/api/events").await });

            tokio::time::timeout(Duration::from_secs(5), entered_rx)
                .await
                .expect("timed out waiting for after_hook")
                .expect("handler finished baseline and entered after_hook");

            assert!(
                tokio::time::timeout(Duration::from_millis(80), &mut connect_task)
                    .await
                    .is_err(),
                "headers must still be pending while after_hook holds"
            );

            // Mutate Board during the exact initialization window (after baseline, before response).
            let init_window_msg = board
                .post_message("general", None, "user", "committed during init window", &[])
                .unwrap();

            release_tx.send(()).unwrap();
            let (status, mut reader) = tokio::time::timeout(Duration::from_secs(5), connect_task)
                .await
                .expect("headers after after_hook released")
                .expect("connect task join");
            assert_eq!(status, 200);

            let stream_text = read_sse_until(&mut reader, Duration::from_secs(5), |s| {
                s.contains("event: message")
                    && s.contains("committed during init window")
                    && s.contains("event: board_update")
                    && s.contains("\"messages\"")
            })
            .await;

            assert!(
                stream_text.contains(&format!("\"id\":{}", init_window_msg.id)),
                "mutation during init window must be emitted: {stream_text}"
            );

            server.shutdown_and_join().unwrap();
        }

        // Scenario C: Shutdown triggered while baseline initialization is in flight
        // unblocks the handler and shuts down cleanly within a bounded deadline.
        {
            let tmp = TempDir::new().unwrap();
            let (entered_tx, entered_rx) = tokio::sync::oneshot::channel::<()>();
            let entered_tx = Mutex::new(Some(entered_tx));
            let (release_tx, release_rx) = std_mpsc::sync_channel::<()>(1);
            let release_rx = Mutex::new(release_rx);
            let before_hook: BaselineHook = Arc::new(move || {
                if let Some(tx) = entered_tx.lock().unwrap().take() {
                    let _ = tx.send(());
                }
                let _ = release_rx
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(5));
            });

            let server = spawn_web_server_internal(
                WebServerConfig {
                    repo_root: tmp.path().to_path_buf(),
                    host: "127.0.0.1".to_string(),
                    port: 0,
                    ui_dir: None,
                },
                UiAssetSource::FallbackSetupPage,
                Duration::from_secs(1),
                Some(before_hook),
                None,
            )
            .unwrap();

            let addr = server.addr;
            let connect_task =
                tokio::spawn(async move { connect_raw_sse(addr, "/api/events").await });

            tokio::time::timeout(Duration::from_secs(5), entered_rx)
                .await
                .expect("timed out waiting for baseline setup")
                .expect("handler entered baseline setup");

            // Trigger shutdown while baseline is blocked.
            let _ = server.shutdown_trigger().send(true);
            let (status, mut reader) = tokio::time::timeout(Duration::from_secs(3), connect_task)
                .await
                .expect("connect task unblocks promptly on shutdown")
                .expect("connect task join");
            assert_eq!(status, 200);
            let tail = read_sse_until(&mut reader, Duration::from_secs(2), |_| false).await;
            assert!(
                !tail.contains("event: message"),
                "shutdown stream should close cleanly without polling: {tail}"
            );

            let _ = release_tx.send(());
            let join_res = tokio::task::spawn_blocking(move || server.shutdown_and_join());
            tokio::time::timeout(Duration::from_secs(3), join_res)
                .await
                .expect("server shutdown completes within deadline")
                .expect("join thread")
                .expect("clean server exit");
        }
    }
}
