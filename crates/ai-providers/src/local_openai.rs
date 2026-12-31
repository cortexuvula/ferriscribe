//! Shared implementation for FerriScribe's local OpenAI-compatible providers.
//!
//! [`OllamaProvider`](crate::ollama::OllamaProvider),
//! [`LmStudioProvider`](crate::lmstudio::LmStudioProvider), and
//! [`OmlxProvider`](crate::omlx::OmlxProvider) are thin wrappers around
//! [`LocalOpenAiProvider`]; everything they have in common — endpoint
//! validation, LAN/Tailscale resolution with a 30-second cache, bearer-token
//! propagation, thinking-model control, and the [`AiProvider`] surface over
//! [`OpenAiCompatibleClient`] — lives here, parameterized by a static
//! [`ProviderMeta`].
//!
//! # Endpoint resolution
//!
//! When a [`RemoteEndpoint`] is configured (via [`new_with_endpoint`] or
//! [`set_endpoint`]), the provider probes LAN then Tailscale addresses with
//! a 30-second cache. This supports multi-network deployments where the
//! inference server runs on a LAN machine but the clinician connects via
//! Tailscale when working remotely.
//!
//! # Thread safety & bound dispatches
//!
//! Routing state (`endpoint`, `bearer`, `thinking_disabled`) is unified into
//! [`AiRoute`] behind one `RwLock<AiRoute>` and read/replaced atomically as a
//! unit. The resolved-URL cache is a destination-tagged `Arc<UrlCache>` shared
//! with every [`BoundAiProvider`] snapshot so binding costs no extra probe and
//! stale URLs can never leak across route changes.
//!
//! No mutex is held across HTTP calls: each call constructs a lightweight
//! [`OpenAiCompatibleClient`] from the shared `reqwest::Client`, the resolved
//! URL, and the frozen bearer, so concurrent completions run in parallel.
//!
//! [`new_with_endpoint`]: LocalOpenAiProvider::new_with_endpoint
//! [`set_endpoint`]: LocalOpenAiProvider::set_endpoint
//! [`AiProvider`]: medical_core::traits::AiProvider

use std::collections::VecDeque;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::task::{Context, Poll};

use async_trait::async_trait;
use futures_core::Stream;
use reqwest::Client;
use tokio::sync::Mutex;

use medical_core::{
    error::{AppError, AppResult, ServiceKind},
    traits::AiProvider,
    types::endpoint::endpoint_url,
    types::settings::AiProviderId,
    types::{
        CompletionRequest, CompletionResponse, Message, MessageContent, ModelInfo,
        REASONING_EFFORT_DISABLE, RemoteEndpoint, Role, StreamChunk, ToolCompletionResponse,
        ToolDef,
    },
};

use crate::http_client::RetryConfig;
use crate::openai_compat::OpenAiCompatibleClient;

// ─────────────────────────────────────────────────────────────────────────────
// Destination-tagged 30-second resolved-URL cache
// ─────────────────────────────────────────────────────────────────────────────

/// The addresses a request can be sent to, before any credential.
#[derive(Clone, Default, PartialEq, Eq)]
struct Destination {
    lan: Option<String>,
    tailscale: Option<String>,
    port: u16,
    tls_fingerprint: Option<String>,
}

impl Destination {
    fn of(endpoint: &RemoteEndpoint) -> Self {
        Self {
            lan: endpoint.lan.clone(),
            tailscale: endpoint.tailscale.clone(),
            port: endpoint.port,
            tls_fingerprint: endpoint.tls_fingerprint.clone(),
        }
    }
}

struct ResolvedCache {
    url: String,
    resolved_at: std::time::Instant,
}

const CACHE_TTL: std::time::Duration = std::time::Duration::from_secs(30);

/// The last URL a destination resolved to. Shared by a provider and every
/// [`BoundAiProvider`] view bound from it, so binding a dispatch costs no extra
/// probe. Every cached entry is tagged with the [`Destination`] it was resolved
/// FOR: once a rewiring splits a provider from a view bound before it, neither
/// may be handed the other's URL.
#[derive(Default)]
struct UrlCache {
    slot: Mutex<Option<(Destination, ResolvedCache)>>,
    epoch: AtomicU64,
}

impl UrlCache {
    async fn resolve(
        &self,
        endpoint: &Option<RemoteEndpoint>,
        static_base_url: &str,
        provider_display: &str,
    ) -> AppResult<String> {
        let Some(ep) = endpoint.as_ref() else {
            return Ok(static_base_url.to_string());
        };
        let destination = Destination::of(ep);
        let start_epoch = self.epoch.load(Ordering::Acquire);

        // Fast path: cache hit under a short-lived lock, no network probe.
        {
            let guard = self.slot.lock().await;
            if let Some((cached_dest, entry)) = guard.as_ref()
                && *cached_dest == destination
                && entry.resolved_at.elapsed() < CACHE_TTL
            {
                return Ok(entry.url.clone());
            }
        }

        // Slow path: probe the network with no locks held. The resolver
        // classifies WHY the probe failed (refused / DNS / timeout) —
        // the TCP-probe counterpart of preflight::classify_reqwest_error —
        // so the offline dialog shows the correct message instead of claiming
        // every failure was a timeout.
        let resolved = match ep.resolve_base_url().await {
            Ok(url) => url,
            Err(probe) => {
                let use_tls = ep.use_tls();
                let endpoint = probe
                    .host
                    .as_deref()
                    .map(|h| endpoint_url(h, ep.port, use_tls))
                    .or_else(|| {
                        ep.lan
                            .as_deref()
                            .map(|h| endpoint_url(h, ep.port, use_tls))
                            .or_else(|| {
                                ep.tailscale
                                    .as_deref()
                                    .map(|h| endpoint_url(h, ep.port, use_tls))
                            })
                    })
                    .unwrap_or_else(|| "(unresolved)".into());
                return Err(AppError::EndpointOffline {
                    service: ServiceKind::AiProvider,
                    endpoint,
                    reason: probe.reason,
                    provider_name: provider_display.into(),
                });
            }
        };
        let url = format!("{resolved}/v1");

        // Only populate the cache if no explicit `clear()` occurred while we
        // were probing. Even across concurrent distinct destinations, the
        // destination tag guarantees a bound view never receives another
        // destination's URL.
        if self.epoch.load(Ordering::Acquire) == start_epoch {
            *self.slot.lock().await = Some((
                destination,
                ResolvedCache {
                    url: url.clone(),
                    resolved_at: std::time::Instant::now(),
                },
            ));
        }
        Ok(url)
    }

    async fn clear(&self) {
        self.epoch.fetch_add(1, Ordering::AcqRel);
        *self.slot.lock().await = None;
    }

    /// Evict the cached URL if it still matches `failed_url` (e.g. after an
    /// `EndpointOffline` transport error when roaming off clinic LAN), so the
    /// next call re-probes LAN → Tailscale immediately instead of hitting the
    /// dead address for the rest of the 30 s TTL.
    async fn invalidate_url(&self, failed_url: &str) {
        let mut guard = self.slot.lock().await;
        if guard
            .as_ref()
            .is_some_and(|(_, entry)| entry.url == failed_url)
        {
            self.epoch.fetch_add(1, Ordering::AcqRel);
            *guard = None;
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────

/// Everything an outgoing AI request needs to know about where it goes, how it
/// authenticates, and whether thinking is suppressed. Read and replaced as ONE
/// unit behind `RwLock<AiRoute>`, so a request never mixes two routings and a
/// rewiring never leaves a stale bearer behind.
#[derive(Clone)]
pub struct AiRoute {
    /// Optional LAN/Tailscale endpoint; takes precedence over the static URL.
    pub endpoint: Option<RemoteEndpoint>,
    /// Optional bearer token sent as `Authorization: Bearer <token>`.
    bearer: Option<String>,
    /// When `true`, suppresses the reasoning/"thinking" phase per
    /// [`ProviderMeta::thinking`].
    pub thinking_disabled: bool,
    /// HTTP client matching this route's TLS policy (pinned HTTPS when
    /// `endpoint.tls_fingerprint` is set; shared plaintext client otherwise).
    http: Client,
}

/// The bearer credential never reaches `Debug` output — only `has_bearer: bool`.
impl std::fmt::Debug for AiRoute {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AiRoute")
            .field("endpoint", &self.endpoint)
            .field("has_bearer", &self.bearer.is_some())
            .field("thinking_disabled", &self.thinking_disabled)
            .finish()
    }
}

impl AiRoute {
    /// Whether this route carries a bearer credential.
    pub fn has_bearer(&self) -> bool {
        self.bearer.is_some()
    }

    /// Borrow the route's bearer credential for outbound HTTP authorization
    /// (e.g. bound-target preflight). Never log this value.
    pub fn bearer(&self) -> Option<&str> {
        self.bearer.as_deref()
    }
}

/// How a provider expresses "skip the reasoning phase" on the wire when the
/// user has disabled thinking. Each strategy exists because its server
/// accepts exactly one of them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThinkingControl {
    /// Force `reasoning_effort: "none"` on every request. The value is
    /// verified against Ollama 0.32.14, which 400-rejects `"off"` — its
    /// allowlist is `minimal|low|medium|high|xhigh|ultra|max|none`, with
    /// `"none"` as the disable value. (Ollama's native-API `think: false`
    /// does NOT work on `/v1`.)
    ReasoningEffortNone,
    /// Append an assistant prefill message containing a pre-closed
    /// `<think>` block — the model sees that thinking has "happened" and
    /// continues straight to the answer. Used by servers that silently drop
    /// every API-level thinking parameter (`enable_thinking`,
    /// `reasoning_effort`, `chat_template_kwargs`) but render proper Jinja
    /// chat templates: LM Studio (as of 0.4.16+) and oMLX. The model-side
    /// equivalent of the recommended server-side fix of editing the model's
    /// prompt template with `{%- set enable_thinking = false %}`, which
    /// needs no FerriScribe code and also disables thinking for every other
    /// client.
    AssistantPrefill,
}

/// The assistant-prefill payload used to suppress the reasoning/"thinking"
/// phase for [`ThinkingControl::AssistantPrefill`] providers: an
/// already-opened-and-closed empty `<think>` block.
const THINKING_PREFILL: &str = "<think>\n\n</think>\n\n";

/// Static identity and policy knobs that distinguish the local
/// OpenAI-compatible providers. Each provider crate module exports one
/// `static META` and delegates to [`LocalOpenAiProvider`].
#[derive(Debug)]
pub struct ProviderMeta {
    /// Wire id returned by [`AiProvider::name`] and stored in
    /// `AppConfig.ai_provider` / `ModelInfo.provider`.
    pub id: &'static str,
    /// Human-readable name for errors and logs ("Ollama", "LM Studio", "oMLX").
    pub display: &'static str,
    /// Base URL used when no host is configured (no `/v1` suffix).
    pub default_base: &'static str,
    /// `AppError::InvalidEndpoint` field name for endpoint-policy failures
    /// (e.g. `"ollama_host"`) — the frontend maps this to the offending input.
    pub err_field: &'static str,
    /// How `thinking_disabled` is expressed on the wire.
    pub thinking: ThinkingControl,
}

/// Apply [`ThinkingControl`] to an outgoing request when the route disables
/// thinking, or when the request itself opts out by carrying
/// `reasoning_effort: "none"`.
///
/// Returns `true` iff an assistant `<think>`-prefill message was appended
/// (used by [`BoundAiProvider`] to fall back cleanly without prefill if a
/// non-thinking model's chat template rejects the trailing assistant turn or
/// emits an empty completion).
fn apply_thinking_control_for(
    strategy: ThinkingControl,
    thinking_disabled: bool,
    request: &mut CompletionRequest,
) -> bool {
    let request_opts_out = request.reasoning_effort.as_deref() == Some(REASONING_EFFORT_DISABLE);
    if !thinking_disabled && !request_opts_out {
        return false;
    }
    match strategy {
        ThinkingControl::ReasoningEffortNone => {
            request.reasoning_effort = Some(REASONING_EFFORT_DISABLE.into());
            false
        }
        ThinkingControl::AssistantPrefill => {
            // Clear `reasoning_effort` on prefill-strategy servers so strict
            // OpenAI-compatible proxies/templates never 400 on the parameter.
            if request_opts_out {
                request.reasoning_effort = None;
            }
            // Never append a second trailing assistant turn (violates strict
            // user/assistant role alternation).
            if matches!(
                request.messages.last().map(|m| &m.role),
                Some(Role::Assistant)
            ) {
                return false;
            }
            request.messages.push(Message {
                role: Role::Assistant,
                content: MessageContent::Text(THINKING_PREFILL.into()),
                tool_calls: vec![],
            });
            true
        }
    }
}

/// Whether an `AppError::AiProvider` indicates a chat-template / bad-request
/// rejection (HTTP 400/422/500) that could stem from an injected assistant
/// prefill on a non-thinking model.
fn is_prefill_rejection_error(err: &AppError) -> bool {
    match err {
        AppError::AiProvider { message, .. } => {
            message.starts_with("HTTP 400")
                || message.starts_with("HTTP 422")
                || message.starts_with("HTTP 500")
        }
        _ => false,
    }
}

/// The shared local OpenAI-compatible provider. Implements the full
/// [`AiProvider`] trait; the per-provider types wrap this and add nothing
/// but their [`ProviderMeta`].
///
/// Holds a shared `reqwest::Client`, destination-tagged `Arc<UrlCache>`, and
/// unified `RwLock<AiRoute>`. Call [`Self::bound`] to snapshot the current
/// route into a [`BoundAiProvider`] whose routing is immune to subsequent
/// `set_endpoint` / `set_thinking_disabled` / `reinit_providers` changes.
pub struct LocalOpenAiProvider {
    meta: &'static ProviderMeta,
    /// Shared reqwest HTTP client (Arc-backed, cheap to clone per call).
    http: Client,
    /// Static base_url (with `/v1` suffix) used when no RemoteEndpoint is configured.
    static_base_url: String,
    /// Retry policy applied to per-call [`OpenAiCompatibleClient`] instances.
    policy: RetryConfig,
    /// Destination-tagged resolved-URL cache, shared with every [`BoundAiProvider`].
    url_cache: Arc<UrlCache>,
    /// Unified routing state: endpoint, bearer credential, and thinking toggle.
    /// Guard is never held across `.await`.
    route: RwLock<AiRoute>,
}

impl std::fmt::Debug for LocalOpenAiProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let route = self.route.read().unwrap_or_else(|e| e.into_inner()).clone();
        f.debug_struct("LocalOpenAiProvider")
            .field("provider", &self.meta.id)
            .field("static_base_url", &self.static_base_url)
            .field("route", &route)
            .finish()
    }
}

impl LocalOpenAiProvider {
    /// Create a new provider.
    ///
    /// `host` defaults to [`ProviderMeta::default_base`] when `None`.
    /// `bearer` is an optional bearer token for auth-proxied remote connections.
    /// `policy` controls retry behavior for inner HTTP calls.
    ///
    /// **`allow_public` is captured at construction, not stored.** If the user
    /// changes `allow_public_endpoint` in settings, the provider keeps using
    /// the policy it was built with until `reinit_providers` reconstructs it.
    /// The frontend must call `reinit_providers` after changing that setting.
    pub fn new(
        meta: &'static ProviderMeta,
        host: Option<&str>,
        allow_public: bool,
        bearer: Option<String>,
        policy: RetryConfig,
    ) -> AppResult<Self> {
        Self::new_with_endpoint(meta, host, allow_public, bearer, policy, None)
    }

    /// Create a new provider with a `RemoteEndpoint` pre-configured.
    ///
    /// Equivalent to `new` followed by `set_endpoint(ep)`, but usable in
    /// synchronous initialization code (no running async runtime required).
    /// Static `host` is kept as the fallback when `ep` is `None`.
    pub fn new_with_endpoint(
        meta: &'static ProviderMeta,
        host: Option<&str>,
        allow_public: bool,
        bearer: Option<String>,
        policy: RetryConfig,
        ep: Option<RemoteEndpoint>,
    ) -> AppResult<Self> {
        let base = host.unwrap_or(meta.default_base);
        medical_core::endpoint_policy::validate_url(base, allow_public)
            .map_err(|e| AppError::invalid_endpoint_for(e, meta.err_field))?;
        // Same policy set_endpoint enforces: an endpoint supplied at
        // construction must not smuggle a public host past validation.
        if let Some(ref e) = ep {
            medical_core::endpoint_policy::validate_endpoint_pair(
                e.lan.as_deref(),
                e.tailscale.as_deref(),
                allow_public,
            )
            .map_err(|err| AppError::invalid_endpoint_for(err, meta.err_field))?;
        }
        let base_url = format!("{base}/v1");
        let http = build_http_client(meta.display)?;
        let route_http = match ep.as_ref().and_then(|e| e.tls_fingerprint.as_deref()) {
            Some(fp) => build_pinned_http_client(meta.display, fp)?,
            None => http.clone(),
        };
        let effective_bearer = bearer.or_else(|| ep.as_ref().and_then(|e| e.bearer.clone()));
        Ok(Self {
            meta,
            http,
            static_base_url: base_url,
            policy,
            url_cache: Arc::new(UrlCache::default()),
            route: RwLock::new(AiRoute {
                endpoint: ep,
                bearer: effective_bearer,
                thinking_disabled: false,
                http: route_http,
            }),
        })
    }

    /// Toggle the reasoning/"thinking" phase off for this provider.
    ///
    /// Called from `init_ai_providers` with the user's
    /// `{provider}_disable_thinking` setting; the frontend must call
    /// `reinit_providers` after changing that setting for it to take effect.
    /// Independent of this toggle, any request carrying
    /// `reasoning_effort: "none"` opts itself out.
    pub fn set_thinking_disabled(&self, disabled: bool) {
        let mut route = self.route.write().unwrap_or_else(|e| e.into_inner());
        route.thinking_disabled = disabled;
    }

    /// Snapshot this provider's CURRENT routing into a [`BoundAiProvider`].
    ///
    /// Requests through the returned view go to that destination, with that
    /// credential and thinking-control setting, for as long as the view lives —
    /// immune to any subsequent [`Self::set_endpoint`] or
    /// [`Self::set_thinking_disabled`] on this provider.
    pub async fn bound(&self) -> BoundAiProvider {
        let route = self.route.read().unwrap_or_else(|e| e.into_inner()).clone();
        BoundAiProvider {
            meta: self.meta,
            http: route.http.clone(),
            static_base_url: self.static_base_url.clone(),
            policy: self.policy.clone(),
            url_cache: Arc::clone(&self.url_cache),
            route,
        }
    }

    /// Read a snapshot of the current [`AiRoute`].
    ///
    /// For checked dispatches where preflight and the completion must observe
    /// the exact same route, prefer [`Self::bound`].
    pub async fn route_snapshot(&self) -> AiRoute {
        self.route.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Read a snapshot of the current [`RemoteEndpoint`], if configured.
    pub async fn target_endpoint(&self) -> Option<RemoteEndpoint> {
        self.route
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .endpoint
            .clone()
    }

    #[cfg(test)]
    fn apply_thinking_control(&self, request: &mut CompletionRequest) -> bool {
        let disabled = self
            .route
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .thinking_disabled;
        apply_thinking_control_for(self.meta.thinking, disabled, request)
    }

    /// Override the remote endpoint used for LAN/Tailscale resolution.
    /// Atomically replaces the endpoint and bearer inside [`AiRoute`]
    /// (preserving `thinking_disabled`) and invalidates the destination-tagged
    /// URL cache so subsequent requests authenticate with the current token.
    /// Without bearer propagation, an in-session Unpair → Pair leaves stale
    /// credentials baked in — a 401 source if the office admin revoked the
    /// previous client entry before re-pairing.
    pub async fn set_endpoint(
        &self,
        ep: Option<RemoteEndpoint>,
        allow_public: bool,
    ) -> AppResult<()> {
        if let Some(ref e) = ep {
            medical_core::endpoint_policy::validate_endpoint_pair(
                e.lan.as_deref(),
                e.tailscale.as_deref(),
                allow_public,
            )
            .map_err(|err| AppError::invalid_endpoint_for(err, self.meta.err_field))?;
        }
        let new_http = match ep.as_ref().and_then(|e| e.tls_fingerprint.as_deref()) {
            Some(fp) => build_pinned_http_client(self.meta.display, fp)?,
            None => self.http.clone(),
        };
        let new_bearer = ep.as_ref().and_then(|e| e.bearer.clone());
        {
            let mut route = self.route.write().unwrap_or_else(|e| e.into_inner());
            route.endpoint = ep;
            route.bearer = new_bearer;
            route.http = new_http;
        }
        self.url_cache.clear().await;
        Ok(())
    }

    /// Resolve the current base URL (with the `/v1` suffix) for the current
    /// routing snapshot.
    #[cfg(test)]
    pub(crate) async fn current_base_url(&self) -> AppResult<String> {
        self.bound().await.resolve_base_url().await
    }
}

/// A [`LocalOpenAiProvider`] (or typed wrapper) frozen to ONE [`AiRoute`] —
/// endpoint, bearer, and thinking-control toggle — for the life of a checked
/// dispatch.
///
/// The parent provider stays live: settings, pairing, and Office Sharing can
/// rewire it at any time, and none of that reaches this view. Preflight and
/// the subsequent completion/OCR request both go through this bound view and
/// share the parent's destination-tagged URL cache, so binding costs no extra
/// probe and never leaks stale URLs across route changes.
#[derive(Clone)]
pub struct BoundAiProvider {
    meta: &'static ProviderMeta,
    http: Client,
    static_base_url: String,
    policy: RetryConfig,
    url_cache: Arc<UrlCache>,
    route: AiRoute,
}

impl std::fmt::Debug for BoundAiProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BoundAiProvider")
            .field("provider", &self.meta.id)
            .field("static_base_url", &self.static_base_url)
            .field("route", &self.route)
            .finish()
    }
}

impl BoundAiProvider {
    /// Human-readable provider display name (`"Ollama"`, `"LM Studio"`, `"oMLX"`).
    pub fn display_name(&self) -> &'static str {
        self.meta.display
    }

    /// Typed provider identifier, if this provider maps to a known [`AiProviderId`].
    pub fn provider_id(&self) -> Option<AiProviderId> {
        AiProviderId::from_wire(self.meta.id)
    }

    /// Default HTTP preflight probe path for this provider (`"/api/tags"` for
    /// Ollama, `"/v1/models"` for LM Studio and oMLX).
    pub fn probe_path(&self) -> &'static str {
        match self.meta.id {
            "ollama" => "/api/tags",
            _ => "/v1/models",
        }
    }

    /// The frozen [`AiRoute`] snapshot held by this bound view.
    pub fn route_snapshot(&self) -> &AiRoute {
        &self.route
    }

    /// The frozen [`RemoteEndpoint`], if this bound view targets a LAN/Tailscale
    /// endpoint.
    pub fn target_endpoint(&self) -> Option<&RemoteEndpoint> {
        self.route.endpoint.as_ref()
    }

    /// Borrow the frozen bearer credential for outbound preflight/HTTP
    /// authorization. Never log this value.
    pub fn bearer(&self) -> Option<&str> {
        self.route.bearer()
    }

    /// Whether this bound view carries a bearer credential.
    pub fn has_bearer(&self) -> bool {
        self.route.has_bearer()
    }

    /// Whether thinking suppression is enabled on this bound view.
    pub fn thinking_disabled(&self) -> bool {
        self.route.thinking_disabled
    }

    /// Fallback static base URL (with `/v1` suffix) used when no
    /// [`RemoteEndpoint`] is set.
    pub fn static_base_url(&self) -> &str {
        &self.static_base_url
    }

    /// Fallback static origin URL (without trailing `/v1`), suitable for
    /// preflight probes.
    pub fn static_origin_url(&self) -> &str {
        self.static_base_url
            .strip_suffix("/v1")
            .unwrap_or(&self.static_base_url)
    }

    /// Resolve the base URL (with `/v1` suffix) for this bound route using the
    /// shared destination-tagged URL cache.
    pub async fn resolve_base_url(&self) -> AppResult<String> {
        self.url_cache
            .resolve(
                &self.route.endpoint,
                &self.static_base_url,
                self.meta.display,
            )
            .await
    }

    /// Resolve the origin URL (without trailing `/v1`) for this bound route,
    /// suitable for bound-target preflight probes.
    pub async fn resolve_origin_url(&self) -> AppResult<String> {
        let v1 = self.resolve_base_url().await?;
        Ok(v1.strip_suffix("/v1").unwrap_or(&v1).to_string())
    }

    /// Construct a lightweight per-call [`OpenAiCompatibleClient`] from the
    /// shared `reqwest::Client`, resolved URL, and frozen bearer. No mutex is
    /// held across the HTTP call.
    async fn client_for_call(&self) -> AppResult<OpenAiCompatibleClient> {
        let url = self.resolve_base_url().await?;
        Ok(OpenAiCompatibleClient::new_with_bearer_and_name(
            self.http.clone(),
            url,
            self.policy.clone(),
            self.route.bearer.clone(),
            self.meta.display,
        ))
    }

    fn apply_thinking_control(&self, request: &mut CompletionRequest) -> bool {
        apply_thinking_control_for(self.meta.thinking, self.route.thinking_disabled, request)
    }

    async fn invalidate_on_offline<T>(
        &self,
        resolved_url: &str,
        result: AppResult<T>,
    ) -> AppResult<T> {
        if matches!(result, Err(AppError::EndpointOffline { .. })) {
            self.url_cache.invalidate_url(resolved_url).await;
        }
        result
    }
}

/// Shared reqwest builder for every local provider.
///
/// Redirects are explicitly disabled (`Policy::none()`) so a spoofed or
/// compromised local inference server returning 307/308 cannot replay
/// PHI-bearing POST prompts/OCR payloads or bearer tokens off-network.
fn build_http_client(display: &str) -> AppResult<Client> {
    Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .pool_max_idle_per_host(5)
        .connect_timeout(std::time::Duration::from_secs(10))
        // Generous budget: reasoning ("thinking") models can spend many minutes
        // generating before producing output. Timeouts are NOT retried
        // (http_client::classify_error), so this is the single wall-clock
        // ceiling per attempt. `read_timeout` matches this ceiling so streamed
        // requests (which raise total timeout to 1h) still cannot hang forever
        // on a blackholed socket without breaking long non-streaming calls.
        .timeout(std::time::Duration::from_secs(900))
        .read_timeout(std::time::Duration::from_secs(900))
        .build()
        .map_err(|e| AppError::ai_provider(format!("Failed to build {display} HTTP client: {e}")))
}

fn build_pinned_http_client(display: &str, tls_fingerprint: &str) -> AppResult<Client> {
    let tls_cfg = medical_core::tls_pin::build_pinned_client_config(tls_fingerprint)
        .map_err(|e| AppError::ai_provider(format!("Invalid TLS pin for {display}: {e}")))?;
    Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .pool_max_idle_per_host(5)
        .connect_timeout(std::time::Duration::from_secs(10))
        .timeout(std::time::Duration::from_secs(900))
        .read_timeout(std::time::Duration::from_secs(900))
        .tls_backend_preconfigured(tls_cfg)
        .build()
        .map_err(|e| {
            AppError::ai_provider(format!("Failed to build pinned {display} HTTP client: {e}"))
        })
}

#[async_trait]
impl AiProvider for BoundAiProvider {
    fn name(&self) -> &str {
        self.meta.id
    }

    async fn available_models(&self) -> AppResult<Vec<ModelInfo>> {
        let client = self.client_for_call().await?;
        let resolved_url = client.base_url.clone();
        // Errors propagate instead of substituting a placeholder list:
        // callers (Settings → Models, the pair flow) must be able to tell
        // "server unreachable" apart from a real list, and the offline
        // error already carries the endpoint URL so the UI can tell the
        // user exactly what isn't running.
        let ids = self
            .invalidate_on_offline(&resolved_url, client.list_models().await)
            .await?;
        let mut models: Vec<ModelInfo> = ids
            .into_iter()
            .map(|id| ModelInfo {
                name: id.clone(),
                id,
                provider: self.meta.id.into(),
            })
            .collect();
        if models.is_empty() {
            return Err(AppError::ai_provider(format!(
                "{} is reachable but returned no models at {}. Pull or download a model in the {} app, then refresh.",
                self.meta.display, client.base_url, self.meta.display
            )));
        }
        models.sort_by_key(|m| m.id.clone());
        Ok(models)
    }

    async fn complete(&self, mut request: CompletionRequest) -> AppResult<CompletionResponse> {
        let client = self.client_for_call().await?;
        let resolved_url = client.base_url.clone();
        let prefill_injected = self.apply_thinking_control(&mut request);
        let first = self
            .invalidate_on_offline(&resolved_url, client.complete(&request).await)
            .await;
        if prefill_injected {
            let should_retry_plain = match &first {
                Err(e) => is_prefill_rejection_error(e),
                Ok(resp) => resp.content.trim().is_empty() && resp.tool_calls.is_empty(),
            };
            if should_retry_plain {
                tracing::debug!(
                    provider = self.meta.id,
                    model = %request.model,
                    "Assistant prefill rejected or produced empty content; retrying once without prefill"
                );
                request.messages.pop();
                request.reasoning_effort = None;
                return self
                    .invalidate_on_offline(&resolved_url, client.complete(&request).await)
                    .await;
            }
        }
        first
    }

    async fn complete_stream(
        &self,
        mut request: CompletionRequest,
    ) -> AppResult<Box<dyn Stream<Item = AppResult<StreamChunk>> + Send + Unpin>> {
        let client = self.client_for_call().await?;
        let resolved_url = client.base_url.clone();
        let prefill_injected = self.apply_thinking_control(&mut request);
        let first = self
            .invalidate_on_offline(&resolved_url, client.complete_stream(&request).await)
            .await;
        let (pinned, still_prefilled) = match first {
            Err(ref e) if prefill_injected && is_prefill_rejection_error(e) => {
                tracing::debug!(
                    provider = self.meta.id,
                    model = %request.model,
                    "Assistant prefill rejected on stream; retrying once without prefill"
                );
                request.messages.pop();
                request.reasoning_effort = None;
                let stream = self
                    .invalidate_on_offline(&resolved_url, client.complete_stream(&request).await)
                    .await?;
                (stream, false)
            }
            other => (other?, prefill_injected),
        };
        if still_prefilled {
            // Mirror `complete` / `complete_with_tools`: if a non-thinking model
            // accepts HTTP 200 SSE with the injected `<think></think>` assistant
            // turn and immediately emits EOS with zero content, retry once
            // without the prefill turn inside this stream wrapper (preserving
            // immediate return so caller timeouts & cancellation stay active).
            let mut retry_request = request;
            retry_request.messages.pop();
            retry_request.reasoning_effort = None;
            return Ok(Box::new(PrefillRetryStream::new(
                pinned,
                self.clone(),
                resolved_url,
                retry_request,
            )));
        }
        Ok(Box::new(pinned))
    }

    async fn complete_with_tools(
        &self,
        mut request: CompletionRequest,
        tools: Vec<ToolDef>,
    ) -> AppResult<ToolCompletionResponse> {
        let client = self.client_for_call().await?;
        let resolved_url = client.base_url.clone();
        // Same thinking control as complete/complete_stream — the agent
        // orchestrator's tool loop goes through this method, and a thinking
        // model would burn minutes of reasoning on every iteration.
        let prefill_injected = self.apply_thinking_control(&mut request);
        let first = self
            .invalidate_on_offline(
                &resolved_url,
                client.complete_with_tools(&request, tools.clone()).await,
            )
            .await;
        if prefill_injected {
            let should_retry_plain = match &first {
                Err(e) => is_prefill_rejection_error(e),
                Ok(resp) => {
                    resp.content.as_deref().unwrap_or("").trim().is_empty()
                        && resp.tool_calls.is_empty()
                }
            };
            if should_retry_plain {
                tracing::debug!(
                    provider = self.meta.id,
                    model = %request.model,
                    "Assistant prefill rejected or produced empty tool-call response; retrying once without prefill"
                );
                request.messages.pop();
                request.reasoning_effort = None;
                return self
                    .invalidate_on_offline(
                        &resolved_url,
                        client.complete_with_tools(&request, tools).await,
                    )
                    .await;
            }
        }
        first
    }
}

type BoxedChunkStream = Pin<Box<dyn Stream<Item = AppResult<StreamChunk>> + Send>>;
type RetryStreamFuture = Pin<Box<dyn Future<Output = AppResult<BoxedChunkStream>> + Send>>;

/// Maximum number of leading non-meaningful chunks [`PrefillRetryStream`]
/// buffers while waiting to see whether an assistant-prefilled stream ends
/// immediately with zero content. Once exceeded, the stream transitions to
/// `Passthrough` so degenerate whitespace streams cannot grow RAM unboundedly
/// or starve consumer idle timeouts.
const PREFILL_RETRY_MAX_BUFFERED_CHUNKS: usize = 64;

/// Maximum aggregate bytes of leading whitespace/metadata deltas buffered by
/// [`PrefillRetryStream`] before transitioning to `Passthrough`.
const PREFILL_RETRY_MAX_BUFFERED_BYTES: usize = 4 * 1024;

/// Stream wrapper for [`ThinkingControl::AssistantPrefill`] streaming calls:
/// buffers only leading metadata/whitespace chunks (bounded by
/// [`PREFILL_RETRY_MAX_BUFFERED_CHUNKS`] / [`PREFILL_RETRY_MAX_BUFFERED_BYTES`])
/// until the first meaningful delta arrives; if the prefilled stream finishes
/// with zero content, reasoning, or tool calls (immediate EOS from a
/// non-thinking model), it discards the empty prefill response and transparently
/// retries once without the trailing assistant prefill message.
struct PrefillRetryStream {
    state: PrefillRetryState,
    buffered: VecDeque<AppResult<StreamChunk>>,
    buffered_bytes: usize,
}

struct PrefillRetryContext {
    bound: BoundAiProvider,
    resolved_url: String,
    retry_request: CompletionRequest,
}

enum PrefillRetryState {
    Inspecting {
        first: BoxedChunkStream,
        retry: Option<Box<PrefillRetryContext>>,
    },
    Retrying {
        fut: RetryStreamFuture,
    },
    Passthrough(BoxedChunkStream),
    Done,
}

impl PrefillRetryStream {
    fn new(
        first: BoxedChunkStream,
        bound: BoundAiProvider,
        resolved_url: String,
        retry_request: CompletionRequest,
    ) -> Self {
        Self {
            state: PrefillRetryState::Inspecting {
                first,
                retry: Some(Box::new(PrefillRetryContext {
                    bound,
                    resolved_url,
                    retry_request,
                })),
            },
            buffered: VecDeque::new(),
            buffered_bytes: 0,
        }
    }

    fn is_meaningful_chunk(chunk: &StreamChunk) -> bool {
        match chunk {
            StreamChunk::Delta { text } => !text.trim().is_empty(),
            StreamChunk::ReasoningDelta { len } => *len > 0,
            StreamChunk::ToolCallDelta { .. } => true,
            StreamChunk::FinishReason { .. }
            | StreamChunk::ResetContent
            | StreamChunk::Usage(_)
            | StreamChunk::Done => false,
        }
    }

    fn chunk_buffered_bytes(chunk: &StreamChunk) -> usize {
        match chunk {
            StreamChunk::Delta { text } => text.len(),
            StreamChunk::FinishReason { reason } => reason.len(),
            _ => 0,
        }
    }

    fn transition_inspecting_to_passthrough(&mut self) {
        let prev = std::mem::replace(&mut self.state, PrefillRetryState::Done);
        if let PrefillRetryState::Inspecting { first, .. } = prev {
            self.state = PrefillRetryState::Passthrough(first);
        }
    }
}

impl Stream for PrefillRetryStream {
    type Item = AppResult<StreamChunk>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        loop {
            if let PrefillRetryState::Passthrough(_) | PrefillRetryState::Done = this.state
                && let Some(item) = this.buffered.pop_front()
            {
                return Poll::Ready(Some(item));
            }

            match &mut this.state {
                PrefillRetryState::Inspecting { first, retry } => {
                    match first.as_mut().poll_next(cx) {
                        Poll::Pending => return Poll::Pending,
                        Poll::Ready(Some(Ok(StreamChunk::Done))) | Poll::Ready(None) => {
                            // Prefilled stream ended with zero meaningful content:
                            // discard empty-response metadata and retry once plain.
                            this.buffered.clear();
                            this.buffered_bytes = 0;
                            let ctx = retry.take().expect("retry context consumed once");
                            let PrefillRetryContext {
                                bound,
                                resolved_url,
                                retry_request: req,
                            } = *ctx;
                            tracing::debug!(
                                provider = bound.meta.id,
                                model = %req.model,
                                "Assistant prefill produced empty stream; retrying once without prefill"
                            );
                            let fut: RetryStreamFuture = Box::pin(async move {
                                let client = OpenAiCompatibleClient::new_with_bearer_and_name(
                                    bound.http.clone(),
                                    resolved_url.clone(),
                                    bound.policy.clone(),
                                    bound.route.bearer.clone(),
                                    bound.meta.display,
                                );
                                bound
                                    .invalidate_on_offline(
                                        &resolved_url,
                                        client.complete_stream(&req).await,
                                    )
                                    .await
                            });
                            this.state = PrefillRetryState::Retrying { fut };
                        }
                        Poll::Ready(Some(Ok(chunk))) if !Self::is_meaningful_chunk(&chunk) => {
                            this.buffered_bytes = this
                                .buffered_bytes
                                .saturating_add(Self::chunk_buffered_bytes(&chunk));
                            this.buffered.push_back(Ok(chunk));
                            if this.buffered.len() >= PREFILL_RETRY_MAX_BUFFERED_CHUNKS
                                || this.buffered_bytes >= PREFILL_RETRY_MAX_BUFFERED_BYTES
                            {
                                this.transition_inspecting_to_passthrough();
                            }
                        }
                        Poll::Ready(Some(item)) => {
                            // First meaningful chunk (or stream error) arrived:
                            // flush any buffered leading items and pass through.
                            this.buffered.push_back(item);
                            this.transition_inspecting_to_passthrough();
                        }
                    }
                }
                PrefillRetryState::Retrying { fut } => match fut.as_mut().poll(cx) {
                    Poll::Pending => return Poll::Pending,
                    Poll::Ready(Ok(stream)) => {
                        this.state = PrefillRetryState::Passthrough(stream);
                    }
                    Poll::Ready(Err(e)) => {
                        this.state = PrefillRetryState::Done;
                        return Poll::Ready(Some(Err(e)));
                    }
                },
                PrefillRetryState::Passthrough(stream) => match stream.as_mut().poll_next(cx) {
                    Poll::Pending => return Poll::Pending,
                    Poll::Ready(Some(item)) => return Poll::Ready(Some(item)),
                    Poll::Ready(None) => {
                        this.state = PrefillRetryState::Done;
                        return Poll::Ready(None);
                    }
                },
                PrefillRetryState::Done => return Poll::Ready(None),
            }
        }
    }
}

#[async_trait]
impl AiProvider for LocalOpenAiProvider {
    fn name(&self) -> &str {
        self.meta.id
    }

    async fn available_models(&self) -> AppResult<Vec<ModelInfo>> {
        self.bound().await.available_models().await
    }

    async fn complete(&self, request: CompletionRequest) -> AppResult<CompletionResponse> {
        self.bound().await.complete(request).await
    }

    async fn complete_stream(
        &self,
        request: CompletionRequest,
    ) -> AppResult<Box<dyn Stream<Item = AppResult<StreamChunk>> + Send + Unpin>> {
        self.bound().await.complete_stream(request).await
    }

    async fn complete_with_tools(
        &self,
        request: CompletionRequest,
        tools: Vec<ToolDef>,
    ) -> AppResult<ToolCompletionResponse> {
        self.bound().await.complete_with_tools(request, tools).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lmstudio;
    use crate::ollama;

    fn all_metas() -> [&'static ProviderMeta; 3] {
        [&ollama::META, &lmstudio::META, &crate::omlx::META]
    }

    #[test]
    fn creates_with_default_host() {
        for m in all_metas() {
            let p = LocalOpenAiProvider::new(m, None, false, None, RetryConfig::default())
                .unwrap_or_else(|e| panic!("build default {}: {e}", m.id));
            assert_eq!(p.static_base_url, format!("{}/v1", m.default_base));
        }
    }

    /// Regression: `new_with_endpoint` used to skip the lan/tailscale
    /// validation `set_endpoint` enforces, letting a public host bypass
    /// the local-only policy at construction time.
    #[test]
    fn new_with_endpoint_rejects_public_ep_host() {
        for m in all_metas() {
            let ep = RemoteEndpoint {
                lan: Some("api.openai.com".into()),
                tailscale: None,
                port: 9999,
                bearer: None,
                tls_fingerprint: None,
            };
            let err = LocalOpenAiProvider::new_with_endpoint(
                m,
                None,
                false,
                None,
                RetryConfig::default(),
                Some(ep),
            );
            assert!(err.is_err(), "public ep.lan must be rejected");

            let ep = RemoteEndpoint {
                lan: Some("192.168.1.10".into()),
                tailscale: Some("8.8.8.8".into()),
                port: 9999,
                bearer: None,
                tls_fingerprint: None,
            };
            let err = LocalOpenAiProvider::new_with_endpoint(
                m,
                None,
                false,
                None,
                RetryConfig::default(),
                Some(ep),
            );
            assert!(err.is_err(), "public ep.tailscale must be rejected");

            let ep = RemoteEndpoint {
                lan: Some("192.168.1.10".into()),
                tailscale: Some("mac.tail161478.ts.net".into()),
                port: 9999,
                bearer: None,
                tls_fingerprint: None,
            };
            assert!(
                LocalOpenAiProvider::new_with_endpoint(
                    m,
                    None,
                    false,
                    None,
                    RetryConfig::default(),
                    Some(ep)
                )
                .is_ok(),
                "local ep hosts must be accepted"
            );
        }
    }

    #[test]
    fn creates_with_custom_host() {
        for m in all_metas() {
            let p = LocalOpenAiProvider::new(
                m,
                Some("http://192.168.1.10:9999"),
                false,
                None,
                RetryConfig::default(),
            )
            .unwrap_or_else(|e| panic!("build custom {}: {e}", m.id));
            assert_eq!(p.static_base_url, "http://192.168.1.10:9999/v1");
        }
    }

    #[test]
    fn stores_bearer_token() {
        for m in all_metas() {
            let _p = LocalOpenAiProvider::new(
                m,
                None,
                false,
                Some("tok_test".into()),
                RetryConfig::default(),
            )
            .unwrap_or_else(|e| panic!("build with bearer {}: {e}", m.id));
            // Bearer is stored on the inner client (exercised via the
            // auth-header paths in openai_compat tests).
        }
    }

    #[tokio::test]
    async fn set_endpoint_clears_cache() {
        let p = LocalOpenAiProvider::new(&ollama::META, None, false, None, RetryConfig::default())
            .expect("build");
        // Seed the cache manually.
        *p.url_cache.slot.lock().await = Some((
            Destination {
                lan: Some("127.0.0.1".into()),
                tailscale: None,
                port: 9999,
                tls_fingerprint: None,
            },
            ResolvedCache {
                url: "http://stale:9999/v1".to_string(),
                resolved_at: std::time::Instant::now(),
            },
        ));
        // Setting a new endpoint must clear the cache.
        p.set_endpoint(None, false).await.expect("clear endpoint");
        assert!(p.url_cache.slot.lock().await.is_none());
    }

    #[tokio::test]
    async fn current_base_url_returns_static_when_no_endpoint() {
        for m in all_metas() {
            let p = LocalOpenAiProvider::new(
                m,
                Some("http://192.168.1.42:9999"),
                false,
                None,
                RetryConfig::default(),
            )
            .expect("build");
            let url = p.current_base_url().await.expect("url");
            assert_eq!(url, "http://192.168.1.42:9999/v1");
        }
    }

    #[tokio::test]
    async fn current_base_url_caches_for_30s() {
        use tokio::net::TcpListener;

        // Bind a port so the resolver can connect.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();

        let p =
            LocalOpenAiProvider::new(&lmstudio::META, None, false, None, RetryConfig::default())
                .expect("build");
        p.set_endpoint(
            Some(RemoteEndpoint {
                lan: Some("127.0.0.1".to_string()),
                tailscale: None,
                port,
                bearer: None,
                tls_fingerprint: None,
            }),
            false,
        )
        .await
        .expect("set endpoint");

        // First call: listener up — should resolve.
        let url1 = p.current_base_url().await.expect("first resolve");
        assert!(url1.contains(&port.to_string()));

        // Drop the listener so the port is closed.
        drop(listener);

        // Second call immediately after: cache should still return the URL.
        let url2 = p.current_base_url().await.expect("cached resolve");
        assert_eq!(
            url1, url2,
            "cache should return same URL without re-probing"
        );
    }

    #[test]
    fn new_blocks_public_endpoint_by_default() {
        for m in all_metas() {
            let result = LocalOpenAiProvider::new(
                m,
                Some("http://api.openai.com/v1"),
                /* allow_public */ false,
                None,
                RetryConfig::default(),
            );
            assert!(
                matches!(result, Err(medical_core::error::AppError::InvalidEndpoint { field, .. }) if field == m.err_field),
                "{} must reject public hosts with its own field",
                m.id
            );
        }
    }

    #[test]
    fn new_accepts_public_endpoint_when_allow_public() {
        for m in all_metas() {
            let result = LocalOpenAiProvider::new(
                m,
                Some("http://api.openai.com/v1"),
                /* allow_public */ true,
                None,
                RetryConfig::default(),
            );
            assert!(result.is_ok(), "expected Ok for {}", m.id);
        }
    }

    #[test]
    fn new_accepts_local_endpoints_with_default_allow_public() {
        for m in all_metas() {
            for host in [
                None,
                Some("http://localhost:9999"),
                Some("http://192.168.1.42:9999"),
                Some("http://100.64.0.1:9999"),
                Some("http://clinic.local:9999"),
            ] {
                let r = LocalOpenAiProvider::new(
                    m,
                    host,
                    /* allow_public */ false,
                    None,
                    RetryConfig::default(),
                );
                assert!(r.is_ok(), "expected Ok for {} and {host:?}", m.id);
            }
        }
    }

    #[tokio::test]
    async fn set_endpoint_rejects_public_lan_address() {
        for m in all_metas() {
            let p = LocalOpenAiProvider::new(m, None, false, None, RetryConfig::default())
                .expect("build");
            let bad = RemoteEndpoint {
                lan: Some("api.openai.com".into()),
                tailscale: None,
                port: 9999,
                bearer: None,
                tls_fingerprint: None,
            };
            let r = p.set_endpoint(Some(bad), false).await;
            assert!(
                matches!(
                    r,
                    Err(medical_core::error::AppError::InvalidEndpoint { .. })
                ),
                "{} must reject public lan",
                m.id
            );
        }
    }

    #[tokio::test]
    async fn set_endpoint_accepts_lan_and_tailscale_addresses() {
        for m in all_metas() {
            let p = LocalOpenAiProvider::new(m, None, false, None, RetryConfig::default())
                .expect("build");
            let good = RemoteEndpoint {
                lan: Some("192.168.1.42".into()),
                tailscale: Some("100.64.0.1".into()),
                port: 9999,
                bearer: None,
                tls_fingerprint: None,
            };
            assert!(p.set_endpoint(Some(good), false).await.is_ok());
        }
    }

    #[test]
    fn thinking_control_leaves_request_alone_when_not_disabled() {
        for m in all_metas() {
            let p = LocalOpenAiProvider::new(m, None, false, None, RetryConfig::default())
                .expect("build");
            let mut req = offline_tests::minimal_request("test-model");
            p.apply_thinking_control(&mut req);
            assert_eq!(
                req.messages.len(),
                1,
                "no prefill must be injected when thinking is enabled"
            );
            assert_eq!(
                req.reasoning_effort, None,
                "default provider must not touch reasoning_effort"
            );
        }
    }

    #[test]
    fn effort_strategy_forces_reasoning_effort_off_when_disabled() {
        let p = LocalOpenAiProvider::new(&ollama::META, None, false, None, RetryConfig::default())
            .expect("build");
        p.set_thinking_disabled(true);
        let mut req = offline_tests::minimal_request("qwen3.8:27b");
        p.apply_thinking_control(&mut req);
        assert_eq!(req.reasoning_effort.as_deref(), Some("none"));
        assert_eq!(
            req.messages.len(),
            1,
            "effort strategy must not add messages"
        );
    }

    #[test]
    fn prefill_strategy_appends_prefill_as_last_message_when_disabled() {
        let p =
            LocalOpenAiProvider::new(&lmstudio::META, None, false, None, RetryConfig::default())
                .expect("build");
        p.set_thinking_disabled(true);
        let mut req = offline_tests::minimal_request("qwen3.8-27b");
        p.apply_thinking_control(&mut req);
        assert_eq!(req.messages.len(), 2);
        let prefill = req.messages.last().expect("prefill present");
        assert!(matches!(prefill.role, Role::Assistant));
        match &prefill.content {
            MessageContent::Text(text) => {
                assert_eq!(text, "<think>\n\n</think>\n\n");
                assert!(text.contains("</think>"), "think block must be closed");
            }
            other => panic!("prefill must be plain text, got {other:?}"),
        }
    }

    /// Regression (request-level opt-out): a request carrying
    /// `reasoning_effort: "none"` must fire the prefill strategy even with
    /// the provider toggle OFF — LM Studio/oMLX drop the parameter itself,
    /// so without the prefill the opt-out is a no-op on those servers and
    /// thinking models burn a CoT preamble on trivial calls (translate).
    #[test]
    fn request_level_opt_out_fires_prefill_without_provider_toggle() {
        let p =
            LocalOpenAiProvider::new(&lmstudio::META, None, false, None, RetryConfig::default())
                .expect("build");
        let mut req = offline_tests::minimal_request("qwen3.8-27b");
        req.reasoning_effort = Some(REASONING_EFFORT_DISABLE.into());
        p.apply_thinking_control(&mut req);
        assert_eq!(
            req.messages.len(),
            2,
            "the request's own opt-out must append the prefill"
        );
        let prefill = req.messages.last().expect("prefill present");
        assert!(matches!(prefill.role, Role::Assistant));
        assert_eq!(
            req.reasoning_effort, None,
            "AssistantPrefill must clear reasoning_effort so strict servers do not 400"
        );
    }

    #[test]
    fn prefill_strategy_skips_when_last_message_is_already_assistant() {
        let p =
            LocalOpenAiProvider::new(&lmstudio::META, None, false, None, RetryConfig::default())
                .expect("build");
        p.set_thinking_disabled(true);
        let mut req = offline_tests::minimal_request("gemma-3-4b");
        req.messages.push(Message {
            role: Role::Assistant,
            content: MessageContent::Text("existing".into()),
            tool_calls: vec![],
        });
        req.reasoning_effort = Some(REASONING_EFFORT_DISABLE.into());
        assert!(!p.apply_thinking_control(&mut req));
        assert_eq!(req.messages.len(), 2, "must not duplicate assistant turn");
        assert_eq!(req.reasoning_effort, None);
    }

    #[tokio::test]
    async fn prefill_strategy_retries_without_prefill_on_400_and_empty_content() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

        // Case 1: strict chat template rejects trailing assistant message with 400.
        let server = MockServer::start().await;
        struct RejectPrefill;
        impl Respond for RejectPrefill {
            fn respond(&self, req: &Request) -> ResponseTemplate {
                let body: serde_json::Value = serde_json::from_slice(&req.body).unwrap();
                let msgs = body["messages"].as_array().unwrap();
                if msgs.last().and_then(|m| m["role"].as_str()) == Some("assistant") {
                    ResponseTemplate::new(400).set_body_json(serde_json::json!({
                        "error": { "type": "invalid_request_error", "code": "template_error" }
                    }))
                } else {
                    assert!(
                        body.get("reasoning_effort").is_none(),
                        "fallback request must not send reasoning_effort"
                    );
                    ResponseTemplate::new(200).set_body_json(serde_json::json!({
                        "model": "llama-3.2-3b",
                        "choices": [{"message": {"content": "Hola"}, "finish_reason": "stop"}]
                    }))
                }
            }
        }
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(RejectPrefill)
            .mount(&server)
            .await;

        let policy = RetryConfig {
            max_retries: 0,
            ..RetryConfig::default()
        };
        let p = LocalOpenAiProvider::new(&lmstudio::META, Some(&server.uri()), false, None, policy)
            .expect("build");
        let mut req = offline_tests::minimal_request("llama-3.2-3b");
        req.reasoning_effort = Some(REASONING_EFFORT_DISABLE.into());
        let resp = p
            .complete(req)
            .await
            .expect("should recover by retrying without prefill");
        assert_eq!(resp.content, "Hola");
        assert_eq!(server.received_requests().await.unwrap().len(), 2);

        // Case 2: non-thinking model returns empty content after prefill.
        let server2 = MockServer::start().await;
        struct EmptyOnPrefill;
        impl Respond for EmptyOnPrefill {
            fn respond(&self, req: &Request) -> ResponseTemplate {
                let body: serde_json::Value = serde_json::from_slice(&req.body).unwrap();
                let msgs = body["messages"].as_array().unwrap();
                let content = if msgs.last().and_then(|m| m["role"].as_str()) == Some("assistant") {
                    ""
                } else {
                    "Bonjour"
                };
                ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "model": "gemma-3-4b",
                    "choices": [{"message": {"content": content}, "finish_reason": "stop"}]
                }))
            }
        }
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(EmptyOnPrefill)
            .mount(&server2)
            .await;

        let p2 = LocalOpenAiProvider::new(
            &crate::omlx::META,
            Some(&server2.uri()),
            false,
            None,
            RetryConfig {
                max_retries: 0,
                ..RetryConfig::default()
            },
        )
        .expect("build");
        let mut req2 = offline_tests::minimal_request("gemma-3-4b");
        req2.reasoning_effort = Some(REASONING_EFFORT_DISABLE.into());
        let resp2 = p2
            .complete(req2)
            .await
            .expect("should recover on empty prefill response");
        assert_eq!(resp2.content, "Bonjour");
        assert_eq!(server2.received_requests().await.unwrap().len(), 2);
    }

    #[tokio::test]
    async fn endpoint_offline_invalidates_cached_url_so_next_call_reprobes() {
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();

        let p = LocalOpenAiProvider::new(
            &ollama::META,
            None,
            false,
            None,
            RetryConfig {
                max_retries: 0,
                ..RetryConfig::default()
            },
        )
        .expect("build");
        p.set_endpoint(
            Some(RemoteEndpoint {
                lan: Some("127.0.0.1".into()),
                tailscale: None,
                port,
                bearer: None,
                tls_fingerprint: None,
            }),
            false,
        )
        .await
        .unwrap();

        // Warm the 30 s URL cache while the port is open.
        let cached_url = p.current_base_url().await.expect("initial resolve");
        assert!(cached_url.contains(&port.to_string()));
        assert!(p.url_cache.slot.lock().await.is_some());

        // Close the listener so the cached URL becomes dead.
        drop(listener);

        let err = p
            .complete(offline_tests::minimal_request("llama3:8b"))
            .await
            .expect_err("dead cached endpoint must fail with EndpointOffline");
        assert!(
            matches!(err, AppError::EndpointOffline { .. }),
            "expected EndpointOffline, got {err:?}"
        );
        // The dead URL must have been evicted immediately (not held for 30 s).
        assert!(
            p.url_cache.slot.lock().await.is_none(),
            "EndpointOffline must evict the cached dead URL"
        );
    }

    /// Regression (request-level opt-out): the same opt-out on the
    /// effort-strategy provider keeps the effort value (idempotent) and
    /// adds no messages.
    #[test]
    fn request_level_opt_out_keeps_effort_value_on_effort_strategy() {
        let p = LocalOpenAiProvider::new(&ollama::META, None, false, None, RetryConfig::default())
            .expect("build");
        let mut req = offline_tests::minimal_request("qwen3.8:27b");
        req.reasoning_effort = Some(REASONING_EFFORT_DISABLE.into());
        p.apply_thinking_control(&mut req);
        assert_eq!(req.reasoning_effort.as_deref(), Some("none"));
        assert_eq!(req.messages.len(), 1, "effort strategy adds no messages");
    }

    /// Only the exact disable value opts a request out — a caller asking
    /// for a REAL effort level ("low") must not get the prefill appended.
    #[test]
    fn non_disable_effort_values_do_not_trigger_thinking_control() {
        for m in all_metas() {
            let p = LocalOpenAiProvider::new(m, None, false, None, RetryConfig::default())
                .expect("build");
            let mut req = offline_tests::minimal_request("test-model");
            req.reasoning_effort = Some("low".into());
            p.apply_thinking_control(&mut req);
            assert_eq!(req.messages.len(), 1, "no prefill for non-disable effort");
            assert_eq!(req.reasoning_effort.as_deref(), Some("low"));
        }
    }

    /// End-to-end over HTTP: with thinking disabled, the effort-strategy
    /// provider's POST body must carry the disable effort value.
    #[tokio::test]
    async fn complete_wire_body_carries_reasoning_effort_off() {
        use wiremock::matchers::{body_partial_json, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .and(body_partial_json(serde_json::json!({
                "reasoning_effort": REASONING_EFFORT_DISABLE
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "model": "qwen3.8:27b",
                "choices": [{"message": {"content": "ok"}, "finish_reason": "stop"}]
            })))
            .expect(1)
            .mount(&server)
            .await;

        let policy = RetryConfig {
            max_retries: 0,
            ..RetryConfig::default()
        };
        let p = LocalOpenAiProvider::new(&ollama::META, Some(&server.uri()), false, None, policy)
            .expect("build");
        p.set_thinking_disabled(true);

        let resp = p
            .complete(offline_tests::minimal_request("qwen3.8:27b"))
            .await
            .expect("complete should succeed against mock");
        assert_eq!(resp.content, "ok");
        server.verify().await;
    }

    /// End-to-end over HTTP: the tool-calling path must carry the same
    /// thinking control as complete/complete_stream (regression — the agent
    /// orchestrator's tool loop used to bypass the disable).
    #[tokio::test]
    async fn complete_with_tools_wire_body_carries_reasoning_effort_off() {
        use medical_core::types::ToolDef;
        use wiremock::matchers::{body_partial_json, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .and(body_partial_json(serde_json::json!({
                "reasoning_effort": REASONING_EFFORT_DISABLE
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "model": "qwen3.8:27b",
                "choices": [{
                    "message": {"content": "ok", "tool_calls": []},
                    "finish_reason": "stop"
                }]
            })))
            .expect(1)
            .mount(&server)
            .await;

        let policy = RetryConfig {
            max_retries: 0,
            ..RetryConfig::default()
        };
        let p = LocalOpenAiProvider::new(&ollama::META, Some(&server.uri()), false, None, policy)
            .expect("build");
        p.set_thinking_disabled(true);

        let resp = p
            .complete_with_tools(
                offline_tests::minimal_request("qwen3.8:27b"),
                vec![ToolDef {
                    name: "lookup".into(),
                    description: "look something up".into(),
                    parameters: serde_json::json!({"type": "object", "properties": {}}),
                }],
            )
            .await
            .expect("complete_with_tools should succeed against mock");
        assert_eq!(resp.content.as_deref(), Some("ok"));
        server.verify().await;
    }

    /// End-to-end over HTTP: with thinking disabled, the prefill-strategy
    /// provider's POST body's last message must be the assistant prefill
    /// with the closed think block.
    #[tokio::test]
    async fn complete_wire_body_carries_think_prefill() {
        use wiremock::matchers::{body_partial_json, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .and(body_partial_json(serde_json::json!({
                "messages": [
                    {"role": "user", "content": "hi"},
                    {"role": "assistant", "content": "<think>\n\n</think>\n\n"}
                ]
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "model": "qwen3.8-27b",
                "choices": [{"message": {"content": "ok"}, "finish_reason": "stop"}]
            })))
            .expect(1)
            .mount(&server)
            .await;

        let policy = RetryConfig {
            max_retries: 0,
            ..RetryConfig::default()
        };
        let p = LocalOpenAiProvider::new(&lmstudio::META, Some(&server.uri()), false, None, policy)
            .expect("build");
        p.set_thinking_disabled(true);

        let resp = p
            .complete(offline_tests::minimal_request("qwen3.8-27b"))
            .await
            .expect("complete should succeed against mock");
        assert_eq!(resp.content, "ok");
        server.verify().await;
    }

    /// End-to-end over HTTP: the request-level opt-out (no provider toggle)
    /// must land the prefill on the wire for prefill-strategy servers —
    /// `reasoning_effort: "none"` alone is silently dropped by them.
    #[tokio::test]
    async fn complete_wire_body_carries_prefill_on_request_level_opt_out() {
        use wiremock::matchers::{body_partial_json, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .and(body_partial_json(serde_json::json!({
                "messages": [
                    {"role": "user", "content": "hi"},
                    {"role": "assistant", "content": "<think>\n\n</think>\n\n"}
                ]
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "model": "qwen3.8-27b",
                "choices": [{"message": {"content": "ok"}, "finish_reason": "stop"}]
            })))
            .expect(1)
            .mount(&server)
            .await;

        let policy = RetryConfig {
            max_retries: 0,
            ..RetryConfig::default()
        };
        let p = LocalOpenAiProvider::new(&lmstudio::META, Some(&server.uri()), false, None, policy)
            .expect("build");
        // NOTE: no set_thinking_disabled — the opt-out comes from the request.
        let mut req = offline_tests::minimal_request("qwen3.8-27b");
        req.reasoning_effort = Some(REASONING_EFFORT_DISABLE.into());

        let resp = p
            .complete(req)
            .await
            .expect("complete should succeed against mock");
        assert_eq!(resp.content, "ok");
        server.verify().await;
    }

    #[tokio::test]
    async fn debug_redacts_bearer_on_route_provider_and_bound_view() {
        let secret = "fs_secret_bearer_token_do_not_log_987654";
        let ep = RemoteEndpoint {
            lan: Some("192.168.1.42".into()),
            tailscale: None,
            port: 11435,
            bearer: Some(secret.into()),
            tls_fingerprint: None,
        };
        let p = LocalOpenAiProvider::new_with_endpoint(
            &ollama::META,
            None,
            false,
            Some(secret.into()),
            RetryConfig::default(),
            Some(ep),
        )
        .expect("build");

        let route = p.route_snapshot().await;
        let bound = p.bound().await;

        for formatted in [format!("{route:?}"), format!("{p:?}"), format!("{bound:?}")] {
            assert!(
                !formatted.contains(secret),
                "bearer leaked into Debug output: {formatted}"
            );
            assert!(
                formatted.contains("has_bearer: true"),
                "Debug output must report has_bearer: true: {formatted}"
            );
        }

        // Unauthenticated route reports has_bearer: false.
        let bare =
            LocalOpenAiProvider::new(&ollama::META, None, false, None, RetryConfig::default())
                .expect("build bare");
        let bare_dbg = format!("{:?}", bare.route_snapshot().await);
        assert!(bare_dbg.contains("has_bearer: false"), "{bare_dbg}");
    }

    #[tokio::test]
    async fn bound_provider_ignores_subsequent_endpoint_bearer_and_thinking_mutations() {
        use wiremock::matchers::{body_partial_json, header, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server_a = MockServer::start().await;
        let server_b = MockServer::start().await;

        // Server A expects the original bearer AND thinking_disabled = false
        // (no reasoning_effort: "none").
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .and(header("authorization", "Bearer tok_alpha"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "model": "qwen3:8b",
                "choices": [{"message": {"content": "from-a"}, "finish_reason": "stop"}]
            })))
            .expect(1)
            .mount(&server_a)
            .await;

        // Server B expects the rewired bearer AND thinking_disabled = true
        // (reasoning_effort: "none").
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .and(header("authorization", "Bearer tok_beta"))
            .and(body_partial_json(serde_json::json!({
                "reasoning_effort": REASONING_EFFORT_DISABLE
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "model": "qwen3:8b",
                "choices": [{"message": {"content": "from-b"}, "finish_reason": "stop"}]
            })))
            .expect(1)
            .mount(&server_b)
            .await;

        let policy = RetryConfig {
            max_retries: 0,
            ..RetryConfig::default()
        };
        let ep_a = RemoteEndpoint {
            lan: Some("127.0.0.1".into()),
            tailscale: None,
            port: server_a.address().port(),
            bearer: Some("tok_alpha".into()),
            tls_fingerprint: None,
        };
        let p = LocalOpenAiProvider::new_with_endpoint(
            &ollama::META,
            None,
            false,
            Some("tok_alpha".into()),
            policy,
            Some(ep_a),
        )
        .expect("build");

        // Snapshot A BEFORE mutating the live provider.
        let bound_a = p.bound().await;
        assert_eq!(bound_a.bearer(), Some("tok_alpha"));
        assert!(!bound_a.thinking_disabled());

        // Mutate the live provider to server B + new bearer + thinking disabled.
        let ep_b = RemoteEndpoint {
            lan: Some("127.0.0.1".into()),
            tailscale: None,
            port: server_b.address().port(),
            bearer: Some("tok_beta".into()),
            tls_fingerprint: None,
        };
        p.set_endpoint(Some(ep_b), false).await.expect("rewire");
        p.set_thinking_disabled(true);

        // Snapshot B observes the new routing.
        let bound_b = p.bound().await;
        assert_eq!(bound_b.bearer(), Some("tok_beta"));
        assert!(bound_b.thinking_disabled());

        // Calls through bound_a MUST still go to server A with tok_alpha and
        // thinking_disabled = false!
        let resp_a = bound_a
            .complete(offline_tests::minimal_request("qwen3:8b"))
            .await
            .expect("bound_a hits server A");
        assert_eq!(resp_a.content, "from-a");
        let received_a = server_a.received_requests().await.unwrap();
        assert_eq!(received_a.len(), 1);
        let body_a: serde_json::Value = serde_json::from_slice(&received_a[0].body).unwrap();
        assert!(
            body_a.get("reasoning_effort").is_none(),
            "bound_a must not inherit post-bind set_thinking_disabled(true): {body_a}"
        );

        // Calls through bound_b go to server B with tok_beta and thinking disabled.
        let resp_b = bound_b
            .complete(offline_tests::minimal_request("qwen3:8b"))
            .await
            .expect("bound_b hits server B");
        assert_eq!(resp_b.content, "from-b");

        server_a.verify().await;
        server_b.verify().await;
    }

    #[tokio::test]
    async fn destination_tagged_url_cache_never_leaks_across_routes() {
        use tokio::net::TcpListener;

        let listener_a = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port_a = listener_a.local_addr().unwrap().port();
        let listener_b = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port_b = listener_b.local_addr().unwrap().port();

        let p = LocalOpenAiProvider::new(&ollama::META, None, false, None, RetryConfig::default())
            .expect("build");

        let ep_a = RemoteEndpoint {
            lan: Some("127.0.0.1".into()),
            tailscale: None,
            port: port_a,
            bearer: None,
            tls_fingerprint: None,
        };
        let ep_b = RemoteEndpoint {
            lan: Some("127.0.0.1".into()),
            tailscale: None,
            port: port_b,
            bearer: None,
            tls_fingerprint: None,
        };

        p.set_endpoint(Some(ep_a), false).await.unwrap();
        let bound_a = p.bound().await;
        // Populate shared cache with destination A.
        let url_a1 = bound_a.resolve_base_url().await.unwrap();
        assert_eq!(url_a1, format!("http://127.0.0.1:{port_a}/v1"));

        // Rewire provider to destination B and take bound_b.
        p.set_endpoint(Some(ep_b), false).await.unwrap();
        let bound_b = p.bound().await;

        // bound_a re-resolves (re-populating the shared cache with destination A!).
        let url_a2 = bound_a.resolve_base_url().await.unwrap();
        assert_eq!(url_a2, format!("http://127.0.0.1:{port_a}/v1"));

        // bound_b MUST NOT be handed destination A's cached URL!
        let url_b1 = bound_b.resolve_base_url().await.unwrap();
        assert_eq!(
            url_b1,
            format!("http://127.0.0.1:{port_b}/v1"),
            "destination-tagged cache must never return destination A's URL to destination B"
        );

        // Now shared cache holds destination B; bound_a MUST still resolve A, not B!
        let url_a3 = bound_a.resolve_base_url().await.unwrap();
        assert_eq!(
            url_a3,
            format!("http://127.0.0.1:{port_a}/v1"),
            "destination-tagged cache must never return destination B's URL to destination A"
        );

        drop(listener_a);
        drop(listener_b);
    }

    #[tokio::test]
    async fn concurrent_completions_are_not_serialized_by_a_client_mutex() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;
        use tokio::sync::Barrier;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let barrier = Arc::new(Barrier::new(2));

        // Server accepts two HTTP connections concurrently and only sends
        // responses once BOTH requests have arrived simultaneously. If the
        // provider serialized completions behind a mutex, the first request
        // would wait at the barrier forever and hit the test timeout.
        let server_task = tokio::spawn({
            let barrier = Arc::clone(&barrier);
            async move {
                let mut handlers = Vec::new();
                for _ in 0..2 {
                    let (mut stream, _) = listener.accept().await.unwrap();
                    let barrier = Arc::clone(&barrier);
                    handlers.push(tokio::spawn(async move {
                        let mut buf = [0u8; 4096];
                        let _ = stream.read(&mut buf).await.unwrap();
                        barrier.wait().await;
                        let body = r#"{"model":"m","choices":[{"message":{"content":"parallel-ok"},"finish_reason":"stop"}]}"#;
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        );
                        stream.write_all(resp.as_bytes()).await.unwrap();
                    }));
                }
                for h in handlers {
                    h.await.unwrap();
                }
            }
        });

        let policy = RetryConfig {
            max_retries: 0,
            ..RetryConfig::default()
        };
        let p = Arc::new(
            LocalOpenAiProvider::new(
                &ollama::META,
                Some(&format!("http://127.0.0.1:{port}")),
                false,
                None,
                policy,
            )
            .expect("build"),
        );

        let p1 = Arc::clone(&p);
        let p2 = Arc::clone(&p);
        let (r1, r2) = tokio::time::timeout(std::time::Duration::from_secs(3), async move {
            tokio::join!(
                p1.complete(offline_tests::minimal_request("m")),
                p2.complete(offline_tests::minimal_request("m")),
            )
        })
        .await
        .expect(
            "two concurrent completions must reach the server simultaneously (no client mutex)",
        );

        assert_eq!(r1.expect("first completion").content, "parallel-ok");
        assert_eq!(r2.expect("second completion").content, "parallel-ok");
        server_task.await.unwrap();
    }
}

#[cfg(test)]
mod offline_tests {
    use super::*;
    use medical_core::{
        error::{AppError, OfflineReason, ServiceKind},
        types::{Message, MessageContent, Role},
    };

    fn dead_port() -> u16 {
        // Bind then immediately drop to get a free port that is guaranteed closed.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        port
    }

    pub(super) fn minimal_request(model: &str) -> CompletionRequest {
        CompletionRequest {
            model: model.to_string(),
            messages: vec![Message {
                role: Role::User,
                content: MessageContent::Text("hi".into()),
                tool_calls: vec![],
            }],
            temperature: Some(0.0),
            max_tokens: Some(10),
            system_prompt: None,
            reasoning_effort: None,
            timeout: None,
        }
    }

    /// Test the RemoteEndpoint resolution path: both LAN and Tailscale are
    /// unreachable, so `resolve_base_url()` returns `None`, and
    /// `current_base_url()` must emit `EndpointOffline` carrying the
    /// provider's display name.
    #[tokio::test]
    async fn resolve_failure_returns_endpoint_offline() {
        let port = dead_port();

        for m in [
            &crate::ollama::META,
            &crate::lmstudio::META,
            &crate::omlx::META,
        ] {
            let p = LocalOpenAiProvider::new(m, None, false, None, RetryConfig::default())
                .expect("build");
            p.set_endpoint(
                Some(RemoteEndpoint {
                    lan: Some("127.0.0.1".to_string()),
                    tailscale: None,
                    port,
                    bearer: None,
                    tls_fingerprint: None,
                }),
                false,
            )
            .await
            .expect("set endpoint");

            let err = p.current_base_url().await.unwrap_err();
            match err {
                AppError::EndpointOffline {
                    service,
                    reason,
                    provider_name,
                    endpoint,
                } => {
                    assert_eq!(service, ServiceKind::AiProvider);
                    // A closed port on 127.0.0.1 is an active TCP refusal —
                    // must be classified as refused, not flattened to Timeout.
                    assert_eq!(reason, OfflineReason::ConnectionRefused);
                    assert_eq!(provider_name, m.display);
                    assert!(
                        endpoint.contains("127.0.0.1"),
                        "endpoint should carry host; got {endpoint:?}"
                    );
                }
                other => panic!("expected EndpointOffline, got {other:?}"),
            }
        }
    }

    /// Test the downstream HTTP-send path (race condition / static URL):
    /// provider is pointed at a dead port via static URL, so `complete()`
    /// hits a connection-refused during the actual HTTP send.
    #[tokio::test]
    async fn complete_returns_endpoint_offline_when_host_refused() {
        let port = dead_port();
        let host = format!("http://127.0.0.1:{port}");

        for m in [
            &crate::ollama::META,
            &crate::lmstudio::META,
            &crate::omlx::META,
        ] {
            // No endpoint set — uses static_base_url pointing at dead port.
            let policy = RetryConfig {
                max_retries: 0,
                ..RetryConfig::default()
            };
            let p = LocalOpenAiProvider::new(m, Some(&host), false, None, policy).expect("build");

            let req = minimal_request("test-model");
            let err = p.complete(req).await.unwrap_err();
            match err {
                AppError::EndpointOffline {
                    service,
                    reason,
                    provider_name,
                    endpoint,
                } => {
                    assert_eq!(service, ServiceKind::AiProvider);
                    assert_eq!(reason, OfflineReason::ConnectionRefused);
                    assert_eq!(provider_name, m.display);
                    assert!(
                        endpoint.contains("127.0.0.1"),
                        "endpoint should carry host; got {endpoint:?}"
                    );
                }
                other => panic!("expected EndpointOffline, got {other:?}"),
            }
        }
    }

    /// Model listing must fail loudly when the provider's server is down.
    /// The Settings → Models UI relies on this error (which carries the
    /// endpoint URL) to tell the user exactly what isn't running — the old
    /// behavior of silently returning a placeholder model made a dead
    /// server look like a one-model server.
    #[tokio::test]
    async fn available_models_errors_when_server_down() {
        let port = dead_port();
        let host = format!("http://127.0.0.1:{port}");

        for m in [
            &crate::ollama::META,
            &crate::lmstudio::META,
            &crate::omlx::META,
        ] {
            let policy = RetryConfig {
                max_retries: 0,
                ..RetryConfig::default()
            };
            let p = LocalOpenAiProvider::new(m, Some(&host), false, None, policy).expect("build");

            let err = p.available_models().await.unwrap_err();
            match err {
                AppError::EndpointOffline {
                    provider_name,
                    endpoint,
                    ..
                } => {
                    assert_eq!(provider_name, m.display);
                    assert!(
                        endpoint.contains("127.0.0.1"),
                        "endpoint should carry host; got {endpoint:?}"
                    );
                }
                other => panic!("expected EndpointOffline, got {other:?}"),
            }
        }
    }

    /// A reachable server with zero models is an actionable error too
    /// ("pull a model"), not an empty success.
    #[tokio::test]
    async fn available_models_errors_on_empty_model_list() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let srv = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({ "data": [] })),
            )
            .expect(1)
            .mount(&srv)
            .await;

        let p = LocalOpenAiProvider::new(
            &crate::omlx::META,
            Some(srv.uri().as_str()),
            false,
            None,
            RetryConfig {
                max_retries: 0,
                ..RetryConfig::default()
            },
        )
        .expect("build");

        let err = p.available_models().await.unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("no models"), "got: {msg}");
        assert!(msg.contains("oMLX"), "names the provider: {msg}");
        srv.verify().await;
    }

    /// The field-reported oMLX `/v1/models` body (ids, types, and
    /// alphabetical order exactly as served): the STT model is typed
    /// `audio_stt` and must not be offered for generation, while the OCR
    /// model — typed `vlm`, indistinguishable by type from the chat model —
    /// stays listed so it remains selectable as the OCR / Vision override.
    #[tokio::test]
    async fn available_models_excludes_non_chat_types_but_keeps_ocr_vlms() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let srv = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "object": "list",
                "data": [
                    { "id": "GLM-OCR-bf16", "object": "model", "created": 1796833422, "owned_by": "omlx", "model_type": "vlm", "max_model_len": 16384 },
                    { "id": "Qwen4-35B-A3B-oQ4e-mtp", "object": "model", "created": 1796833422, "owned_by": "omlx", "model_type": "vlm", "max_model_len": 131072 },
                    { "id": "mlx-community--parakeet-tdt-0.6b-v2", "object": "model", "created": 1796833422, "owned_by": "omlx", "model_type": "audio_stt", "max_model_len": 131072 },
                ]
            })))
            .expect(1)
            .mount(&srv)
            .await;

        let p = LocalOpenAiProvider::new(
            &crate::omlx::META,
            Some(srv.uri().as_str()),
            false,
            None,
            RetryConfig {
                max_retries: 0,
                ..RetryConfig::default()
            },
        )
        .expect("build");

        let models = p.available_models().await.expect("models");
        let ids: Vec<&str> = models.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(
            ids,
            ["GLM-OCR-bf16", "Qwen4-35B-A3B-oQ4e-mtp"],
            "the audio_stt entry is dropped; the OCR vlm and the chat vlm stay"
        );
        srv.verify().await;
    }

    /// A listing made only of non-chat models is the same "nothing to
    /// generate with" state as an empty one — an actionable error, not an
    /// STT model offered as the generation model.
    #[tokio::test]
    async fn available_models_errors_when_every_entry_is_non_chat() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let srv = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "object": "list",
                "data": [
                    { "id": "mlx-community--parakeet-tdt-0.6b-v2", "model_type": "audio_stt" },
                    { "id": "nomic-embed-text", "model_type": "embedding" },
                ]
            })))
            .mount(&srv)
            .await;

        let p = LocalOpenAiProvider::new(
            &crate::omlx::META,
            Some(srv.uri().as_str()),
            false,
            None,
            RetryConfig {
                max_retries: 0,
                ..RetryConfig::default()
            },
        )
        .expect("build");

        let err = p.available_models().await.unwrap_err();
        assert!(err.to_string().contains("no models"), "got: {err}");
    }

    /// Regression: `LocalOpenAiProvider` (which builds `OpenAiCompatibleClient`'s
    /// `reqwest::Client`) must refuse 307/308 redirects rather than following them
    /// and replaying POST PHI bodies or bearer tokens to another host.
    #[tokio::test]
    async fn openai_compat_provider_refuses_307_and_308_redirects() {
        use wiremock::matchers::{any, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        for status in [307u16, 308u16] {
            let redirect_target = MockServer::start().await;
            Mock::given(any())
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "model": "m",
                    "choices": [{
                        "message": { "content": "redirected" },
                        "finish_reason": "stop"
                    }]
                })))
                .expect(0)
                .mount(&redirect_target)
                .await;

            let origin = MockServer::start().await;
            let chat_location = format!("{}/v1/chat/completions", redirect_target.uri());
            let models_location = format!("{}/v1/models", redirect_target.uri());
            Mock::given(method("POST"))
                .and(path("/v1/chat/completions"))
                .respond_with(
                    ResponseTemplate::new(status).insert_header("location", chat_location),
                )
                .expect(1)
                .mount(&origin)
                .await;
            Mock::given(method("GET"))
                .and(path("/v1/models"))
                .respond_with(
                    ResponseTemplate::new(status).insert_header("location", models_location),
                )
                .expect(1)
                .mount(&origin)
                .await;

            let p = LocalOpenAiProvider::new(
                &crate::ollama::META,
                Some(origin.uri().as_str()),
                false,
                Some("synthetic-bearer-fixture".to_string()),
                RetryConfig {
                    max_retries: 0,
                    ..RetryConfig::default()
                },
            )
            .expect("build");

            let complete_err = p
                .complete(minimal_request("test-model"))
                .await
                .expect_err("307/308 redirect on completion must fail, not follow");
            assert!(
                complete_err.to_string().contains(&status.to_string()),
                "expected HTTP {status} error, got: {complete_err}"
            );

            let models_err = p
                .available_models()
                .await
                .expect_err("307/308 redirect on model list must fail, not follow");
            assert!(
                models_err.to_string().contains(&status.to_string()),
                "expected HTTP {status} error, got: {models_err}"
            );

            origin.verify().await;
            redirect_target.verify().await;
        }
    }

    #[tokio::test]
    async fn complete_with_tools_retries_without_prefill_on_empty_response() {
        use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

        struct EmptyThenValidResponder(AtomicUsize);
        impl Respond for EmptyThenValidResponder {
            fn respond(&self, req: &Request) -> ResponseTemplate {
                let attempt = self.0.fetch_add(1, AtomicOrdering::SeqCst);
                let body: serde_json::Value = req.body_json().expect("json body");
                let msgs = body["messages"].as_array().expect("messages");
                if attempt == 0 {
                    assert_eq!(msgs.last().unwrap()["role"], "assistant");
                    ResponseTemplate::new(200).set_body_json(serde_json::json!({
                        "model": "test-model",
                        "choices": [{
                            "message": { "content": "" },
                            "finish_reason": "stop"
                        }]
                    }))
                } else {
                    assert_eq!(msgs.last().unwrap()["role"], "user");
                    ResponseTemplate::new(200).set_body_json(serde_json::json!({
                        "model": "test-model",
                        "choices": [{
                            "message": { "content": "Recovered answer" },
                            "finish_reason": "stop"
                        }]
                    }))
                }
            }
        }

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(EmptyThenValidResponder(AtomicUsize::new(0)))
            .expect(2)
            .mount(&server)
            .await;

        let p = LocalOpenAiProvider::new(
            &crate::lmstudio::META,
            Some(server.uri().as_str()),
            false,
            None,
            RetryConfig {
                max_retries: 0,
                ..RetryConfig::default()
            },
        )
        .expect("build");
        p.set_thinking_disabled(true);

        let resp = p
            .complete_with_tools(minimal_request("test-model"), vec![])
            .await
            .expect("retry without prefill must succeed");
        assert_eq!(resp.content.as_deref(), Some("Recovered answer"));
        server.verify().await;
    }

    #[tokio::test]
    async fn complete_stream_retries_without_prefill_on_empty_stream() {
        use futures_util::StreamExt;
        use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

        struct EmptyStreamThenValidResponder(AtomicUsize);
        impl Respond for EmptyStreamThenValidResponder {
            fn respond(&self, req: &Request) -> ResponseTemplate {
                let attempt = self.0.fetch_add(1, AtomicOrdering::SeqCst);
                let body: serde_json::Value = req.body_json().expect("json body");
                let msgs = body["messages"].as_array().expect("messages");
                if attempt == 0 {
                    assert_eq!(msgs.last().unwrap()["role"], "assistant");
                    let sse = "data: {\"choices\":[{\"delta\":{\"content\":\"\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
                    ResponseTemplate::new(200)
                        .insert_header("content-type", "text/event-stream")
                        .set_body_string(sse)
                } else {
                    assert_eq!(msgs.last().unwrap()["role"], "user");
                    let sse = "data: {\"choices\":[{\"delta\":{\"content\":\"Recovered stream\"}}]}\n\ndata: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
                    ResponseTemplate::new(200)
                        .insert_header("content-type", "text/event-stream")
                        .set_body_string(sse)
                }
            }
        }

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(EmptyStreamThenValidResponder(AtomicUsize::new(0)))
            .expect(2)
            .mount(&server)
            .await;

        let p = LocalOpenAiProvider::new(
            &crate::lmstudio::META,
            Some(server.uri().as_str()),
            false,
            None,
            RetryConfig {
                max_retries: 0,
                ..RetryConfig::default()
            },
        )
        .expect("build");
        p.set_thinking_disabled(true);

        let stream = p
            .complete_stream(minimal_request("test-model"))
            .await
            .expect("stream establishes");
        let chunks: Vec<StreamChunk> = stream
            .collect::<Vec<_>>()
            .await
            .into_iter()
            .map(|r| r.expect("ok chunk"))
            .collect();
        let text: String = chunks
            .iter()
            .filter_map(|c| match c {
                StreamChunk::Delta { text } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(text, "Recovered stream");
        assert!(chunks.iter().any(|c| matches!(c, StreamChunk::Done)));
        server.verify().await;
    }

    #[tokio::test]
    async fn prefill_retry_stream_transitions_to_passthrough_on_chunk_and_byte_limits() {
        use futures_util::StreamExt;

        let provider = LocalOpenAiProvider::new(
            &crate::lmstudio::META,
            Some("http://127.0.0.1:9"),
            false,
            None,
            RetryConfig {
                max_retries: 0,
                ..RetryConfig::default()
            },
        )
        .expect("build");
        let bound = provider.bound().await;

        // 1. Exceeding the chunk limit (64 non-meaningful chunks) transitions
        //    to Passthrough without buffering further or triggering a retry
        //    against the unreachable URL.
        let many_ws: Vec<AppResult<StreamChunk>> = (0..(PREFILL_RETRY_MAX_BUFFERED_CHUNKS + 10))
            .map(|_| Ok(StreamChunk::Delta { text: " ".into() }))
            .chain(std::iter::once(Ok(StreamChunk::Done)))
            .collect();
        let mut s_chunks = PrefillRetryStream::new(
            Box::pin(tokio_stream::iter(many_ws)),
            bound.clone(),
            "http://127.0.0.1:9/v1".into(),
            minimal_request("test-model"),
        );
        let first_chunk = s_chunks
            .next()
            .await
            .expect("must yield once cap is hit")
            .expect("no retry error");
        assert!(matches!(first_chunk, StreamChunk::Delta { ref text } if text == " "));
        assert!(
            matches!(s_chunks.state, PrefillRetryState::Passthrough(_)),
            "must transition to Passthrough at chunk cap"
        );
        assert!(
            s_chunks.buffered.len() < PREFILL_RETRY_MAX_BUFFERED_CHUNKS,
            "buffer must drain immediately after cap"
        );
        let rest: Vec<_> = s_chunks.collect().await;
        assert!(rest.iter().all(|r| r.is_ok()));

        // 2. Exceeding the byte limit (4 KiB of whitespace in 2 chunks) also
        //    transitions immediately to Passthrough.
        let big_ws = vec![
            Ok(StreamChunk::Delta {
                text: " ".repeat(PREFILL_RETRY_MAX_BUFFERED_BYTES / 2),
            }),
            Ok(StreamChunk::Delta {
                text: " ".repeat(PREFILL_RETRY_MAX_BUFFERED_BYTES / 2),
            }),
            Ok(StreamChunk::Done),
        ];
        let mut s_bytes = PrefillRetryStream::new(
            Box::pin(tokio_stream::iter(big_ws)),
            bound,
            "http://127.0.0.1:9/v1".into(),
            minimal_request("test-model"),
        );
        let first_big = s_bytes
            .next()
            .await
            .expect("must yield at byte cap")
            .expect("no retry error");
        assert!(
            matches!(first_big, StreamChunk::Delta { ref text } if text.len() == PREFILL_RETRY_MAX_BUFFERED_BYTES / 2)
        );
        assert!(
            matches!(s_bytes.state, PrefillRetryState::Passthrough(_)),
            "must transition to Passthrough at byte cap"
        );
    }
}
