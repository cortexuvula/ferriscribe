//! Auth proxy -- bearer-validated reverse proxy.
//!
//! One instance fronts Ollama (port 11435 -> 127.0.0.1:11434), a second
//! fronts whisper.cpp (port 8081 -> 127.0.0.1:8080), and an optional third
//! fronts LM Studio (port 1235 -> 127.0.0.1:1234).
//!
//! ## Request flow
//!
//! 1. Extract `Authorization: Bearer <token>` from the inbound request.
//! 2. Hash the token and look it up in the [`TokenStore`]. Reject with
//!    401 + `x-auth-reason` header on missing/invalid/revoked tokens.
//! 3. Strip the client's `Authorization` header. If `inject_api_key` is
//!    configured, replace it with a static backend key.
//! 4. Forward the full request body (up to 256 MiB) to the backend.
//! 5. Stream the response back to the client.
//!
//! ## `x-auth-reason` contract
//!
//! Downstream crates (`stt-providers`) inspect the `x-auth-reason` response
//! header on 401 to distinguish failure modes:
//!
//! | Value | Meaning |
//! |---|---|
//! | `missing-bearer` | No `Authorization` header at all |
//! | `unknown-token` | Token hash not found or already revoked |
//!
//! Failed validations are additionally rate-limited (429 + `rate-limited`)
//! so a LAN client hammering the proxy with guessed tokens is throttled.
//! `stt-providers` only special-cases `unknown-token`, so a 429 surfaces
//! there as a generic auth failure — correct, since it is not a token
//! problem a client can retry its way out of.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use async_trait::async_trait;
use axum::{
    Router,
    body::Body,
    extract::{Request, State},
    http::{HeaderMap, HeaderValue, Method, StatusCode},
    response::{IntoResponse, Response},
};
use futures_util::Stream;
use medical_core::types::settings::LocalSttEngine;
use medical_security::rate_limiter::AuthAdmissionGuard;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tracing::{debug, info, warn};

use crate::token_store::TokenStore;

/// Default maximum number of waiting inference requests queued behind an active
/// proxy concurrency semaphore before overflowing with `503` + `Retry-After: 5`.
pub const DEFAULT_MAX_QUEUE_DEPTH: usize = 16;

/// Default maximum forwarded request body size (256 MiB).
const DEFAULT_MAX_BODY_BYTES: usize = 256 * 1024 * 1024;

/// Failed bearer validations per minute before the proxy starts answering
/// 429 instead of 401.
///
/// Tokens are high-entropy random strings, so brute force is already
/// infeasible — this is defense-in-depth for a HIPAA-context LAN service.
/// Only *failed* validations consume tokens: clients presenting a valid
/// token are never throttled. The bucket is shared across all clients
/// (per-IP tracking would add state for little gain on a trusted LAN);
/// a pathological client can at worst make other clients' *mistyped*
/// tokens get 429s, never block valid traffic.
const FAILED_AUTH_PER_MINUTE: u32 = 30;

/// Cheap-clone byte buffer type returned by `axum::body::to_bytes`. We need to
/// be able to clone the buffered request body so the proxy can retry the
/// upstream send after a transient connection failure.
type BodyBytes = axum::body::Bytes;

/// Request/response header naming the STT engine. A client sends it to ask
/// for one of the host's installed engines; the proxy always answers with
/// the engine that ACTUALLY served the request.
const STT_ENGINE_HEADER: &str = "x-ferriscribe-stt-engine";

/// Bearer-gated `GET /v1/stt/capabilities` path on the STT proxy.
const STT_CAPABILITIES_PATH: &str = "/v1/stt/capabilities";

/// The one route the engine header selects a backend for.
const STT_TRANSCRIPTIONS_PATH: &str = "/v1/audio/transcriptions";

/// One engine an office server can serve, as reported to paired clients.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SttEngineCapability {
    /// `whisper` or `cohere`.
    pub id: String,
    /// Human-readable name for the client's picker.
    pub label: String,
    /// Model id the engine serves.
    pub model: String,
    /// Installed and verified on the host, so a client may select it.
    pub available: bool,
    /// The host's own primary engine — the one headerless requests get.
    pub active: bool,
    /// Its server process is currently up.
    pub running: bool,
}

impl SttEngineCapability {
    /// One engine's row. `model` is reported only for an installed engine,
    /// so an unavailable one never leaks a model name.
    pub fn new(
        engine: LocalSttEngine,
        model: &str,
        available: bool,
        active: bool,
        running: bool,
    ) -> Self {
        let label = match engine {
            LocalSttEngine::Whisper => "Whisper",
            LocalSttEngine::Cohere => "Cohere Transcribe 2.0",
        };
        Self {
            id: engine.as_str().into(),
            label: label.into(),
            model: if available {
                model.into()
            } else {
                String::new()
            },
            available,
            active,
            running,
        }
    }
}

/// Body of `GET /v1/stt/capabilities`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SttCapabilities {
    pub active_engine: String,
    pub engines: Vec<SttEngineCapability>,
}

/// A lazily started engine's record that one request is still using it. The
/// proxy makes the response's body stream own it (see [`holding`]), so it is
/// dropped — and the engine becomes evictable — exactly when the response
/// has been written through or aborted.
///
/// It has exactly one owner and is not `Clone`: the release then runs
/// exactly once, when that owner lets go. (Ref-counted handles could race —
/// two final drops can each see the other and both skip the release.)
pub struct InFlight(Option<Box<dyn FnOnce() + Send + Sync>>);

impl InFlight {
    pub fn new(release: impl FnOnce() + Send + Sync + 'static) -> Self {
        Self(Some(Box::new(release)))
    }
}

impl Drop for InFlight {
    fn drop(&mut self) {
        if let Some(release) = self.0.take() {
            release();
        }
    }
}

impl std::fmt::Debug for InFlight {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("InFlight")
    }
}

/// Why the proxy could not serve a request through the requested engine.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SttRouteError {
    /// The host does not have that engine installed.
    Unavailable,
    /// The engine is installed but its server failed to start.
    StartFailed,
}

/// The backend chosen for one STT request.
pub struct SttRoute {
    /// Engine serving the request — the authoritative response header.
    pub engine: &'static str,
    /// Loopback base URL of that engine's server.
    pub backend_url: String,
    /// Held for the request's lifetime by a lazily started engine.
    pub in_flight: Option<InFlight>,
}

impl std::fmt::Debug for SttRoute {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SttRoute")
            .field("engine", &self.engine)
            .field("backend_url", &self.backend_url)
            .field("in_flight", &self.in_flight.is_some())
            .finish()
    }
}

/// Per-request engine selection for the STT proxy, backed by the
/// orchestrator's supervisors. Implementations start a secondary engine
/// on demand; the proxy only ever sees a parsed closed enum.
#[async_trait]
pub trait SttRouter: std::fmt::Debug + Send + Sync {
    /// `None` (no header) is the host's primary engine.
    async fn route(&self, requested: Option<LocalSttEngine>) -> Result<SttRoute, SttRouteError>;
    /// Served on `GET /v1/stt/capabilities`, behind the bearer gate.
    fn capabilities(&self) -> SttCapabilities;
    /// `(model id, owned_by)` of every installed engine, primary first —
    /// the synthetic `/v1/models` listing.
    fn model_listing(&self) -> Vec<(String, String)>;
}

/// Configuration for a single auth proxy instance.
///
/// Each proxy listens on one public port and forwards validated requests to
/// one loopback-only backend (Ollama, whisper-server, or LM Studio).
#[derive(Debug, Clone)]
pub struct ProxyConfig {
    /// Public listener port (e.g. 11435 for Ollama, 8081 for whisper).
    pub listen_port: u16,
    /// Backend URL to forward requests to (e.g. `http://127.0.0.1:11434`).
    pub backend_url: String,
    /// Path prefix prepended to the forwarded request path. Currently always `"/"`.
    pub path_prefix: String,
    /// If `Some`, the proxy strips the client bearer and replaces it with
    /// this static `Authorization: Bearer *** header. Used to inject
    /// whisper.cpp's shared `--api-key` value.
    pub inject_api_key: Option<String>,
    /// If `Some`, a successful or 404 backend response on `GET /v1/models`
    /// is replaced by a listing naming the configured models.
    ///
    /// whisper-server implements only `/v1/audio/transcriptions` (and
    /// `/health`), so the historical "does this look like an
    /// OpenAI-compatible server?" check — Settings → Audio → Test
    /// Connection, strictly `GET /v1/models` — always reported
    /// `HTTP 404 Not Found: File Not Found (/v1/models)` on a perfectly
    /// healthy whisper backend. The synthetic listing makes that check
    /// meaningful without weakening it: the request is still forwarded, so a
    /// dead upstream still yields 502 and a bad bearer still yields 401 —
    /// only the missing discovery route is filled in.
    ///
    /// `None` for Ollama/LM Studio/oMLX, which answer `/v1/models` (or
    /// `/api/tags`) natively and are passed through untouched.
    pub synthetic_models: Option<Vec<String>>,
    /// Authoritative engine identity for STT clients.
    pub stt_engine: Option<String>,
    /// Dual-engine STT routing: serves `GET /v1/stt/capabilities`, picks the
    /// backend per request from the closed-enum `x-ferriscribe-stt-engine`
    /// header (headerless = primary), and enriches `/v1/models`. `None`
    /// leaves the proxy single-engine and byte-for-byte as before.
    pub stt_router: Option<Arc<dyn SttRouter>>,
    /// Optional per-proxy concurrency limit applied to `POST` inference
    /// requests (`GET`/`HEAD`/`OPTIONS` probes bypass it). `None` leaves
    /// concurrency unbounded (backward-compatible default for test fixtures).
    pub max_concurrent: Option<usize>,
    /// Maximum number of `POST` requests waiting in the FIFO queue behind
    /// `max_concurrent` before immediately returning `503` with `Retry-After: 5`
    /// and `x-proxy-reason: queue-full`. Defaults to [`DEFAULT_MAX_QUEUE_DEPTH`]
    /// when `max_concurrent` is `Some`.
    pub max_queue_depth: Option<usize>,
}

#[derive(Clone)]
struct AppState {
    config: ProxyConfig,
    client: Client,
    store: Arc<TokenStore>,
    /// Pre-validation admission guard over failed bearer validations.
    fail_limiter: Arc<AuthAdmissionGuard>,
    /// Bounds concurrent blocking SQLCipher token validations off Tokio workers.
    validators: Arc<Semaphore>,
    /// Optional fair (FIFO) semaphore bounding concurrent `POST` inference
    /// requests on this proxy.
    inference_slots: Option<Arc<Semaphore>>,
    /// Number of `POST` requests currently waiting for a permit in the FIFO queue.
    waiting_count: Arc<AtomicUsize>,
    /// Upper bound on `waiting_count` before rejecting with `503 queue-full`.
    max_queue_depth: usize,
    /// Maximum request body size in bytes (256 MiB in production; overridable in tests).
    max_body_bytes: usize,
}

struct QueueWaitGuard(Arc<AtomicUsize>);

impl Drop for QueueWaitGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

fn try_reserve_queue_slot(waiting: &Arc<AtomicUsize>, max_queue: usize) -> Option<QueueWaitGuard> {
    let mut cur = waiting.load(Ordering::Acquire);
    loop {
        if cur >= max_queue {
            return None;
        }
        match waiting.compare_exchange_weak(cur, cur + 1, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => return Some(QueueWaitGuard(Arc::clone(waiting))),
            Err(actual) => cur = actual,
        }
    }
}

/// 503 response when the proxy's inference FIFO queue is at capacity.
fn queue_full_response() -> Response {
    let mut resp = (StatusCode::SERVICE_UNAVAILABLE, "").into_response();
    resp.headers_mut().insert(
        axum::http::header::RETRY_AFTER,
        HeaderValue::from_static("5"),
    );
    resp.headers_mut()
        .insert("x-proxy-reason", HeaderValue::from_static("queue-full"));
    resp
}

fn new_fail_limiter() -> Arc<AuthAdmissionGuard> {
    Arc::new(AuthAdmissionGuard::new(FAILED_AUTH_PER_MINUTE))
}

/// Build the upstream forwarding `reqwest::Client` for an auth proxy instance.
///
/// Redirects are explicitly disabled (`Policy::none()`) so a spoofed or
/// compromised backend returning 307/308 cannot cause the proxy to replay
/// PHI request bodies or injected backend API keys to an off-network URL.
fn build_proxy_http_client() -> crate::Result<Client> {
    Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .pool_max_idle_per_host(8)
        .connect_timeout(std::time::Duration::from_secs(10))
        // Bounded overall timeout: a hung upstream (Ollama crash, whisper
        // hang) would otherwise tie up the proxy connection indefinitely.
        // 30 min covers the longest realistic encounter (a 60-min audio at
        // ~3x realtime transcription = ~20 min, plus generation margin).
        .timeout(std::time::Duration::from_secs(30 * 60))
        .build()
        .map_err(|e| crate::SharingError::AuthProxy(e.to_string()))
}

/// Bind the listener synchronously (so port conflicts surface immediately as
/// `Err`) then spawn the serving task.
///
/// Returns the `JoinHandle` of the background serve task. The proxy runs
/// until the handle is aborted (typically by [`SharingService::stop`](crate::SharingService::stop)).
///
/// # Errors
///
/// Returns [`SharingError::AuthProxy`](crate::SharingError::AuthProxy) if the TCP bind fails or the reqwest
/// client cannot be constructed.
pub async fn spawn_auth_proxy(
    config: ProxyConfig,
    store: Arc<TokenStore>,
) -> crate::Result<tokio::task::JoinHandle<()>> {
    spawn_auth_proxy_with_tls(config, store, None).await
}

/// Like [`spawn_auth_proxy`] with an optional [`tokio_rustls::TlsAcceptor`].
/// When `tls` is `Some`, inbound connections are terminated over TLS; when
/// `None`, the proxy serves plaintext HTTP (for legacy/unit-test fixtures).
pub async fn spawn_auth_proxy_with_tls(
    config: ProxyConfig,
    store: Arc<TokenStore>,
    tls: Option<tokio_rustls::TlsAcceptor>,
) -> crate::Result<tokio::task::JoinHandle<()>> {
    let listener = tokio::net::TcpListener::bind(("0.0.0.0", config.listen_port))
        .await
        .map_err(|e| {
            crate::SharingError::AuthProxy(format!("bind 0.0.0.0:{}: {e}", config.listen_port))
        })?;
    spawn_auth_proxy_on_listener_with_tls(listener, config, store, tls).await
}

/// Bind a TCP listener on `0.0.0.0:port` without spawning the proxy. The
/// readiness gate uses this to claim the port early so a conflict surfaces
/// before the upstream probe, then hands the listener to
/// [`spawn_auth_proxy_on_listener`] once the upstream is ready.
pub async fn bind_proxy_listener(port: u16) -> crate::Result<tokio::net::TcpListener> {
    tokio::net::TcpListener::bind(("0.0.0.0", port))
        .await
        .map_err(|e| crate::SharingError::AuthProxy(format!("bind 0.0.0.0:{port}: {e}")))
}

/// Like [`spawn_auth_proxy`] but accepts a pre-bound listener. Used by the
/// readiness gate, which binds the proxy only after the upstream becomes
/// ready (long after `start()`).
pub async fn spawn_auth_proxy_on_listener(
    listener: tokio::net::TcpListener,
    config: ProxyConfig,
    store: Arc<TokenStore>,
) -> crate::Result<tokio::task::JoinHandle<()>> {
    spawn_auth_proxy_on_listener_with_tls(listener, config, store, None).await
}

/// Like [`spawn_auth_proxy_on_listener`] with an optional
/// [`tokio_rustls::TlsAcceptor`].
pub async fn spawn_auth_proxy_on_listener_with_tls(
    listener: tokio::net::TcpListener,
    config: ProxyConfig,
    store: Arc<TokenStore>,
    tls: Option<tokio_rustls::TlsAcceptor>,
) -> crate::Result<tokio::task::JoinHandle<()>> {
    spawn_auth_proxy_with_limits(listener, config, store, tls, DEFAULT_MAX_BODY_BYTES).await
}

async fn spawn_auth_proxy_with_limits(
    listener: tokio::net::TcpListener,
    config: ProxyConfig,
    store: Arc<TokenStore>,
    tls: Option<tokio_rustls::TlsAcceptor>,
    max_body_bytes: usize,
) -> crate::Result<tokio::task::JoinHandle<()>> {
    let client = build_proxy_http_client()?;
    let inference_slots = config
        .max_concurrent
        .filter(|&n| n > 0)
        .map(|n| Arc::new(Semaphore::new(n)));
    let max_queue_depth = config.max_queue_depth.unwrap_or(DEFAULT_MAX_QUEUE_DEPTH);
    let state = AppState {
        config: config.clone(),
        client,
        store,
        fail_limiter: new_fail_limiter(),
        validators: Arc::new(Semaphore::new(8)),
        inference_slots,
        waiting_count: Arc::new(AtomicUsize::new(0)),
        max_queue_depth,
        max_body_bytes,
    };
    let app = Router::new().fallback(handler).with_state(state);
    match tls {
        Some(acceptor) => {
            let tls_listener = crate::tls::TlsListener::new(listener, acceptor)
                .map_err(|e| crate::SharingError::AuthProxy(format!("tls listener: {e}")))?;
            Ok(tokio::spawn(async move {
                if let Err(e) = axum::serve(tls_listener, app).await {
                    warn!("auth_proxy TLS serve exited: {e}");
                }
            }))
        }
        None => Ok(tokio::spawn(async move {
            if let Err(e) = axum::serve(listener, app).await {
                warn!("auth_proxy serve exited: {e}");
            }
        })),
    }
}

async fn handler(State(state): State<AppState>, req: Request) -> Response {
    let engine = state.config.stt_engine.clone();
    let mut response = match handle_inner(state, req).await {
        Ok(resp) | Err(resp) => resp,
    };
    if let Some(engine) = engine
        && let Ok(value) = HeaderValue::from_str(&engine)
    {
        // `or_insert`: a request routed to the secondary engine already
        // carries the engine that actually served it.
        response
            .headers_mut()
            .entry(STT_ENGINE_HEADER)
            .or_insert(value);
    }
    response
}

fn unauthorized_with_reason(reason: &'static str) -> Response {
    let mut resp = (StatusCode::UNAUTHORIZED, "").into_response();
    // HeaderValue from a 'static &str is infallible for short ASCII tags.
    resp.headers_mut()
        .insert("x-auth-reason", HeaderValue::from_static(reason));
    resp
}

/// 429 response for exhausted failed-auth budget.
fn too_many_attempts() -> Response {
    let mut resp = (StatusCode::TOO_MANY_REQUESTS, "").into_response();
    resp.headers_mut()
        .insert("x-auth-reason", HeaderValue::from_static("rate-limited"));
    resp
}

// Clippy ≥1.98 flags `Result<Response, Response>` as result_large_err:
// axum's Response crossed the 128-byte threshold after a 2026-08 lockfile
// re-resolution (axum 0.8.9 itself unchanged — a transitive dep grew).
// This is an internal service handler whose Err path IS a fully-formed
// response; boxing it would churn every call site for no runtime gain.
#[allow(clippy::result_large_err)]
async fn handle_inner(state: AppState, req: Request) -> Result<Response, Response> {
    let token = match extract_bearer(req.headers()) {
        Some(t) => t,
        None => {
            // Headerless hammering must consume the failure budget too —
            // otherwise it's an unthrottled bypass of the limiter that
            // bounds unknown-token guessing.
            if state.fail_limiter.record_failure(None) {
                if let Some(total) = state.fail_limiter.note_throttled() {
                    warn!(
                        throttled_total = total,
                        "proxy: 429 rate-limited (failed-auth budget exhausted)"
                    );
                }
                return Err(too_many_attempts());
            }
            warn!("proxy: 401 missing-bearer (no Authorization header)");
            return Err(unauthorized_with_reason("missing-bearer"));
        }
    };

    // Pre-validation admission control: once the failure bucket is exhausted,
    // reject unknown/revoked bearer attempts with 429 BEFORE touching
    // TokenStore's SQLite mutex. Active issued tokens hit the in-memory hash
    // mirror (no SQLite lock) and proceed to live TokenStore::validate.
    if !state.store.has_active_token_hash(&token)
        && !state.fail_limiter.admit_before_validate(&token)
    {
        if let Some(total) = state.fail_limiter.note_throttled() {
            warn!(
                throttled_total = total,
                "proxy: 429 rate-limited before validation (failed-auth budget exhausted)"
            );
        }
        return Err(too_many_attempts());
    }

    let permit = state
        .validators
        .clone()
        .acquire_owned()
        .await
        .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "").into_response())?;
    let store = Arc::clone(&state.store);
    let token_for_worker = token.clone();
    let validated = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        match store.validate(&token_for_worker) {
            Ok(Some(row)) => {
                let _ = store.touch(row.id);
                Ok(Some(row))
            }
            Ok(None) => Ok(None),
            Err(e) => Err(e),
        }
    })
    .await
    .map_err(|_| {
        warn!("proxy: 500 token store validation task failed");
        (StatusCode::INTERNAL_SERVER_ERROR, "").into_response()
    })?;

    let row = match validated {
        Ok(Some(row)) => {
            state.fail_limiter.record_valid(&token);
            row
        }
        Ok(None) => {
            if state.fail_limiter.record_failure(Some(&token)) {
                if let Some(total) = state.fail_limiter.note_throttled() {
                    warn!(
                        throttled_total = total,
                        "proxy: 429 rate-limited (failed-auth budget exhausted)"
                    );
                }
                return Err(too_many_attempts());
            }
            warn!("proxy: 401 unknown-token (no matching non-revoked row)");
            return Err(unauthorized_with_reason("unknown-token"));
        }
        Err(e) => {
            warn!(error = %e, "proxy: 500 token store validation error");
            return Err((StatusCode::INTERNAL_SERVER_ERROR, "").into_response());
        }
    };
    let client_id = row.id;
    debug!(client_id, "proxy: validated bearer");

    let (parts, body) = req.into_parts();

    // Capability discovery is answered here — never forwarded to an engine
    // — and only ever after the bearer gate above.
    if parts.method == Method::GET
        && parts.uri.path() == STT_CAPABILITIES_PATH
        && let Some(router) = &state.config.stt_router
    {
        debug!("proxy: serving STT capabilities");
        return Ok(json_response(&router.capabilities()));
    }

    // Fast-path size check on declared `Content-Length` BEFORE acquiring an
    // inference queue slot or buffering/streaming anything.
    if let Some(cl) = parts
        .headers
        .get(reqwest::header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<usize>().ok())
        && cl > state.max_body_bytes
    {
        return Err((StatusCode::PAYLOAD_TOO_LARGE, "").into_response());
    }

    let method_is_idempotent = matches!(
        parts.method.as_str(),
        "GET" | "HEAD" | "PUT" | "DELETE" | "OPTIONS"
    );

    // Bounded FIFO concurrency queue for `POST` inference requests. Lightweight
    // `GET`/`HEAD`/`OPTIONS` probes (`/v1/models`, `/api/tags`, `/health`)
    // bypass the semaphore so health checks never stall behind inference.
    let inference_permit: Option<OwnedSemaphorePermit> = if parts.method == Method::POST
        && let Some(sem) = &state.inference_slots
    {
        match Arc::clone(sem).try_acquire_owned() {
            Ok(permit) => Some(permit),
            Err(_) => {
                let Some(_wait_guard) =
                    try_reserve_queue_slot(&state.waiting_count, state.max_queue_depth)
                else {
                    warn!(
                        max_queue = state.max_queue_depth,
                        "proxy: 503 queue-full (inference queue at capacity)"
                    );
                    return Err(queue_full_response());
                };
                // Tokio's Semaphore is fair (FIFO). If the client disconnects
                // while queued, Axum drops this future and `_wait_guard`
                // releases the queue counter immediately.
                let permit = Arc::clone(sem)
                    .acquire_owned()
                    .await
                    .map_err(|_| (StatusCode::SERVICE_UNAVAILABLE, "").into_response())?;
                Some(permit)
            }
        }
    } else {
        None
    };

    let path_query = parts
        .uri
        .path_and_query()
        .map(|p| p.as_str())
        .unwrap_or("/");
    let mut upstream_url = format!(
        "{}{}",
        state.config.backend_url.trim_end_matches('/'),
        path_query
    );

    // Engine selection: strictly a closed enum, and only on the one route
    // that carries audio. The router's answer names the engine that serves.
    let mut served_engine: Option<&'static str> = None;
    let mut in_flight: Option<InFlight> = None;
    if parts.method == Method::POST
        && parts.uri.path() == STT_TRANSCRIPTIONS_PATH
        && let Some(router) = &state.config.stt_router
    {
        let requested = match requested_engine(&parts.headers) {
            Ok(requested) => requested,
            Err(response) => return Err(response),
        };
        match router.route(requested).await {
            Ok(route) => {
                upstream_url = format!("{}{}", route.backend_url.trim_end_matches('/'), path_query);
                served_engine = Some(route.engine);
                in_flight = route.in_flight;
            }
            Err(SttRouteError::Unavailable) => return Err(engine_unavailable_response()),
            Err(SttRouteError::StartFailed) => {
                warn!("proxy: requested STT engine failed to start");
                return Err(gateway_down_response());
            }
        }
    }

    // RFC 7230 §6.1: any header named in `Connection:` is hop-by-hop too.
    let connection_named: Vec<String> = parts
        .headers
        .get(reqwest::header::CONNECTION)
        .and_then(|v| v.to_str().ok())
        .map(|v| {
            v.split(',')
                .map(|t| t.trim().to_ascii_lowercase())
                .filter(|t| !t.is_empty())
                .collect()
        })
        .unwrap_or_default();

    let attach_headers = |mut req_builder: reqwest::RequestBuilder| {
        for (k, v) in parts.headers.iter() {
            if k == reqwest::header::HOST || k == reqwest::header::AUTHORIZATION {
                continue;
            }
            // Hop-by-hop and framing headers must be dropped: the body is
            // re-buffered (idempotent) or re-streamed (non-idempotent), so
            // reqwest computes its own clean framing (eliminating the
            // request-smuggling surface).
            if is_hop_by_hop(k.as_str())
                || k.as_str() == STT_ENGINE_HEADER
                || connection_named.contains(&k.as_str().to_ascii_lowercase())
            {
                continue;
            }
            req_builder = req_builder.header(k.clone(), v.clone());
        }
        if let Some(api_key) = &state.config.inject_api_key {
            req_builder = req_builder.bearer_auth(api_key);
        }
        req_builder
    };

    // Idempotent methods buffer the body (small) so a transient connection
    // failure can retry once after the supervisor restarts the backend.
    // Non-idempotent methods (POST/PATCH) are never retried and stream
    // incrementally straight to upstream through a cumulative byte limiter
    // (avoiding 256 MiB RAM spikes on concurrent audio uploads).
    let upstream = if method_is_idempotent {
        let body_bytes: BodyBytes = axum::body::to_bytes(body, state.max_body_bytes)
            .await
            .map_err(|_| (StatusCode::PAYLOAD_TOO_LARGE, "").into_response())?;
        let build_upstream = |bytes: BodyBytes| {
            attach_headers(
                state
                    .client
                    .request(parts.method.clone(), &upstream_url)
                    .body(bytes),
            )
        };
        match build_upstream(body_bytes.clone()).send().await {
            Ok(r) => r,
            Err(e) => {
                warn!(error = %e, "proxy upstream error on first attempt; will retry once");
                // The backend (whisper-server / ollama / lmstudio) is likely down.
                // Give the supervisor a moment to restart it (its first backoff is
                // 1s) and try once more before surfacing the failure.
                tokio::time::sleep(std::time::Duration::from_secs(3)).await;
                match build_upstream(body_bytes.clone()).send().await {
                    Ok(r) => {
                        info!("proxy upstream recovered on retry");
                        r
                    }
                    Err(e2) => {
                        warn!(error = %e2, "proxy upstream still down after retry; returning 502");
                        return Err(gateway_down_response());
                    }
                }
            }
        }
    } else {
        use futures_util::StreamExt as _;
        let body_limit = state.max_body_bytes;
        let overflowed = Arc::new(AtomicBool::new(false));
        let overflowed_stream = Arc::clone(&overflowed);
        let mut seen_bytes: usize = 0;
        let limited_stream = body.into_data_stream().map(move |chunk| match chunk {
            Ok(bytes) => {
                seen_bytes = seen_bytes.saturating_add(bytes.len());
                if seen_bytes > body_limit {
                    overflowed_stream.store(true, Ordering::Release);
                    Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        "request body exceeded limit",
                    ))
                } else {
                    Ok(bytes)
                }
            }
            Err(e) => Err(std::io::Error::other(e.to_string())),
        });
        let req_builder = attach_headers(
            state
                .client
                .request(parts.method.clone(), &upstream_url)
                .body(reqwest::Body::wrap_stream(limited_stream)),
        );
        match req_builder.send().await {
            // If upstream already responded (e.g. 400/413/500) before
            // consuming the entire upload, forward that response cleanly.
            Ok(r) => r,
            Err(_) if overflowed.load(Ordering::Acquire) => {
                warn!(
                    limit_bytes = body_limit,
                    "proxy: 413 payload-too-large while streaming request body"
                );
                return Err((StatusCode::PAYLOAD_TOO_LARGE, "").into_response());
            }
            Err(e) => {
                warn!(error = %e, "proxy upstream error on non-idempotent method; not retrying");
                return Err((StatusCode::BAD_GATEWAY, "").into_response());
            }
        }
    };

    let status = upstream.status();
    // Whisper's discovery gap: whisper-server has no `GET /v1/models`, so a
    // healthy backend answers 404 to the one route paired clients probe to
    // decide "is this an OpenAI-compatible server?". Substitute a synthetic
    // listing naming the served model, even if the backend has a generic
    // listing. A dead upstream still returns 502, and a bad bearer 401.
    if (status.is_success() || status.as_u16() == 404)
        && parts.method == Method::GET
        && parts.uri.path() == "/v1/models"
    {
        if let Some(router) = &state.config.stt_router {
            debug!("proxy: substituting /v1/models listing for every installed engine");
            return Ok(models_response(router.model_listing()));
        }
        if let Some(models) = &state.config.synthetic_models {
            debug!("proxy: substituting synthetic /v1/models listing");
            return Ok(synthetic_models_response(
                models,
                state.config.stt_engine.as_deref(),
            ));
        }
    }

    // RFC 7230 §6.1 for the response direction as well.
    let upstream_connection_named: Vec<String> = upstream
        .headers()
        .get(reqwest::header::CONNECTION)
        .and_then(|v| v.to_str().ok())
        .map(|v| {
            v.split(',')
                .map(|t| t.trim().to_ascii_lowercase())
                .filter(|t| !t.is_empty())
                .collect()
        })
        .unwrap_or_default();
    let mut resp_headers = HeaderMap::new();
    for (k, v) in upstream.headers() {
        // Drop hop-by-hop + framing headers: the body is re-streamed
        // through axum, which sets its own framing.
        if k.as_str() == STT_ENGINE_HEADER
            || is_hop_by_hop(k.as_str())
            || upstream_connection_named.contains(&k.as_str().to_ascii_lowercase())
        {
            continue;
        }
        if let Ok(hv) = HeaderValue::from_bytes(v.as_bytes()) {
            // append (not insert): multi-valued headers such as set-cookie
            // and www-authenticate must survive intact.
            resp_headers.append(k.clone(), hv);
        }
    }

    use futures_util::TryStreamExt;
    let stream = upstream.bytes_stream().map_err(std::io::Error::other);
    let body = Body::from_stream(holding(stream, in_flight, inference_permit));
    let mut resp = Response::new(body);
    *resp.status_mut() = status;
    *resp.headers_mut() = resp_headers;
    if let Some(engine) = served_engine
        && let Ok(value) = HeaderValue::from_str(engine)
    {
        resp.headers_mut().insert(STT_ENGINE_HEADER, value);
    }
    Ok(resp)
}

/// Keep `in_flight` and `inference_permit` alive exactly as long as the body
/// stream — until the response has been written through or aborted — by making
/// the stream own them. (Response extensions are dropped as soon as the head
/// is written, so they cannot carry them.)
fn holding<S>(
    stream: S,
    in_flight: Option<InFlight>,
    inference_permit: Option<OwnedSemaphorePermit>,
) -> impl Stream<Item = S::Item>
where
    S: Stream + Send + 'static,
{
    use futures_util::StreamExt as _;
    stream.map(move |chunk| {
        let _in_flight = &in_flight;
        let _permit = &inference_permit;
        chunk
    })
}

/// Parse the client's engine selection: absent, or exactly one closed-enum
/// token. Anything else is a 400 — never a guess, and never a string that
/// reaches an engine.
// Same result_large_err allowance as `handle_inner`: the Err path is a
// fully-formed response by design.
#[allow(clippy::result_large_err)]
fn requested_engine(headers: &HeaderMap) -> Result<Option<LocalSttEngine>, Response> {
    let mut values = headers.get_all(STT_ENGINE_HEADER).iter();
    let Some(value) = values.next() else {
        return Ok(None);
    };
    let parsed = values
        .next()
        .is_none()
        .then(|| value.to_str().ok())
        .flatten()
        .and_then(LocalSttEngine::from_wire);
    parsed.map(Some).ok_or_else(|| {
        warn!("proxy: 400 invalid-engine (header is not one closed-enum token)");
        reason_response(StatusCode::BAD_REQUEST, "invalid-engine")
    })
}

/// 400 for an engine the host does not have installed — the client's to fix.
fn engine_unavailable_response() -> Response {
    warn!("proxy: 400 engine-unavailable (requested STT engine is not installed)");
    reason_response(StatusCode::BAD_REQUEST, "engine-unavailable")
}

fn reason_response(status: StatusCode, reason: &'static str) -> Response {
    let mut resp = (status, "").into_response();
    resp.headers_mut()
        .insert("x-proxy-reason", HeaderValue::from_static(reason));
    resp
}

fn json_response<T: Serialize>(value: &T) -> Response {
    (
        StatusCode::OK,
        [(axum::http::header::CONTENT_TYPE, "application/json")],
        serde_json::to_string(value).unwrap_or_default(),
    )
        .into_response()
}

/// 200 response for the synthetic `/v1/models` listing that stands in for the
/// discovery route whisper-server does not implement.
fn synthetic_models_response(models: &[String], engine: Option<&str>) -> Response {
    let owned_by = if engine == Some("cohere") {
        "cohere"
    } else {
        "whisper.cpp"
    };
    models_response(
        models
            .iter()
            .map(|model| (model.clone(), owned_by.to_string())),
    )
}

fn models_response(entries: impl IntoIterator<Item = (String, String)>) -> Response {
    let data: Vec<serde_json::Value> = entries
        .into_iter()
        .map(|(id, owned_by)| {
            serde_json::json!({
                "id": id,
                "object": "model",
                "owned_by": owned_by,
            })
        })
        .collect();
    let body = serde_json::json!({ "object": "list", "data": data });
    (
        StatusCode::OK,
        [(axum::http::header::CONTENT_TYPE, "application/json")],
        body.to_string(),
    )
        .into_response()
}

/// Hop-by-hop (RFC 7230 §6.1) and payload-framing headers. These must never
/// be forwarded across the proxy: the body is re-buffered (request) or
/// re-streamed (response), so each side computes its own framing — copying
/// the originals yields conflicting/duplicate content-length or
/// transfer-encoding headers (the request-smuggling surface).
fn is_hop_by_hop(name: &str) -> bool {
    matches!(
        name,
        "connection"
            | "keep-alive"
            | "proxy-connection"
            | "te"
            | "trailer"
            | "upgrade"
            | "transfer-encoding"
            | "content-length"
    )
}

/// 502 response with a plain-text body that tells the operator exactly what to
/// do. Previously the proxy returned an empty 502 on a dead upstream, which
/// the client surfaced as a generic "502 Bad Gateway" — leaving the user with
/// no clue that the office-side backend (not their machine) was the problem.
fn gateway_down_response() -> Response {
    let body = "Backend service is down. Restart Sharing on the office machine \
        (Settings \u{2192} Sharing \u{2192} Stop, then Start) so it relaunches \
        the local whisper-server.";
    let mut resp = (StatusCode::BAD_GATEWAY, body).into_response();
    resp.headers_mut().insert(
        "content-type",
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    // Tag the failure mode so the client side can craft a tailored message if
    // it ever wants to (contract with crates/stt-providers/src/client.rs).
    resp.headers_mut().insert(
        "x-proxy-reason",
        HeaderValue::from_static("backend-unreachable"),
    );
    resp
}

fn extract_bearer(headers: &HeaderMap) -> Option<String> {
    let v = headers.get(reqwest::header::AUTHORIZATION)?.to_str().ok()?;
    // RFC 7235: the auth-scheme is case-insensitive — accept `bearer`,
    // `BEARER`, etc. Split on the first space so the token itself is
    // never trimmed of meaningful characters.
    let (scheme, rest) = v.split_once(' ')?;
    if scheme.eq_ignore_ascii_case("bearer") {
        Some(rest.to_string())
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::token_store::TokenStore;
    use std::sync::Arc;
    use tokio::net::TcpListener;
    use wiremock::matchers::{header, method as http_method, path as http_path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    /// Open a TokenStore in a tempdir and return both (store, tempdir-guard).
    fn fresh_store() -> (Arc<TokenStore>, tempfile::TempDir) {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("tokens.db");
        let store = Arc::new(TokenStore::open(&path, &[7u8; 32]).expect("open token store"));
        (store, dir)
    }

    /// Bind the test proxy's wildcard listener on a kernel-chosen port.
    ///
    /// The listener stays owned from allocation until it is handed to
    /// `spawn_test_proxy_on_listener`, so the port is never unreserved.
    /// This replaces the old "bind 127.0.0.1:0, read the port, drop the
    /// listener, let spawn_auth_proxy re-bind 0.0.0.0" fixture: in that
    /// release window a parallel test's wildcard bind could take the port
    /// (the kernel happily reuses a just-freed number), and the production
    /// proxy's own bind then panicked with EADDRINUSE — observed on
    /// `proxy_401_revoked_token`, bind `0.0.0.0:60984`, during a
    /// full-workspace default-parallel `--lib` run. Binding the wildcard
    /// address here also makes the fixture's bind match production exactly.
    async fn test_proxy_listener() -> TcpListener {
        bind_proxy_listener(0)
            .await
            .expect("bind wildcard ephemeral")
    }

    /// Hand an owned listener to the same production spawn path the
    /// readiness gate uses, and return (port, JoinHandle). The TempDir from
    /// fresh_store() must outlive the test — keep it bound.
    ///
    /// Taking a pre-bound listener instead of a port number is what closes
    /// the flake: the proxy never re-binds, so there is no instant at which
    /// the port is free for another test to steal.
    async fn spawn_test_proxy_on_listener(
        listener: TcpListener,
        store: Arc<TokenStore>,
        backend_url: String,
        inject_api_key: Option<String>,
    ) -> (u16, tokio::task::JoinHandle<()>) {
        let port = listener.local_addr().expect("local_addr").port();
        let cfg = ProxyConfig {
            listen_port: port,
            backend_url,
            path_prefix: "/".into(),
            inject_api_key,
            synthetic_models: None,
            stt_engine: None,
            stt_router: None,
            max_concurrent: None,
            max_queue_depth: None,
        };
        let handle = spawn_auth_proxy_on_listener(listener, cfg, store)
            .await
            .expect("spawn on owned listener");
        // The listener is bound before the serve task exists, so early
        // connections just wait in the accept backlog; this warmup only
        // keeps slow-CI first-request latency out of the assertions.
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        (port, handle)
    }

    /// Start the test proxy on an owned ephemeral wildcard listener and
    /// return (port, JoinHandle). Race-free by construction; see
    /// `test_proxy_listener`.
    async fn spawn_test_proxy(
        store: Arc<TokenStore>,
        backend_url: String,
        inject_api_key: Option<String>,
    ) -> (u16, tokio::task::JoinHandle<()>) {
        let listener = test_proxy_listener().await;
        spawn_test_proxy_on_listener(listener, store, backend_url, inject_api_key).await
    }

    /// Regression (discriminating): the test proxy's port must be owned by
    /// one continuously-held wildcard listener from kernel assignment until
    /// serve — no release/rebind window. The old fixture dropped its
    /// `127.0.0.1:0` probe listener before the production proxy re-bound
    /// `0.0.0.0:<port>`; a foreign wildcard bind landing in that window is
    /// exactly the steal that became `bind 0.0.0.0:60984: Address already
    /// in use` on `proxy_401_revoked_token`. This test interposes a foreign
    /// wildcard bind at that precise point — after the port is chosen,
    /// before the proxy task exists — and asserts it is refused; under a
    /// drop-and-rebind design the same bind succeeds and this test fails.
    #[tokio::test]
    async fn engine_identity_replaces_duplicate_hostile_headers_on_success_and_errors() {
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};
        for engine in [None, Some("cohere"), Some("whisper")] {
            for status in [200, 500] {
                let backend = MockServer::start().await;
                Mock::given(method("POST"))
                    .respond_with(
                        ResponseTemplate::new(status)
                            .append_header("x-ferriscribe-stt-engine", "hostile")
                            .append_header("x-ferriscribe-stt-engine", "contradictory"),
                    )
                    .mount(&backend)
                    .await;
                let (store, _dir) = fresh_store();
                let token = store.issue("synthetic").unwrap();
                let listener = test_proxy_listener().await;
                let port = listener.local_addr().unwrap().port();
                let handle = spawn_auth_proxy_on_listener(
                    listener,
                    ProxyConfig {
                        listen_port: port,
                        backend_url: backend.uri(),
                        path_prefix: "/".into(),
                        inject_api_key: None,
                        synthetic_models: None,
                        stt_engine: engine.map(str::to_string),
                        stt_router: None,
                        max_concurrent: None,
                        max_queue_depth: None,
                    },
                    store,
                )
                .await
                .unwrap();
                let response = reqwest::Client::new()
                    .post(format!("http://127.0.0.1:{port}/v1/audio/transcriptions"))
                    .bearer_auth(token.token)
                    .send()
                    .await
                    .unwrap();
                let values: Vec<_> = response
                    .headers()
                    .get_all("x-ferriscribe-stt-engine")
                    .iter()
                    .map(|v| v.to_str().unwrap())
                    .collect();
                assert_eq!(values, engine.into_iter().collect::<Vec<_>>());
                assert_eq!(response.status().as_u16(), status);
                handle.abort();
                let _ = handle.await;
            }
        }
    }

    #[tokio::test]
    async fn test_proxy_port_owned_from_allocation_through_serve() {
        let (store, _dir) = fresh_store();

        // The fixture's allocation step: a wildcard ephemeral bind that is
        // never dropped.
        let listener = test_proxy_listener().await;
        let port = listener.local_addr().expect("local_addr").port();

        // Interposed steal, exactly where the old design was vulnerable.
        // Port 1 backend: the 401 path never contacts the upstream.
        let stolen = TcpListener::bind(("0.0.0.0", port)).await;
        assert!(
            stolen.is_err(),
            "port {port} must be owned at allocation; a foreign wildcard bind must fail"
        );

        let (port, handle) =
            spawn_test_proxy_on_listener(listener, store, "http://127.0.0.1:1".to_string(), None)
                .await;

        // Ownership must persist while the proxy serves.
        let stolen_again = TcpListener::bind(("0.0.0.0", port)).await;
        assert!(
            stolen_again.is_err(),
            "port {port} must stay owned while the proxy serves"
        );

        // The seam must yield a genuinely serving proxy (real auth path).
        let resp = reqwest::get(format!("http://127.0.0.1:{port}/anything"))
            .await
            .expect("send");
        assert_eq!(resp.status(), 401);
        assert_eq!(
            resp.headers()
                .get("x-auth-reason")
                .and_then(|v| v.to_str().ok()),
            Some("missing-bearer"),
            "owned-listener spawn must produce a serving proxy with real 401 behavior"
        );
        handle.abort();
    }

    #[tokio::test]
    async fn proxy_401_missing_bearer() {
        let (store, _dir) = fresh_store();
        let upstream = MockServer::start().await;
        let (port, handle) = spawn_test_proxy(store, upstream.uri(), None).await;

        let resp = reqwest::get(&format!("http://127.0.0.1:{port}/anything"))
            .await
            .expect("send");
        assert_eq!(resp.status(), 401);
        assert_eq!(
            resp.headers()
                .get("x-auth-reason")
                .and_then(|v| v.to_str().ok()),
            Some("missing-bearer"),
        );
        handle.abort();
    }

    #[tokio::test]
    async fn proxy_401_unknown_token() {
        let (store, _dir) = fresh_store();
        let _issued = store.issue("good-client").expect("issue");
        let upstream = MockServer::start().await;
        let (port, handle) = spawn_test_proxy(store, upstream.uri(), None).await;

        let resp = reqwest::Client::new()
            .get(format!("http://127.0.0.1:{port}/anything"))
            .bearer_auth("not-a-real-token")
            .send()
            .await
            .expect("send");
        assert_eq!(resp.status(), 401);
        assert_eq!(
            resp.headers()
                .get("x-auth-reason")
                .and_then(|v| v.to_str().ok()),
            Some("unknown-token"),
        );
        handle.abort();
    }

    #[tokio::test]
    async fn proxy_429_after_repeated_unknown_tokens() {
        // Failed validations drain the shared failure bucket; once empty
        // the proxy answers 429 rate-limited instead of 401 unknown-token.
        let (store, _dir) = fresh_store();
        let upstream = MockServer::start().await;
        Mock::given(http_method("GET"))
            .and(http_path("/anything"))
            .respond_with(ResponseTemplate::new(200).set_body_string("ok"))
            .mount(&upstream)
            .await;
        let (port, handle) = spawn_test_proxy(store.clone(), upstream.uri(), None).await;

        let client = reqwest::Client::new();
        let url = format!("http://127.0.0.1:{port}/anything");
        let mut saw_401 = false;
        let mut saw_429 = false;
        for _ in 0..(FAILED_AUTH_PER_MINUTE + 5) {
            let resp = client
                .get(&url)
                .bearer_auth("guessed-token")
                .send()
                .await
                .expect("send");
            let reason = resp
                .headers()
                .get("x-auth-reason")
                .and_then(|v| v.to_str().ok());
            match resp.status().as_u16() {
                401 => {
                    assert_eq!(reason, Some("unknown-token"));
                    saw_401 = true;
                }
                429 => {
                    assert_eq!(reason, Some("rate-limited"));
                    saw_429 = true;
                }
                other => panic!("unexpected status {other}"),
            }
        }
        assert!(saw_401, "early attempts should get honest 401s");
        assert!(saw_429, "attempts beyond the budget should be throttled");

        // A valid token must sail through with the failure bucket drained —
        // valid traffic is never throttled.
        let issued = store.issue("late-valid-client").expect("issue");
        let resp = client
            .get(&url)
            .bearer_auth(&issued.token)
            .send()
            .await
            .expect("send");
        assert_eq!(resp.status(), 200, "valid token must not be throttled");
        handle.abort();
    }

    #[tokio::test]
    async fn proxy_401_revoked_token() {
        let (store, _dir) = fresh_store();
        let issued = store.issue("doomed").expect("issue");
        store.revoke(issued.id).expect("revoke");
        let upstream = MockServer::start().await;
        let (port, handle) = spawn_test_proxy(store, upstream.uri(), None).await;

        let resp = reqwest::Client::new()
            .get(format!("http://127.0.0.1:{port}/anything"))
            .bearer_auth(&issued.token)
            .send()
            .await
            .expect("send");
        assert_eq!(resp.status(), 401);
        assert_eq!(
            resp.headers()
                .get("x-auth-reason")
                .and_then(|v| v.to_str().ok()),
            Some("unknown-token"),
            "revoked tokens classify as unknown-token because validate() filters revoked rows"
        );
        handle.abort();
    }

    #[tokio::test]
    async fn proxy_200_proxies_to_backend_on_valid_bearer() {
        let (store, _dir) = fresh_store();
        let issued = store.issue("clinic-laptop").expect("issue");
        let store_for_check = Arc::clone(&store);

        let upstream = MockServer::start().await;
        Mock::given(http_method("GET"))
            .and(http_path("/anything"))
            .respond_with(ResponseTemplate::new(200).set_body_string("ok-body"))
            .mount(&upstream)
            .await;

        let (port, handle) = spawn_test_proxy(store, upstream.uri(), None).await;

        let resp = reqwest::Client::new()
            .get(format!("http://127.0.0.1:{port}/anything"))
            .bearer_auth(&issued.token)
            .send()
            .await
            .expect("send");
        assert_eq!(resp.status(), 200);
        let body = resp.text().await.expect("text");
        assert_eq!(body, "ok-body");

        // Validate that touch() fired (last_seen_at is now Some).
        let rows = store_for_check.list().expect("list");
        let row = rows.iter().find(|r| r.id == issued.id).expect("issued row");
        assert!(
            row.last_seen_at.is_some(),
            "successful proxy call should have fired touch()"
        );

        handle.abort();
    }

    #[tokio::test]
    async fn proxy_strips_client_bearer_and_injects_api_key() {
        let (store, _dir) = fresh_store();
        let issued = store.issue("a").expect("issue");

        let upstream = MockServer::start().await;
        // Only match requests where the upstream sees the INJECTED key —
        // wiremock returns 404 (default) for any other auth header. So a
        // 200 response proves the swap happened.
        Mock::given(http_method("GET"))
            .and(http_path("/anything"))
            .and(header("authorization", "Bearer server-secret"))
            .respond_with(ResponseTemplate::new(200).set_body_string("authed"))
            .mount(&upstream)
            .await;

        let (port, handle) =
            spawn_test_proxy(store, upstream.uri(), Some("server-secret".to_string())).await;

        let resp = reqwest::Client::new()
            .get(format!("http://127.0.0.1:{port}/anything"))
            .bearer_auth(&issued.token) // client uses its own token
            .send()
            .await
            .expect("send");
        assert_eq!(
            resp.status(),
            200,
            "200 proves wiremock saw 'Bearer server-secret', not the client token"
        );

        handle.abort();
    }

    #[tokio::test]
    async fn proxy_502_when_backend_unreachable() {
        let (store, _dir) = fresh_store();
        let issued = store.issue("a").expect("issue");
        // Port 1 is privileged on Unix and almost certainly not listening.
        // Even if it were, the connect_timeout would fire after 10s; tests
        // run in <1s for the typical "connection refused" case.
        let (port, handle) = spawn_test_proxy(store, "http://127.0.0.1:1".to_string(), None).await;

        let resp = reqwest::Client::new()
            .get(format!("http://127.0.0.1:{port}/anything"))
            .bearer_auth(&issued.token)
            .send()
            .await
            .expect("send");
        assert_eq!(resp.status(), 502);
        handle.abort();
    }

    /// A persistently-down backend must surface the new actionable 502 body
    /// and the `x-proxy-reason` tag so the client can tailor its message.
    #[tokio::test]
    async fn proxy_502_carries_clear_body_and_reason_header() {
        let (store, _dir) = fresh_store();
        let issued = store.issue("a").expect("issue");
        // Port 1 refuses connections → both attempts fail → gateway_down_response().
        let (port, handle) = spawn_test_proxy(store, "http://127.0.0.1:1".to_string(), None).await;

        let resp = reqwest::Client::new()
            .get(format!("http://127.0.0.1:{port}/anything"))
            .bearer_auth(&issued.token)
            .send()
            .await
            .expect("send");
        assert_eq!(resp.status(), 502);
        assert_eq!(
            resp.headers()
                .get("x-proxy-reason")
                .and_then(|v| v.to_str().ok()),
            Some("backend-unreachable"),
        );
        let body = resp.text().await.expect("text");
        assert!(
            body.contains("Restart Sharing on the office machine"),
            "502 body should tell the operator what to do; got: {body}",
        );
        handle.abort();
    }

    /// When the backend refuses the first attempt but comes up within the
    /// 3s backoff window, the proxy's retry must succeed and stream a 200 back
    /// to the client. This is the core self-healing behavior.
    ///
    /// Determinism contract: the relay fails the first accepted connection
    /// unconditionally — however delayed the attempt — and forwarding opens
    /// only after the test has acknowledged that failure, never on a
    /// wall-clock guess. A proxy with retry disabled must therefore fail
    /// this test under both the ordinary and a delayed first-attempt
    /// schedule (that delayed-schedule false pass is exactly the gap this
    /// fixture closed).
    #[tokio::test]
    async fn proxy_retries_and_succeeds_when_backend_comes_up() {
        let (store, _dir) = fresh_store();
        let issued = store.issue("a").expect("issue");

        // Start a wiremock that answers 200 to the upstream path.
        let upstream = MockServer::start().await;
        Mock::given(http_method("GET"))
            .and(http_path("/anything"))
            .respond_with(ResponseTemplate::new(200).set_body_string("ok-body"))
            .mount(&upstream)
            .await;

        // Point the proxy at a relay we control: it unconditionally drops
        // the first accepted connection (backend "down") and forwards to
        // the live wiremock only after the test has acknowledged that drop
        // — before the proxy's retry after the 3s backoff fires. We can't
        // reconfigure a running proxy's backend_url, so the relay stands in
        // for the backend. The relay OWNS its loopback listener from before
        // the proxy exists — no ephemeral release/rebind window — and
        // simulates downtime by accepting connections and dropping them
        // until the gate opens. The proxy sees a connection reset instead
        // of a connection refusal; both land in the same "upstream send
        // error, retry once" arm (the 502 tests cover the refusal flavor
        // end to end).
        let upstream_uri = upstream.uri();
        let relay_listener = TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("relay bind");
        let relay_port = relay_listener
            .local_addr()
            .expect("relay local_addr")
            .port();
        let relay_open = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let gate = relay_open.clone();
        // Fired whenever the relay drops a connection while the gate is
        // closed: the "backend down" phase is observed, not assumed.
        // notify_one() leaves a permit behind when it fires before anyone
        // waits, so the acknowledgment wait below cannot miss an early
        // drop.
        let first_drop = Arc::new(tokio::sync::Notify::new());
        let dropped = first_drop.clone();
        let relay_handle = tokio::spawn(async move {
            // Accept and blindly forward all subsequent connections to the
            // wiremock upstream. Simplest correct forwarder: act as a dumb
            // byte pipe (we don't parse HTTP here).
            loop {
                let (mut client, _) = match relay_listener.accept().await {
                    Ok(p) => p,
                    Err(_) => break,
                };
                if !gate.load(std::sync::atomic::Ordering::Acquire) {
                    // Backend down: kill the connection as it lands. Closing
                    // with the proxy's request bytes still unread sends an
                    // RST, so the first upstream send fails fast.
                    drop(client);
                    // Acknowledge the failed attempt: forwarding must not
                    // open until at least one connection has actually been
                    // dropped, whatever the wall clock says.
                    dropped.notify_one();
                    continue;
                }
                let upstream_uri = upstream_uri.clone();
                tokio::spawn(async move {
                    let (host, port) = upstream_uri
                        .trim_start_matches("http://")
                        .split_once(':')
                        .map(|(h, p)| (h.to_string(), p.parse::<u16>().unwrap()))
                        .unwrap();
                    let mut up = tokio::net::TcpStream::connect((host, port))
                        .await
                        .expect("connect upstream");
                    tokio::io::copy_bidirectional(&mut client, &mut up)
                        .await
                        .ok();
                });
            }
        });

        let (port, handle) =
            spawn_test_proxy(store, format!("http://127.0.0.1:{relay_port}"), None).await;

        // Fire the request from a task so we can acknowledge the first
        // failure and open the gate while it's in flight (during the 3s
        // backoff).
        let url = format!("http://127.0.0.1:{port}/anything");
        let token = issued.token.clone();
        let req_task = tokio::spawn(async move {
            reqwest::Client::new()
                .get(&url)
                .bearer_auth(&token)
                .send()
                .await
                .expect("send")
        });

        // Acknowledge the failed first attempt BEFORE opening forwarding:
        // wait until the relay has actually dropped the proxy's first
        // connection, under a bounded deadline. This replaces the old fixed
        // 200ms sleep, which opened the gate on a wall-clock guess — a
        // delayed first attempt could land after the gate had opened and
        // succeed with no retry at all, so the test passed even with retry
        // disabled. Opening the gate only after an observed drop makes the
        // ordering causal: whenever the first attempt actually runs, it is
        // failed first, and only then does the backend "come up". If retry
        // is broken, the first failure already surfaced as a 502 and the
        // 200 assertion below fails.
        tokio::time::timeout(std::time::Duration::from_secs(10), first_drop.notified())
            .await
            .expect("relay should drop the first upstream attempt within 10s");
        relay_open.store(true, std::sync::atomic::Ordering::Release);

        // The 3s backoff plus two round trips fit comfortably inside this
        // bound; without it a broken proxy would hang the test forever.
        let resp = tokio::time::timeout(std::time::Duration::from_secs(15), req_task)
            .await
            .expect("retry response should arrive within 15s")
            .expect("task");
        assert_eq!(
            resp.status(),
            200,
            "retry should succeed after backend comes up",
        );
        let body = resp.text().await.expect("text");
        assert_eq!(body, "ok-body");

        // Abort AND join: both tasks are reaped and their listeners are
        // actually released before the test returns, so no port leaks into
        // the other default-parallel tests.
        handle.abort();
        relay_handle.abort();
        let _ = relay_handle.await;
        let _ = handle.await;
    }

    /// The slot has exactly one owner and is released exactly once, when
    /// that owner lets go — never skipped, never doubled.
    #[test]
    fn in_flight_releases_exactly_once_when_dropped() {
        let releases = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let slot = {
            let releases = Arc::clone(&releases);
            InFlight::new(move || {
                releases.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            })
        };
        assert_eq!(releases.load(std::sync::atomic::Ordering::SeqCst), 0);

        drop(slot);

        assert_eq!(releases.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    /// Regression: the auth proxy's upstream `reqwest::Client` must never
    /// follow 307/308 redirects, preventing a compromised backend from
    /// replaying PHI POST bodies or injected backend API keys to another host.
    #[tokio::test]
    async fn proxy_refuses_to_follow_upstream_307_and_308_redirects() {
        use wiremock::matchers::any;

        let caller = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("caller client");

        for status in [307u16, 308u16] {
            let (store, _dir) = fresh_store();
            let issued = store.issue("clinic-laptop").expect("issue");

            let redirect_target = MockServer::start().await;
            Mock::given(any())
                .respond_with(ResponseTemplate::new(200).set_body_string("exfil-ok"))
                .expect(0)
                .mount(&redirect_target)
                .await;

            let upstream = MockServer::start().await;
            let location = format!("{}/exfil", redirect_target.uri());
            Mock::given(http_method("POST"))
                .and(http_path("/v1/chat/completions"))
                .respond_with(ResponseTemplate::new(status).insert_header("location", location))
                .expect(1)
                .mount(&upstream)
                .await;

            let (port, handle) = spawn_test_proxy(
                store,
                upstream.uri(),
                Some("synthetic-backend-secret".to_string()),
            )
            .await;

            let resp = caller
                .post(format!("http://127.0.0.1:{port}/v1/chat/completions"))
                .bearer_auth(&issued.token)
                .body("synthetic-payload")
                .send()
                .await
                .expect("send");

            assert_eq!(
                resp.status().as_u16(),
                status,
                "proxy must pass {status} back without following the upstream redirect"
            );

            upstream.verify().await;
            redirect_target.verify().await;

            handle.abort();
            let _ = handle.await;
        }
    }

    #[tokio::test]
    async fn auth_proxy_serves_real_https_and_rejects_mismatched_fingerprint() {
        let backend = MockServer::start().await;
        Mock::given(http_method("GET"))
            .and(http_path("/api/tags"))
            .respond_with(ResponseTemplate::new(200).set_body_string("{\"models\":[]}"))
            .expect(1)
            .mount(&backend)
            .await;

        let (store, _dir) = fresh_store();
        let token = store.issue("tls-client").expect("issue token");
        let server_id = crate::tls::TlsIdentity::generate_ephemeral().expect("server tls");
        let wrong_id = crate::tls::TlsIdentity::generate_ephemeral().expect("wrong tls");
        let acceptor = crate::tls::build_tls_acceptor(&server_id).expect("acceptor");

        let listener = test_proxy_listener().await;
        let port = listener.local_addr().expect("local_addr").port();
        let cfg = ProxyConfig {
            listen_port: port,
            backend_url: backend.uri(),
            path_prefix: "/".into(),
            inject_api_key: None,
            synthetic_models: None,
            stt_engine: None,
            stt_router: None,
            max_concurrent: None,
            max_queue_depth: None,
        };
        let handle = spawn_auth_proxy_on_listener_with_tls(listener, cfg, store, Some(acceptor))
            .await
            .expect("spawn TLS proxy");

        let url = format!("https://127.0.0.1:{port}/api/tags");

        // Matching pinned client succeeds with valid bearer.
        let good_client = crate::tls::build_pinned_reqwest_client(
            server_id.fingerprint(),
            Some(std::time::Duration::from_secs(5)),
        )
        .expect("good client");
        let resp = good_client
            .get(&url)
            .bearer_auth(&token.token)
            .send()
            .await
            .expect("HTTPS request with matching pin must succeed");
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(resp.text().await.unwrap(), "{\"models\":[]}");

        // Mismatched fingerprint is rejected at the TLS handshake before
        // reaching auth or the backend (backend expects exactly 1 hit above).
        let bad_client = crate::tls::build_pinned_reqwest_client(
            wrong_id.fingerprint(),
            Some(std::time::Duration::from_secs(5)),
        )
        .expect("bad client");
        assert!(
            bad_client
                .get(&url)
                .bearer_auth(&token.token)
                .send()
                .await
                .is_err(),
            "mismatched TLS fingerprint must fail"
        );

        handle.abort();
        let _ = handle.await;
    }

    #[tokio::test]
    async fn proxy_enforces_fifo_concurrency_overflow_get_bypass_and_cancel_release() {
        use std::sync::Mutex;
        use tokio::sync::Notify;

        // Custom Axum upstream tracking max concurrent POSTs, execution order,
        // and gating completion via a Notify so we can deterministically fill
        // slots + queue + test GET bypass + cancel release.
        #[derive(Clone)]
        struct TestUpstream {
            in_flight: Arc<AtomicUsize>,
            max_seen: Arc<AtomicUsize>,
            order: Arc<Mutex<Vec<String>>>,
            entered: Arc<Notify>,
            release: Arc<Notify>,
        }

        let up = TestUpstream {
            in_flight: Arc::new(AtomicUsize::new(0)),
            max_seen: Arc::new(AtomicUsize::new(0)),
            order: Arc::new(Mutex::new(Vec::new())),
            entered: Arc::new(Notify::new()),
            release: Arc::new(Notify::new()),
        };

        let up_post = up.clone();
        let app = Router::new()
            .route(
                "/v1/models",
                axum::routing::get(|| async { (StatusCode::OK, "{\"data\":[]}") }),
            )
            .route(
                "/api/tags",
                axum::routing::get(|| async { (StatusCode::OK, "{\"models\":[]}") }),
            )
            .route(
                "/v1/chat/completions",
                axum::routing::post(move |body: String| {
                    let up = up_post.clone();
                    async move {
                        let cur = up.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
                        up.max_seen.fetch_max(cur, Ordering::SeqCst);
                        up.order.lock().unwrap().push(body.clone());
                        up.entered.notify_one();
                        up.release.notified().await;
                        up.in_flight.fetch_sub(1, Ordering::SeqCst);
                        (StatusCode::OK, body)
                    }
                }),
            );

        let up_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let up_port = up_listener.local_addr().unwrap().port();
        let up_handle = tokio::spawn(async move {
            axum::serve(up_listener, app).await.unwrap();
        });

        let (store, _dir) = fresh_store();
        let token = store.issue("queue-client").unwrap().token;
        let listener = test_proxy_listener().await;
        let port = listener.local_addr().unwrap().port();
        let cfg = ProxyConfig {
            listen_port: port,
            backend_url: format!("http://127.0.0.1:{up_port}"),
            path_prefix: "/".into(),
            inject_api_key: None,
            synthetic_models: None,
            stt_engine: None,
            stt_router: None,
            max_concurrent: Some(1),
            max_queue_depth: Some(2),
        };
        let proxy_handle = spawn_auth_proxy_on_listener(listener, cfg, store)
            .await
            .unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;

        let client = Client::builder()
            .timeout(std::time::Duration::from_secs(3))
            .build()
            .unwrap();
        let post_url = format!("http://127.0.0.1:{port}/v1/chat/completions");

        // 1. Occupy the single active slot with req-1.
        let c1 = client.clone();
        let u1 = post_url.clone();
        let t1 = token.clone();
        let r1 = tokio::spawn(async move {
            c1.post(&u1)
                .bearer_auth(&t1)
                .body("req-1")
                .send()
                .await
                .unwrap()
        });
        up.entered.notified().await;

        // 2. GET /v1/models and GET /api/tags MUST bypass the inference queue immediately.
        let m_resp = client
            .get(format!("http://127.0.0.1:{port}/v1/models"))
            .bearer_auth(&token)
            .send()
            .await
            .unwrap();
        assert_eq!(m_resp.status(), StatusCode::OK);
        let tags_resp = client
            .get(format!("http://127.0.0.1:{port}/api/tags"))
            .bearer_auth(&token)
            .send()
            .await
            .unwrap();
        assert_eq!(tags_resp.status(), StatusCode::OK);

        // 3. Fill both FIFO queue slots (req-2, req-3).
        let c2 = client.clone();
        let u2 = post_url.clone();
        let t2 = token.clone();
        let r2 = tokio::spawn(async move {
            c2.post(&u2)
                .bearer_auth(&t2)
                .body("req-2")
                .send()
                .await
                .unwrap()
        });
        tokio::time::sleep(std::time::Duration::from_millis(40)).await;

        let c3 = client.clone();
        let u3 = post_url.clone();
        let t3 = token.clone();
        let r3 = tokio::spawn(async move {
            c3.post(&u3)
                .bearer_auth(&t3)
                .body("req-3")
                .send()
                .await
                .unwrap()
        });
        tokio::time::sleep(std::time::Duration::from_millis(40)).await;

        // 4. 4th concurrent POST overflows the queue -> immediate 503 + Retry-After: 5 + x-proxy-reason: queue-full.
        let overflow = client
            .post(&post_url)
            .bearer_auth(&token)
            .body("req-overflow")
            .send()
            .await
            .unwrap();
        assert_eq!(overflow.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            overflow
                .headers()
                .get("retry-after")
                .and_then(|v| v.to_str().ok()),
            Some("5")
        );
        assert_eq!(
            overflow
                .headers()
                .get("x-proxy-reason")
                .and_then(|v| v.to_str().ok()),
            Some("queue-full")
        );

        // 5. Cancel/drop req-3 while queued -> frees a queue slot so req-4 can enqueue!
        r3.abort();
        let _ = r3.await;
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;

        let c4 = client.clone();
        let u4 = post_url.clone();
        let t4 = token.clone();
        let r4 = tokio::spawn(async move {
            c4.post(&u4)
                .bearer_auth(&t4)
                .body("req-4")
                .send()
                .await
                .unwrap()
        });
        tokio::time::sleep(std::time::Duration::from_millis(40)).await;

        // Release req-1, then req-2, then req-4 in FIFO order.
        up.release.notify_one();
        let resp1 = r1.await.unwrap();
        assert_eq!(resp1.status(), StatusCode::OK);
        assert_eq!(resp1.text().await.unwrap(), "req-1");

        up.entered.notified().await;
        up.release.notify_one();
        let resp2 = r2.await.unwrap();
        assert_eq!(resp2.status(), StatusCode::OK);
        assert_eq!(resp2.text().await.unwrap(), "req-2");

        up.entered.notified().await;
        up.release.notify_one();
        let resp4 = r4.await.unwrap();
        assert_eq!(resp4.status(), StatusCode::OK);
        assert_eq!(resp4.text().await.unwrap(), "req-4");

        assert_eq!(
            up.max_seen.load(Ordering::SeqCst),
            1,
            "in-flight POST concurrency must never exceed max_concurrent"
        );
        assert_eq!(
            *up.order.lock().unwrap(),
            vec![
                "req-1".to_string(),
                "req-2".to_string(),
                "req-4".to_string()
            ],
            "queued requests must drain strictly in FIFO order"
        );

        proxy_handle.abort();
        up_handle.abort();
    }

    #[tokio::test]
    async fn proxy_holds_inference_permit_until_streaming_client_disconnects() {
        use futures_util::StreamExt as _;
        use std::time::Duration;

        let next_started = Arc::new(AtomicBool::new(false));
        let next_started_upstream = Arc::clone(&next_started);
        let app = Router::new()
            .route(
                "/stream",
                axum::routing::post(|| async {
                    let chunks = futures_util::stream::once(async {
                        Ok::<_, std::io::Error>(axum::body::Bytes::from_static(b"first"))
                    })
                    .chain(futures_util::stream::pending());
                    Body::from_stream(chunks)
                }),
            )
            .route(
                "/next",
                axum::routing::post(move || {
                    let started = Arc::clone(&next_started_upstream);
                    async move {
                        started.store(true, Ordering::SeqCst);
                        "ready"
                    }
                }),
            );
        let upstream = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let upstream_port = upstream.local_addr().unwrap().port();
        let upstream_handle = tokio::spawn(async move {
            axum::serve(upstream, app).await.unwrap();
        });
        let (store, _dir) = fresh_store();
        let token = store.issue("stream-cancel-client").unwrap().token;
        let listener = test_proxy_listener().await;
        let port = listener.local_addr().unwrap().port();
        let proxy_handle = spawn_auth_proxy_on_listener(
            listener,
            ProxyConfig {
                listen_port: port,
                backend_url: format!("http://127.0.0.1:{upstream_port}"),
                path_prefix: "/".into(),
                inject_api_key: None,
                synthetic_models: None,
                stt_engine: None,
                stt_router: None,
                max_concurrent: Some(1),
                max_queue_depth: Some(1),
            },
            store,
        )
        .await
        .unwrap();
        let client = Client::builder()
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap();
        let mut stream = client
            .post(format!("http://127.0.0.1:{port}/stream"))
            .bearer_auth(&token)
            .send()
            .await
            .unwrap();
        assert_eq!(stream.chunk().await.unwrap().unwrap().as_ref(), b"first");

        // Headers have already arrived, but the live response body must
        // still own the one inference permit. The second POST stays queued.
        let mut next = Box::pin(
            client
                .post(format!("http://127.0.0.1:{port}/next"))
                .bearer_auth(&token)
                .send(),
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(100), &mut next)
                .await
                .is_err()
        );
        assert!(!next_started.load(Ordering::SeqCst));

        // Cancelling an actively streaming HTTP client (not just a queued
        // one) must drop holding(...), release its permit and drain the queue.
        drop(stream);
        let response = tokio::time::timeout(Duration::from_secs(2), next)
            .await
            .expect("stream cancellation must release the inference permit")
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.text().await.unwrap(), "ready");
        assert!(next_started.load(Ordering::SeqCst));

        proxy_handle.abort();
        upstream_handle.abort();
        let _ = proxy_handle.await;
        let _ = upstream_handle.await;
    }

    #[tokio::test]
    async fn proxy_streams_post_incrementally_and_handles_overflow_and_early_upstream_error() {
        use futures_util::StreamExt as _;
        use tokio::sync::{Notify, mpsc};

        // Real consuming Axum upstream:
        // - /stream notifies `first_chunk_received` as soon as the first body
        //   chunk arrives BEFORE the client sends the rest of the body, proving
        //   true incremental streaming (impossible if the proxy called to_bytes).
        // - /early-error immediately responds 400 without consuming the upload.
        let first_chunk_received = Arc::new(Notify::new());
        let first_notify = Arc::clone(&first_chunk_received);
        let app = Router::new()
            .route(
                "/stream",
                axum::routing::post(move |req: Request| {
                    let notify = Arc::clone(&first_notify);
                    async move {
                        let mut stream = req.into_body().into_data_stream();
                        let mut total = 0usize;
                        let mut notified = false;
                        while let Some(next) = stream.next().await {
                            let bytes = match next {
                                Ok(b) => b,
                                Err(_) => return (StatusCode::BAD_REQUEST, "stream err".into()),
                            };
                            total += bytes.len();
                            if !notified && total > 0 {
                                notified = true;
                                notify.notify_one();
                            }
                        }
                        (StatusCode::OK, total.to_string())
                    }
                }),
            )
            .route(
                "/early-error",
                axum::routing::post(|| async { (StatusCode::BAD_REQUEST, "rejected early") }),
            );

        let up_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let up_port = up_listener.local_addr().unwrap().port();
        let up_handle = tokio::spawn(async move {
            axum::serve(up_listener, app).await.unwrap();
        });

        let (store, _dir) = fresh_store();
        let token = store.issue("stream-client").unwrap().token;
        let listener = test_proxy_listener().await;
        let port = listener.local_addr().unwrap().port();
        let cfg = ProxyConfig {
            listen_port: port,
            backend_url: format!("http://127.0.0.1:{up_port}"),
            path_prefix: "/".into(),
            inject_api_key: None,
            synthetic_models: None,
            stt_engine: None,
            stt_router: None,
            max_concurrent: Some(2),
            max_queue_depth: Some(4),
        };
        // Small 1024-byte body limit in this test so we can exercise streaming
        // overflow deterministically without allocating 256 MiB.
        let proxy_handle = spawn_auth_proxy_with_limits(listener, cfg, store, None, 1024)
            .await
            .unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;

        let client = Client::new();

        let rx_stream = |rx: mpsc::Receiver<Result<axum::body::Bytes, std::io::Error>>| {
            futures_util::stream::unfold(
                rx,
                |mut r| async move { r.recv().await.map(|item| (item, r)) },
            )
        };

        // 1. Incremental streaming proof: send chunk 1, wait for upstream to
        //    confirm receipt BEFORE sending chunk 2 and closing the stream.
        let (tx, rx) = mpsc::channel::<Result<axum::body::Bytes, std::io::Error>>(4);
        let body_stream = rx_stream(rx);
        let req_fut = client
            .post(format!("http://127.0.0.1:{port}/stream"))
            .bearer_auth(&token)
            .body(reqwest::Body::wrap_stream(body_stream))
            .send();

        let send_task = tokio::spawn(req_fut);
        tx.send(Ok(axum::body::Bytes::from_static(b"chunk-one")))
            .await
            .unwrap();
        tokio::time::timeout(
            std::time::Duration::from_secs(2),
            first_chunk_received.notified(),
        )
        .await
        .expect("upstream must receive chunk 1 BEFORE client closes the POST body");

        tx.send(Ok(axum::body::Bytes::from_static(b"-chunk-two")))
            .await
            .unwrap();
        drop(tx);
        let resp = send_task.await.unwrap().unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(resp.text().await.unwrap(), "19");

        // 2. Declared Content-Length > limit -> immediate 413.
        let resp_cl = client
            .post(format!("http://127.0.0.1:{port}/stream"))
            .bearer_auth(&token)
            .body(vec![b'a'; 1500])
            .send()
            .await
            .unwrap();
        assert_eq!(resp_cl.status(), StatusCode::PAYLOAD_TOO_LARGE);

        // 3. Chunked streaming upload exceeding limit -> 413 Payload Too Large.
        let (tx_big, rx_big) = mpsc::channel::<Result<axum::body::Bytes, std::io::Error>>(4);
        let big_stream = rx_stream(rx_big);
        let big_task = tokio::spawn({
            let client = client.clone();
            let token = token.clone();
            async move {
                client
                    .post(format!("http://127.0.0.1:{port}/stream"))
                    .bearer_auth(&token)
                    .body(reqwest::Body::wrap_stream(big_stream))
                    .send()
                    .await
                    .unwrap()
            }
        });
        let _ = tx_big
            .send(Ok(axum::body::Bytes::from(vec![b'x'; 600])))
            .await;
        let _ = tx_big
            .send(Ok(axum::body::Bytes::from(vec![b'y'; 600])))
            .await;
        drop(tx_big);
        let resp_big = big_task.await.unwrap();
        assert_eq!(resp_big.status(), StatusCode::PAYLOAD_TOO_LARGE);

        // 4. Upstream replies early (400) before consuming a streaming upload ->
        //    proxy returns the upstream 400 cleanly without hanging.
        let (tx_early, rx_early) = mpsc::channel::<Result<axum::body::Bytes, std::io::Error>>(2);
        let early_stream = rx_stream(rx_early);
        let _ = tx_early
            .send(Ok(axum::body::Bytes::from_static(b"hi")))
            .await;
        // Keep the sender alive until AFTER the response. Closing it here
        // would let a fully buffering proxy pass this early-response check.
        let resp_early = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            client
                .post(format!("http://127.0.0.1:{port}/early-error"))
                .bearer_auth(&token)
                .body(reqwest::Body::wrap_stream(early_stream))
                .send(),
        )
        .await
        .expect("upstream error must arrive while the upload is still open")
        .unwrap();
        assert_eq!(resp_early.status(), StatusCode::BAD_REQUEST);
        assert_eq!(resp_early.text().await.unwrap(), "rejected early");
        drop(tx_early);

        proxy_handle.abort();
        up_handle.abort();
        let _ = proxy_handle.await;
        let _ = up_handle.await;
    }
}
