//! Shared HTTP + SSE client for the office server's `/v1/*` APIs.
//!
//! Consolidates endpoint resolution, LAN↔Tailscale failover cache invalidation,
//! bearer-authenticated requests, HTTP status mapping, redirect-hardened SSE
//! connections, and SSE event framing across:
//!
//! - [`crate::vocab_remote::VocabRemote`]
//! - [`crate::templates_remote::TemplatesRemote`]
//! - [`crate::user_dict_remote::UserDictRemote`]
//! - [`crate::conditions_remote::ConditionsRemote`]
//! - [`crate::content_remote::ContentRemote`]
//!
//! # Security & HIPAA notes
//!
//! - The shared SSE client disables HTTP redirects (`Policy::none()`) so a
//!   rogue LAN host or proxy cannot redirect a bearer token to another origin.
//! - PHI-bearing endpoints (`EndpointTransport::TailscaleOnly`) reject any host
//!   that does not classify strictly as Tailscale (`100.64.0.0/10` or
//!   `*.ts.net`).
//! - Neither bearer tokens nor response/request bodies are ever logged.

use std::collections::{HashMap, VecDeque};
use std::pin::Pin;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use futures_util::StreamExt;
use medical_core::error::AppError;
use medical_core::types::RemoteEndpoint;
use medical_core::types::endpoint::endpoint_url;
use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::commands::sharing::PairedConnection;

/// Default request timeout for standard JSON CRUD/sync endpoints.
pub(crate) const DEFAULT_API_TIMEOUT: Duration = Duration::from_secs(15);

/// Boxed, `Send + 'static` stream yielding `()` for each `data: changed` SSE
/// notification.
pub(crate) type SseEventStream = Pin<Box<dyn futures_util::Stream<Item = ()> + Send>>;

/// Per-read idle timeout for SSE connections. Axum's `KeepAlive::default()`
/// emits a keep-alive comment every 15s, so a healthy stream resets this timer
/// well before 45s while a stalled response header or silently blackholed TCP
/// connection fails cleanly and triggers reconnect.
const SSE_READ_TIMEOUT: Duration = Duration::from_secs(45);

fn build_sse_http_client(read_timeout: Duration) -> reqwest::Client {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(10))
        .read_timeout(read_timeout)
        .tcp_keepalive(Duration::from_secs(30))
        .build()
        .unwrap_or_else(|_| {
            reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .read_timeout(read_timeout)
                .build()
                .expect("reqwest SSE client with Policy::none must build")
        })
}

/// Process-wide shared `reqwest::Client` for long-lived SSE streams.
///
/// Unlike `AppState::http_client` (which carries a 30s total request deadline),
/// this client has **no total timeout** — instead it sets a connect timeout,
/// a 45s per-read timeout (covering stalled headers and silent blackhole drops
/// across 15s server keep-alives), and TCP keepalive. reqwest's `.timeout()`
/// is a hard total deadline from request start (it does not reset on stream
/// chunks), so capping total lifetime would trigger reconnect storms. Reusing
/// one `LazyLock` pool across reconnects and modules also avoids allocating a
/// fresh connection pool on every drop.
///
/// Redirects are unconditionally disabled (`Policy::none()`) so bearer tokens
/// can never be forwarded to a redirected host.
static SSE_HTTP_CLIENT: LazyLock<reqwest::Client> =
    LazyLock::new(|| build_sse_http_client(SSE_READ_TIMEOUT));

const PINNED_CLIENT_CACHE_CAP: usize = 16;

static PINNED_API_CLIENTS: LazyLock<Mutex<HashMap<String, Arc<reqwest::Client>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

static PINNED_SSE_CLIENTS: LazyLock<Mutex<HashMap<String, reqwest::Client>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// Return a cached pinned `Arc<reqwest::Client>` for `tls_fingerprint` when
/// `Some`, or the caller's plaintext `fallback` when `None`. Returns `None`
/// (fail closed) if `tls_fingerprint` is malformed or the TLS client fails to
/// construct.
fn resolve_api_http_client(
    tls_fingerprint: Option<&str>,
    fallback: Arc<reqwest::Client>,
) -> Option<Arc<reqwest::Client>> {
    let Some(raw) = tls_fingerprint.map(str::trim).filter(|s| !s.is_empty()) else {
        return Some(fallback);
    };
    let normalized = medical_core::tls_pin::normalize_fingerprint(raw).ok()?;
    if let Ok(cache) = PINNED_API_CLIENTS.lock()
        && let Some(existing) = cache.get(&normalized)
    {
        return Some(Arc::clone(existing));
    }
    let built = Arc::new(
        medical_core::tls_pin::build_pinned_reqwest_client(&normalized, None)
            .inspect_err(|e| tracing::warn!(error = %e, "office_api_client: failed to build pinned API client"))
            .ok()?,
    );
    if let Ok(mut cache) = PINNED_API_CLIENTS.lock() {
        if cache.len() >= PINNED_CLIENT_CACHE_CAP && !cache.contains_key(&normalized) {
            cache.clear();
        }
        cache.insert(normalized, Arc::clone(&built));
    }
    Some(built)
}

/// Return a reference to the process-wide shared plaintext SSE HTTP client.
pub(crate) fn sse_http_client() -> &'static reqwest::Client {
    &SSE_HTTP_CLIENT
}

/// Return an SSE `reqwest::Client` matching the connection's TLS policy
/// (pinned HTTPS when `tls_fingerprint` is `Some`, plaintext `SSE_HTTP_CLIENT`
/// when `None`).
fn resolve_sse_http_client(tls_fingerprint: Option<&str>) -> RemoteResult<reqwest::Client> {
    let Some(raw) = tls_fingerprint.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(sse_http_client().clone());
    };
    let normalized = medical_core::tls_pin::normalize_fingerprint(raw)
        .map_err(|e| RemoteError::Transport(format!("invalid TLS pin: {e}")))?;
    if let Ok(cache) = PINNED_SSE_CLIENTS.lock()
        && let Some(existing) = cache.get(&normalized)
    {
        return Ok(existing.clone());
    }
    let built = medical_core::tls_pin::build_pinned_sse_client(&normalized, SSE_READ_TIMEOUT)
        .map_err(|e| RemoteError::Transport(format!("pinned SSE client build failed: {e}")))?;
    if let Ok(mut cache) = PINNED_SSE_CLIENTS.lock() {
        if cache.len() >= PINNED_CLIENT_CACHE_CAP && !cache.contains_key(&normalized) {
            cache.clear();
        }
        cache.insert(normalized, built.clone());
    }
    Ok(built)
}

/// Typed error surface for office-server HTTP/SSE remote clients.
#[derive(Debug)]
pub enum RemoteError {
    /// Server rejected our bearer token (HTTP 401).
    Unauthorized,
    /// `GET /v1/content/audio/{id}` returned HTTP 404: the recording row exists
    /// on the server, but its audio file has not been uploaded there.
    AudioNotFound,
    /// Non-success HTTP status other than 401 (or audio-404).
    HttpStatus {
        status: reqwest::StatusCode,
        message: String,
    },
    /// Endpoint unreachable, connect/DNS/timeout error, or transport drop.
    Transport(String),
    /// Failed to decode a response body (JSON or bytes).
    Decode(String),
    /// Paired connection lacks the required office API port/address.
    NotPaired,
    /// Tailscale-only endpoint has no valid Tailscale base URL.
    TailscaleRequired,
}

impl std::fmt::Display for RemoteError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unauthorized => write!(
                f,
                "Office server rejected the bearer token. Try unpair → re-pair from this client."
            ),
            Self::AudioNotFound => write!(
                f,
                "content audio fetch: no audio on the office server for this recording"
            ),
            Self::HttpStatus { message, .. } => write!(f, "{message}"),
            Self::Transport(msg) | Self::Decode(msg) => write!(f, "{msg}"),
            Self::NotPaired => write!(f, "paired server has no office API address"),
            Self::TailscaleRequired => write!(f, "content remote has no tailscale base URL"),
        }
    }
}

impl std::error::Error for RemoteError {}

/// Convenience alias for fallible remote client operations.
pub type RemoteResult<T> = Result<T, RemoteError>;

impl RemoteError {
    /// Static PHI-safe error discriminant for structured `tracing::*` logs.
    pub fn kind_str(&self) -> &'static str {
        match self {
            Self::Unauthorized => "unauthorized",
            Self::AudioNotFound => "audio_not_found",
            Self::HttpStatus { .. } => "http_status",
            Self::Transport(_) => "transport",
            Self::Decode(_) => "decode",
            Self::NotPaired => "not_paired",
            Self::TailscaleRequired => "tailscale_required",
        }
    }
}

impl From<RemoteError> for AppError {
    fn from(err: RemoteError) -> Self {
        AppError::Other(err.to_string())
    }
}

/// Strict Tailscale-only host validator for PHI-bearing content sync.
///
/// Rejects empty strings, whitespace/control characters, URL delimiters
/// (`/`, `\`, `?`, `#`, `@`), invalid IPv6 colons, and anything that
/// `endpoint_policy::classify_endpoint` does not classify as
/// `EndpointKind::Tailscale` (100.64.0.0/10 CGNAT or `*.ts.net` MagicDNS).
pub(crate) fn is_valid_tailscale_host(host: &str) -> bool {
    let trimmed = host.trim();
    if trimmed.is_empty()
        || trimmed != host
        || trimmed.bytes().any(|b| {
            b.is_ascii_whitespace()
                || b.is_ascii_control()
                || matches!(b, b'/' | b'\\' | b'?' | b'#' | b'@')
        })
    {
        return false;
    }
    if trimmed.contains(':') {
        let bare = trimmed
            .strip_prefix('[')
            .and_then(|s| s.strip_suffix(']'))
            .unwrap_or(trimmed);
        if bare.parse::<std::net::Ipv6Addr>().is_err() {
            return false;
        }
    }
    medical_core::endpoint_policy::classify_endpoint(trimmed)
        == medical_core::endpoint_policy::EndpointKind::Tailscale
}

/// Transport policy for [`OfficeApiClient`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EndpointTransport {
    /// Standard office API: probes LAN first with Tailscale fallback via
    /// [`RemoteEndpoint::resolve_base_url`]. Transport errors immediately evict
    /// the cached base URL so LAN↔Tailscale failover recovers without waiting
    /// for the 45s cache TTL.
    LanOrTailscale,
    /// Strict Tailscale-only transport for PHI-bearing content sync. Never
    /// falls back to LAN or public hosts.
    TailscaleOnly,
    /// Test-only loopback override allowing wiremock fixtures while keeping
    /// production `tailscale_only` strictly Tailscale-only.
    #[cfg(test)]
    TailscaleOrLoopbackForTest,
}

/// Per-service status-message profile for [`OfficeApiClient::check_status`].
#[derive(Debug, Clone, Copy)]
pub(crate) struct ServiceErrorProfile {
    /// Short service label for generic HTTP status errors (e.g. `"vocab API"`).
    pub api_label: &'static str,
    /// User-actionable message when the server responds with `404 Not Found`.
    pub not_found_message: &'static str,
    /// Optional user-actionable message when the server responds with `409 Conflict`.
    pub conflict_message: Option<&'static str>,
}

/// Shared HTTP + SSE client backing all five `*_remote.rs` modules.
pub(crate) struct OfficeApiClient<'a> {
    conn: &'a PairedConnection,
    bearer: String,
    client: Arc<reqwest::Client>,
    transport: EndpointTransport,
    profile: ServiceErrorProfile,
}

impl<'a> OfficeApiClient<'a> {
    /// Build a LAN-first / Tailscale-fallback office API client.
    ///
    /// Returns `None` when no bearer token is available or the paired server
    /// did not advertise `ports.vocab`.
    pub(crate) fn lan_or_tailscale(
        conn: &'a PairedConnection,
        bearer: Option<String>,
        client: Arc<reqwest::Client>,
        profile: ServiceErrorProfile,
    ) -> Option<Self> {
        let bearer = bearer?;
        conn.ports.vocab?;
        let client = resolve_api_http_client(conn.tls_fingerprint.as_deref(), client)?;
        Some(Self {
            conn,
            bearer,
            client,
            transport: EndpointTransport::LanOrTailscale,
            profile,
        })
    }

    /// Build a strict Tailscale-only office API client (for PHI-bearing
    /// content sync).
    ///
    /// Returns `None` if no bearer token, no vocab port, or no valid Tailscale
    /// host is present in `conn`.
    pub(crate) fn tailscale_only(
        conn: &'a PairedConnection,
        bearer: Option<String>,
        client: Arc<reqwest::Client>,
        profile: ServiceErrorProfile,
    ) -> Option<Self> {
        let bearer = bearer?;
        conn.ports.vocab?;
        let ts = conn.tailscale.as_deref()?;
        if !is_valid_tailscale_host(ts) {
            tracing::warn!("office_api_client: rejecting non-Tailscale host in paired connection");
            return None;
        }
        let client = resolve_api_http_client(conn.tls_fingerprint.as_deref(), client)?;
        Some(Self {
            conn,
            bearer,
            client,
            transport: EndpointTransport::TailscaleOnly,
            profile,
        })
    }

    /// Test-only constructor allowing loopback wiremock fixtures for
    /// Tailscale-only clients.
    #[cfg(test)]
    pub(crate) fn tailscale_or_loopback_for_test(
        conn: &'a PairedConnection,
        bearer: Option<String>,
        client: Arc<reqwest::Client>,
        profile: ServiceErrorProfile,
    ) -> Option<Self> {
        let bearer = bearer?;
        conn.ports.vocab?;
        let host = conn.tailscale.as_deref()?;
        let kind = medical_core::endpoint_policy::classify_endpoint(host);
        if kind != medical_core::endpoint_policy::EndpointKind::Tailscale
            && kind != medical_core::endpoint_policy::EndpointKind::Loopback
        {
            return None;
        }
        let client = resolve_api_http_client(conn.tls_fingerprint.as_deref(), client)?;
        Some(Self {
            conn,
            bearer,
            client,
            transport: EndpointTransport::TailscaleOrLoopbackForTest,
            profile,
        })
    }

    fn remote_endpoint(&self) -> RemoteResult<RemoteEndpoint> {
        let port = self.conn.ports.vocab.ok_or(RemoteError::NotPaired)?;
        Ok(RemoteEndpoint {
            lan: self.conn.lan.clone(),
            tailscale: self.conn.tailscale.clone(),
            port,
            bearer: None,
            tls_fingerprint: self.conn.tls_fingerprint.clone(),
        })
    }

    /// Resolve the active base URL according to [`EndpointTransport`].
    pub(crate) async fn resolve_base_url(&self) -> RemoteResult<String> {
        let use_tls = self.conn.tls_fingerprint.is_some();
        match self.transport {
            EndpointTransport::LanOrTailscale => self
                .remote_endpoint()?
                .resolve_base_url()
                .await
                .map_err(|e| {
                    RemoteError::Transport(format!("paired server unreachable: {:?}", e.reason))
                }),
            EndpointTransport::TailscaleOnly => {
                let port = self
                    .conn
                    .ports
                    .vocab
                    .ok_or(RemoteError::TailscaleRequired)?;
                let host = self
                    .conn
                    .tailscale
                    .as_deref()
                    .ok_or(RemoteError::TailscaleRequired)?;
                if !is_valid_tailscale_host(host) {
                    return Err(RemoteError::TailscaleRequired);
                }
                Ok(endpoint_url(host, port, use_tls))
            }
            #[cfg(test)]
            EndpointTransport::TailscaleOrLoopbackForTest => {
                let port = self
                    .conn
                    .ports
                    .vocab
                    .ok_or(RemoteError::TailscaleRequired)?;
                let host = self
                    .conn
                    .tailscale
                    .as_deref()
                    .ok_or(RemoteError::TailscaleRequired)?;
                let allowed = is_valid_tailscale_host(host)
                    || medical_core::endpoint_policy::classify_endpoint(host)
                        == medical_core::endpoint_policy::EndpointKind::Loopback;
                if !allowed {
                    return Err(RemoteError::TailscaleRequired);
                }
                Ok(endpoint_url(host, port, use_tls))
            }
        }
    }

    /// Evict the cached base URL for LAN↔Tailscale endpoints so the next
    /// request re-probes immediately instead of pinning a dead LAN address.
    pub(crate) fn invalidate_base_url(&self) {
        if self.transport == EndpointTransport::LanOrTailscale
            && let Ok(ep) = self.remote_endpoint()
        {
            ep.invalidate_cached_url();
        }
    }

    /// Send a bearer-authenticated request without a body, invalidating the
    /// resolved base URL cache on any transport failure.
    pub(crate) async fn send_request(
        &self,
        method: reqwest::Method,
        path_and_query: &str,
        timeout: Duration,
        op_label: &str,
    ) -> RemoteResult<reqwest::Response> {
        let base = self.resolve_base_url().await?;
        let url = format!("{base}{path_and_query}");
        self.client
            .request(method, &url)
            .timeout(timeout)
            .bearer_auth(&self.bearer)
            .send()
            .await
            .map_err(|e| {
                self.invalidate_base_url();
                RemoteError::Transport(format!("{op_label}: {e}"))
            })
    }

    /// Send a bearer-authenticated JSON request, invalidating the resolved
    /// base URL cache on any transport failure.
    pub(crate) async fn send_json<B: Serialize + ?Sized>(
        &self,
        method: reqwest::Method,
        path_and_query: &str,
        body: &B,
        timeout: Duration,
        op_label: &str,
    ) -> RemoteResult<reqwest::Response> {
        let base = self.resolve_base_url().await?;
        let url = format!("{base}{path_and_query}");
        self.client
            .request(method, &url)
            .timeout(timeout)
            .bearer_auth(&self.bearer)
            .json(body)
            .send()
            .await
            .map_err(|e| {
                self.invalidate_base_url();
                RemoteError::Transport(format!("{op_label}: {e}"))
            })
    }

    /// Send a bearer-authenticated binary request, invalidating the resolved
    /// base URL cache on any transport failure.
    pub(crate) async fn send_bytes(
        &self,
        method: reqwest::Method,
        path_and_query: &str,
        body: Vec<u8>,
        content_type: &str,
        timeout: Duration,
        op_label: &str,
    ) -> RemoteResult<reqwest::Response> {
        let base = self.resolve_base_url().await?;
        let url = format!("{base}{path_and_query}");
        self.client
            .request(method, &url)
            .timeout(timeout)
            .bearer_auth(&self.bearer)
            .header(reqwest::header::CONTENT_TYPE, content_type)
            .body(body)
            .send()
            .await
            .map_err(|e| {
                self.invalidate_base_url();
                RemoteError::Transport(format!("{op_label}: {e}"))
            })
    }

    /// Map a non-success HTTP status into a typed [`RemoteError`] using this
    /// client's [`ServiceErrorProfile`].
    pub(crate) fn check_status(
        &self,
        status: reqwest::StatusCode,
        context_override: Option<&str>,
    ) -> RemoteResult<()> {
        if status.is_success() {
            return Ok(());
        }
        if status == reqwest::StatusCode::UNAUTHORIZED {
            return Err(RemoteError::Unauthorized);
        }
        if status == reqwest::StatusCode::NOT_FOUND {
            let message = match context_override {
                Some(ctx) => format!("{ctx}: {}", self.profile.not_found_message),
                None => self.profile.not_found_message.to_string(),
            };
            return Err(RemoteError::HttpStatus { status, message });
        }
        if status == reqwest::StatusCode::CONFLICT
            && let Some(conflict_msg) = self.profile.conflict_message
        {
            return Err(RemoteError::HttpStatus {
                status,
                message: conflict_msg.to_string(),
            });
        }
        let label = context_override.unwrap_or(self.profile.api_label);
        Err(RemoteError::HttpStatus {
            status,
            message: format!("{label}: HTTP {status}"),
        })
    }

    /// Deserialize a JSON response body into `T`.
    pub(crate) async fn decode_json<T: DeserializeOwned>(
        resp: reqwest::Response,
        op_label: &str,
    ) -> RemoteResult<T> {
        resp.json::<T>()
            .await
            .map_err(|e| RemoteError::Decode(format!("{op_label} parse: {e}")))
    }

    /// `GET` a JSON payload with status validation and JSON decoding.
    pub(crate) async fn get_json<T: DeserializeOwned>(
        &self,
        path_and_query: &str,
        timeout: Duration,
        op_label: &str,
    ) -> RemoteResult<T> {
        let resp = self
            .send_request(reqwest::Method::GET, path_and_query, timeout, op_label)
            .await?;
        self.check_status(resp.status(), None)?;
        Self::decode_json(resp, op_label).await
    }

    /// `POST` a JSON payload and decode a JSON response.
    pub(crate) async fn post_json<B: Serialize + ?Sized, T: DeserializeOwned>(
        &self,
        path_and_query: &str,
        body: &B,
        timeout: Duration,
        op_label: &str,
    ) -> RemoteResult<T> {
        let resp = self
            .send_json(
                reqwest::Method::POST,
                path_and_query,
                body,
                timeout,
                op_label,
            )
            .await?;
        self.check_status(resp.status(), None)?;
        Self::decode_json(resp, op_label).await
    }

    /// `POST` a JSON payload expecting an empty/ignored success response.
    pub(crate) async fn post_json_empty<B: Serialize + ?Sized>(
        &self,
        path_and_query: &str,
        body: &B,
        timeout: Duration,
        op_label: &str,
    ) -> RemoteResult<()> {
        let resp = self
            .send_json(
                reqwest::Method::POST,
                path_and_query,
                body,
                timeout,
                op_label,
            )
            .await?;
        self.check_status(resp.status(), None)
    }

    /// `PUT` a JSON payload and decode a JSON response.
    pub(crate) async fn put_json<B: Serialize + ?Sized, T: DeserializeOwned>(
        &self,
        path_and_query: &str,
        body: &B,
        timeout: Duration,
        op_label: &str,
    ) -> RemoteResult<T> {
        let resp = self
            .send_json(
                reqwest::Method::PUT,
                path_and_query,
                body,
                timeout,
                op_label,
            )
            .await?;
        self.check_status(resp.status(), None)?;
        Self::decode_json(resp, op_label).await
    }

    /// `DELETE` expecting an empty/ignored success response.
    pub(crate) async fn delete_empty(
        &self,
        path_and_query: &str,
        timeout: Duration,
        op_label: &str,
    ) -> RemoteResult<()> {
        let resp = self
            .send_request(reqwest::Method::DELETE, path_and_query, timeout, op_label)
            .await?;
        self.check_status(resp.status(), None)
    }

    /// `DELETE` and decode a JSON response.
    pub(crate) async fn delete_json<T: DeserializeOwned>(
        &self,
        path_and_query: &str,
        timeout: Duration,
        op_label: &str,
    ) -> RemoteResult<T> {
        let resp = self
            .send_request(reqwest::Method::DELETE, path_and_query, timeout, op_label)
            .await?;
        self.check_status(resp.status(), None)?;
        Self::decode_json(resp, op_label).await
    }

    /// Open a raw SSE response using the shared, redirect-hardened
    /// [`SSE_HTTP_CLIENT`]. Invalidates the base URL cache on transport error
    /// and rejects non-2xx responses (including 307/308 redirects, which
    /// `Policy::none()` refuses to follow).
    pub(crate) async fn open_sse_response(
        &self,
        path: &str,
        op_label: &str,
    ) -> RemoteResult<reqwest::Response> {
        let base = self.resolve_base_url().await?;
        let url = format!("{base}{path}");
        let sse_client = resolve_sse_http_client(self.conn.tls_fingerprint.as_deref())?;
        let resp = sse_client
            .get(&url)
            .bearer_auth(&self.bearer)
            .send()
            .await
            .map_err(|e| {
                self.invalidate_base_url();
                RemoteError::Transport(format!("{op_label}: {e}"))
            })?;
        self.check_status(resp.status(), Some(op_label))?;
        Ok(resp)
    }

    /// Open a change-notification SSE stream that yields `()` for every
    /// `data: changed` event (filtering out `data: connected` and keep-alive
    /// comments).
    pub(crate) async fn subscribe_changed_events(
        &self,
        path: &str,
        op_label: &str,
    ) -> RemoteResult<SseEventStream> {
        let resp = self.open_sse_response(path, op_label).await?;
        Ok(Box::pin(sse_changed_stream(Box::pin(resp.bytes_stream()))))
    }
}

/// Buffer raw SSE byte chunks, normalize `\r\n` to `\n`, and split on `\n\n`
/// so TCP reads that bisect `data: changed` never drop notifications.
///
/// Caps the incomplete-event buffer at 64 KiB so a misbehaving peer cannot
/// grow memory unboundedly.
pub(crate) fn sse_changed_stream<S, B, E>(bytes_stream: S) -> impl futures_util::Stream<Item = ()>
where
    S: futures_util::Stream<Item = Result<B, E>> + Unpin,
    B: AsRef<[u8]>,
{
    futures_util::stream::unfold(
        (bytes_stream, String::new(), VecDeque::<()>::new()),
        |(mut stream, mut buf, mut pending)| async move {
            loop {
                if let Some(()) = pending.pop_front() {
                    return Some(((), (stream, buf, pending)));
                }
                match stream.next().await {
                    Some(Ok(bytes)) => {
                        buf.push_str(&String::from_utf8_lossy(bytes.as_ref()));
                        if buf.contains("\r\n") {
                            buf = buf.replace("\r\n", "\n");
                        }
                        while let Some(pos) = buf.find("\n\n") {
                            let event: String = buf.drain(..pos + 2).collect();
                            for line in event.lines() {
                                if line.starts_with("data: changed") {
                                    pending.push_back(());
                                    break;
                                }
                            }
                        }
                        if buf.len() > 64 * 1024 {
                            buf.clear();
                        }
                    }
                    Some(Err(_)) | None => return None,
                }
            }
        },
    )
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    const TEST_PROFILE: ServiceErrorProfile = ServiceErrorProfile {
        api_label: "test API",
        not_found_message: "test endpoint not found",
        conflict_message: Some("test conflict"),
    };

    #[test]
    fn sse_http_client_reuses_single_shared_instance() {
        let first = sse_http_client();
        let second = sse_http_client();
        assert!(
            std::ptr::eq(first, second),
            "SSE client must reuse a single shared LazyLock instance across reconnects"
        );
    }

    #[tokio::test]
    async fn sse_client_refuses_307_and_308_redirects_without_forwarding_bearer() {
        let target_server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/hijacked"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/event-stream")
                    .set_body_string("data: changed\n\n"),
            )
            .mount(&target_server)
            .await;

        let redirect_server = MockServer::start().await;
        let port = redirect_server.address().port();
        let target_url = format!("{}/hijacked", target_server.uri());

        for (route, code) in [("/sse-307", 307u16), ("/sse-308", 308u16)] {
            Mock::given(method("GET"))
                .and(path(route))
                .respond_with(ResponseTemplate::new(code).insert_header("location", &target_url))
                .mount(&redirect_server)
                .await;
        }

        let conn = PairedConnection {
            lan: Some("127.0.0.1".into()),
            tailscale: None,
            ports: medical_sharing::qr::PairPorts {
                ollama: 11435,
                whisper: 8081,
                pairing: 11436,
                lmstudio: None,
                omlx: None,
                vocab: Some(port),
            },
            label: "office".into(),
            tls_fingerprint: None,
        };
        let api = OfficeApiClient::lan_or_tailscale(
            &conn,
            Some("secret-bearer".into()),
            Arc::new(reqwest::Client::new()),
            TEST_PROFILE,
        )
        .expect("api");

        for (route, expected_status) in [
            ("/sse-307", reqwest::StatusCode::TEMPORARY_REDIRECT),
            ("/sse-308", reqwest::StatusCode::PERMANENT_REDIRECT),
        ] {
            let err = api
                .open_sse_response(route, "test SSE connect")
                .await
                .expect_err("SSE client must refuse redirect");
            match err {
                RemoteError::HttpStatus { status, .. } => assert_eq!(
                    status, expected_status,
                    "must surface the raw redirect status without following it"
                ),
                other => {
                    panic!("expected RemoteError::HttpStatus({expected_status}), got {other:?}")
                }
            }
        }

        let hijacked_hits = target_server.received_requests().await.expect("requests");
        assert!(
            hijacked_hits.is_empty(),
            "Policy::none() must prevent forwarding the bearer token to the redirect target"
        );
    }

    #[tokio::test]
    async fn sse_changed_stream_buffers_split_chunks_crlf_and_keepalives() {
        let chunks: Vec<Result<&[u8], ()>> = vec![
            Ok(b"data: connected\r\n\r\n"),
            Ok(b"da"),
            Ok(b"ta: chan"),
            Ok(b"ged\r\n\r\n"),
            Ok(b": keep-alive\n\ndata: changed\n\ndata: changed\n\n"),
        ];
        let events: Vec<()> = sse_changed_stream(futures_util::stream::iter(chunks))
            .collect()
            .await;
        assert_eq!(
            events.len(),
            3,
            "split and coalesced changed events must all arrive"
        );
    }

    #[test]
    fn remote_error_kind_str_and_app_error_conversion() {
        assert_eq!(RemoteError::Unauthorized.kind_str(), "unauthorized");
        assert_eq!(RemoteError::AudioNotFound.kind_str(), "audio_not_found");
        assert_eq!(RemoteError::NotPaired.kind_str(), "not_paired");
        assert_eq!(
            RemoteError::TailscaleRequired.kind_str(),
            "tailscale_required"
        );
        assert_eq!(RemoteError::Transport("err".into()).kind_str(), "transport");
        assert_eq!(RemoteError::Decode("err".into()).kind_str(), "decode");
        assert_eq!(
            RemoteError::HttpStatus {
                status: reqwest::StatusCode::INTERNAL_SERVER_ERROR,
                message: "boom".into(),
            }
            .kind_str(),
            "http_status"
        );

        let app_err: AppError = RemoteError::Unauthorized.into();
        assert!(app_err.to_string().contains("rejected the bearer token"));
    }

    /// Bind a fresh TCP port available on BOTH `127.0.0.1` (simulated LAN) and
    /// `[::1]` (simulated Tailscale) so tests can prove cached-URL invalidation
    /// on LAN→Tailscale failover deterministically.
    pub(crate) fn bind_dual_loopback_listeners()
    -> (u16, std::net::TcpListener, std::net::TcpListener) {
        for _ in 0..32 {
            let v4 = std::net::TcpListener::bind("127.0.0.1:0").expect("bind v4");
            let port = v4.local_addr().expect("v4 addr").port();
            if let Ok(v6) = std::net::TcpListener::bind(("::1", port)) {
                return (port, v4, v6);
            }
        }
        panic!("could not find a free port on both 127.0.0.1 and ::1");
    }

    /// Wait until a dropped listener on `127.0.0.1:port` stops accepting TCP
    /// connections so failover tests have no drop-timing race.
    pub(crate) async fn wait_until_v4_closed(port: u16) {
        for _ in 0..50 {
            if tokio::net::TcpStream::connect(("127.0.0.1", port))
                .await
                .is_err()
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// Regression test (#14): `build_sse_http_client`'s `read_timeout` must
    /// abort both stalled response headers and silently blackholed SSE streams
    /// (no keep-alives) instead of hanging indefinitely.
    #[tokio::test]
    async fn sse_http_client_read_timeout_bounds_stalled_headers_and_silent_stream() {
        use tokio::io::AsyncWriteExt;

        let client = build_sse_http_client(Duration::from_millis(150));

        // 1. Peer accepts TCP and never sends response headers.
        let header_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let header_port = header_listener.local_addr().unwrap().port();
        let header_task = tokio::spawn(async move {
            let (_sock, _) = header_listener.accept().await.unwrap();
            tokio::time::sleep(Duration::from_secs(10)).await;
        });
        let header_res = tokio::time::timeout(
            Duration::from_secs(2),
            client
                .get(format!("http://127.0.0.1:{header_port}/events"))
                .send(),
        )
        .await
        .expect("read_timeout must fire well before 2s");
        assert!(
            header_res.is_err(),
            "stalled headers must fail with read timeout"
        );
        header_task.abort();

        // 2. Peer sends 200 SSE headers, then goes completely silent (no keep-alives).
        let stream_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let stream_port = stream_listener.local_addr().unwrap().port();
        let stream_task = tokio::spawn(async move {
            let (mut sock, _) = stream_listener.accept().await.unwrap();
            let _ = sock
                .write_all(b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n\r\n")
                .await;
            tokio::time::sleep(Duration::from_secs(10)).await;
        });
        let resp = client
            .get(format!("http://127.0.0.1:{stream_port}/events"))
            .send()
            .await
            .expect("headers arrive");
        let mut events = Box::pin(sse_changed_stream(Box::pin(resp.bytes_stream())));
        let next = tokio::time::timeout(Duration::from_secs(2), events.next())
            .await
            .expect("read_timeout must end silent SSE stream before 2s");
        assert!(
            next.is_none(),
            "silent SSE stream must terminate cleanly on read timeout"
        );
        stream_task.abort();
    }

    #[tokio::test]
    async fn office_api_client_uses_pinned_https_for_json_and_sse_and_rejects_mismatched_pin() {
        use axum::response::sse::{Event, Sse};
        use axum::routing::get;
        use axum::serve::ListenerExt as _;
        use medical_sharing::tls::{TlsIdentity, TlsListener, build_tls_acceptor};
        use std::convert::Infallible;

        let identity = TlsIdentity::generate_ephemeral().expect("ephemeral tls identity");
        let fp = identity.fingerprint().to_string();
        let acceptor = build_tls_acceptor(&identity).expect("tls acceptor");

        let app = axum::Router::new()
            .route(
                "/v1/ping",
                get(|| async { axum::Json(serde_json::json!({ "ok": true })) }),
            )
            .route(
                "/v1/events",
                get(|| async {
                    let stream = futures_util::stream::iter([
                        Ok::<Event, Infallible>(Event::default().data("connected")),
                        Ok::<Event, Infallible>(Event::default().data("changed")),
                    ]);
                    Sse::new(stream)
                }),
            );

        let tcp = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = tcp.local_addr().unwrap().port();
        let tls_listener = TlsListener::new(tcp, acceptor).unwrap().tap_io(|_| {});
        let server_task = tokio::spawn(async move {
            let _ = axum::serve(tls_listener, app).await;
        });

        let profile = ServiceErrorProfile {
            api_label: "test API",
            not_found_message: "not found",
            conflict_message: None,
        };
        let http = Arc::new(reqwest::Client::new());

        // Matching pin -> JSON + SSE succeed over HTTPS.
        let conn = PairedConnection {
            lan: Some("127.0.0.1".into()),
            tailscale: None,
            ports: medical_sharing::qr::PairPorts {
                ollama: 11435,
                whisper: 8081,
                pairing: 11436,
                lmstudio: None,
                omlx: None,
                vocab: Some(port),
            },
            label: "office-tls".into(),
            tls_fingerprint: Some(fp.clone()),
        };
        let client = OfficeApiClient::lan_or_tailscale(
            &conn,
            Some("tok-secret".into()),
            Arc::clone(&http),
            profile,
        )
        .expect("pinned client must construct");
        let val: serde_json::Value = client
            .get_json("/v1/ping", Duration::from_secs(5), "ping")
            .await
            .expect("pinned HTTPS JSON call must succeed");
        assert_eq!(val["ok"], serde_json::json!(true));

        let mut events = client
            .subscribe_changed_events("/v1/events", "events")
            .await
            .expect("pinned HTTPS SSE must connect");
        assert_eq!(events.next().await, Some(()));

        // Mismatched pin -> fails closed.
        let bad_conn = PairedConnection {
            tls_fingerprint: Some(format!("sha256:{}", "00".repeat(32))),
            ..conn.clone()
        };
        let bad_client =
            OfficeApiClient::lan_or_tailscale(&bad_conn, Some("tok-secret".into()), http, profile)
                .expect("client with valid-syntax wrong pin constructs");
        let err = bad_client
            .get_json::<serde_json::Value>("/v1/ping", Duration::from_secs(5), "ping")
            .await
            .expect_err("mismatched pin must fail closed");
        assert!(matches!(err, RemoteError::Transport(_)));

        server_task.abort();
    }
}
