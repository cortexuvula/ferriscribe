//! Tauri commands for the sharing/pairing subsystem.
//!
//! Submodules:
//! - [`lifecycle`] — start/stop/status of the office-server side
//! - [`pairing`] — pairing-QR generation, client list/revoke, and the
//!   client-side pair/unpair flow against an office server
//! - [`discovery`] — mDNS + Tailscale-aware peer discovery
//!
//! This file holds the cross-cutting DTOs and persistence helpers that all
//! three submodules touch.

use medical_core::error::{AppError, AppResult, OfflineReason, ServiceKind};
use medical_core::types::RemoteEndpoint;
use medical_core::types::ai::{is_chat_model_type, is_ocr_model, is_specialized_model};
use medical_core::types::settings::{AiProviderId, AppConfig};
use medical_sharing::{
    AiCapabilities, AiModelCapability, OcrCapabilities, SharingStatus, SttCapabilities,
    SttEngineCapability, qr::PairPorts,
};
use serde::{Deserialize, Serialize};

use crate::state::AppState;

pub mod discovery;
pub mod lifecycle;
pub mod pairing;
pub mod settings_helpers;

// `start_sharing_inner` is a regular async function (not a Tauri command), so
// re-exporting via `pub use` is fine — only `#[tauri::command]` items have the
// macro-generated sibling symbols that don't survive a re-export.
pub use lifecycle::{start_sharing_inner, stop_sharing_inner};

#[derive(Debug, Serialize)]
pub struct SharingStatusDto {
    pub enabled: bool,
    pub ollama_ok: bool,
    pub whisper_ok: bool,
    pub stt_engine: String,
    pub stt_model: String,
    pub lmstudio_ok: bool,
    pub omlx_ok: bool,
    pub mdns_ok: bool,
    pub pairing_ok: bool,
    pub paired_clients: u32,
}

impl From<SharingStatus> for SharingStatusDto {
    fn from(s: SharingStatus) -> Self {
        Self {
            enabled: s.enabled,
            ollama_ok: s.ollama_ok,
            whisper_ok: s.whisper_ok,
            stt_engine: s.stt_engine,
            stt_model: s.stt_model,
            lmstudio_ok: s.lmstudio_ok,
            omlx_ok: s.omlx_ok,
            mdns_ok: s.mdns_ok,
            pairing_ok: s.pairing_ok,
            paired_clients: s.paired_clients,
        }
    }
}

/// Non-secret connection metadata persisted across restarts.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PairedConnection {
    pub lan: Option<String>,
    pub tailscale: Option<String>,
    pub ports: PairPorts,
    pub label: String,
    /// Optional pinned Office Server leaf-certificate SHA-256 DER fingerprint
    /// (`"sha256:<64-lowercase-hex>"`). `None` for legacy plaintext pairings.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tls_fingerprint: Option<String>,
}

/// The `RemoteEndpoint`s a paired client should point its providers at,
/// built from a [`PairedConnection`] with `bearer` injected into each.
/// Single source of truth for provider wiring — used by
/// `AppState::initialize`, `reinit_providers`, `pair_with_server`, and
/// `stop_sharing`, so a port/bearer change lands in one place.
pub struct PairedEndpoints {
    pub ollama: Option<medical_core::types::RemoteEndpoint>,
    pub lmstudio: Option<medical_core::types::RemoteEndpoint>,
    pub omlx: Option<medical_core::types::RemoteEndpoint>,
    pub whisper: Option<medical_core::types::RemoteEndpoint>,
}

impl PairedEndpoints {
    /// Return the pairing-owned endpoint for a given AI provider wire id, if any.
    pub fn for_provider(&self, provider: &str) -> Option<&RemoteEndpoint> {
        match provider {
            "ollama" => self.ollama.as_ref(),
            "lmstudio" => self.lmstudio.as_ref(),
            "omlx" => self.omlx.as_ref(),
            _ => None,
        }
    }
}

pub fn paired_endpoints(paired: &PairedConnection, bearer: Option<String>) -> PairedEndpoints {
    let endpoint = |port| medical_core::types::RemoteEndpoint {
        lan: paired.lan.clone(),
        tailscale: paired.tailscale.clone(),
        port,
        bearer: bearer.clone(),
        tls_fingerprint: paired.tls_fingerprint.clone(),
    };
    PairedEndpoints {
        ollama: Some(endpoint(paired.ports.ollama)),
        lmstudio: paired.ports.lmstudio.map(endpoint),
        omlx: paired.ports.omlx.map(endpoint),
        whisper: Some(endpoint(paired.ports.whisper)),
    }
}

/// Reinitialization must preserve the same per-service ownership as background
/// refresh; an old pairing is not authority over a later custom endpoint/key.
pub(crate) fn owned_paired_endpoints(
    paired: &PairedConnection,
    bearer: Option<String>,
    config: &medical_core::types::settings::AppConfig,
    keys: &medical_security::key_storage::KeyStorage,
) -> PairedEndpoints {
    let mut endpoints = paired_endpoints(paired, bearer.clone());
    let owned = |host: &str, port: u16, previous: u16, slot: &str| {
        (paired.lan.as_deref() == Some(host) || paired.tailscale.as_deref() == Some(host))
            && port == previous
            && match keys.get_key(slot) {
                Ok(Some(key)) => Some(key) == bearer,
                Ok(None) => true,
                Err(_) => false,
            }
    };
    if !owned(
        &config.ollama_host,
        config.ollama_port,
        paired.ports.ollama,
        "ollama_api_key",
    ) {
        endpoints.ollama = None;
    }
    if !paired.ports.lmstudio.is_some_and(|p| {
        owned(
            &config.lmstudio_host,
            config.lmstudio_port,
            p,
            "lmstudio_api_key",
        )
    }) {
        endpoints.lmstudio = None;
    }
    if !paired
        .ports
        .omlx
        .is_some_and(|p| owned(&config.omlx_host, config.omlx_port, p, "omlx_api_key"))
    {
        endpoints.omlx = None;
    }
    if config.stt_mode != medical_core::types::settings::SttMode::Remote
        || !owned(
            &config.stt_remote_host,
            config.stt_remote_port,
            paired.ports.whisper,
            "stt_remote_api_key",
        )
    {
        endpoints.whisper = None;
    }
    endpoints
}

/// Async wrapper that offloads [`owned_paired_endpoints`] (and its
/// `KeyStorage::get_key` reads) onto Tokio's blocking pool.
pub(crate) async fn owned_paired_endpoints_offload(
    paired: PairedConnection,
    bearer: Option<String>,
    config: AppConfig,
    keys: std::sync::Arc<medical_security::key_storage::KeyStorage>,
) -> AppResult<PairedEndpoints> {
    tokio::task::spawn_blocking(move || owned_paired_endpoints(&paired, bearer, &config, &keys))
        .await
        .map_err(crate::commands::join_err)
}

/// Result of `get_remote_stt_capabilities`: the engines a paired client's
/// office server can transcribe with, for Settings → Audio → Remote.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteSttCapabilities {
    /// `false` when this client's remote STT is not the paired server's own
    /// proxy (not paired, or a custom Host/Port/key override): nothing was
    /// fetched, and the manual controls stay in charge.
    pub uses_paired_server: bool,
    /// The server predates engine choice (v0.88.x): `engines` was read off
    /// its model listing, and it serves exactly one of them.
    pub legacy_server: bool,
    /// Engine a headerless request gets. Empty when not using the paired
    /// server.
    pub active_engine: String,
    /// Both engines; `available` marks the ones this server has installed.
    pub engines: Vec<SttEngineCapability>,
}

/// Paired Office Server STT engines for the Settings picker.
///
/// Only the pairing's OWN endpoint is ever contacted. A custom
/// Host/Port/key override is the user's server: it is never asked, and the
/// pairing's bearer is never sent to it.
#[tauri::command]
pub async fn get_remote_stt_capabilities(
    state: tauri::State<'_, AppState>,
) -> AppResult<RemoteSttCapabilities> {
    remote_stt_capabilities(&state).await
}

/// Testable core of [`get_remote_stt_capabilities`]: takes `&AppState`.
pub(crate) async fn remote_stt_capabilities(state: &AppState) -> AppResult<RemoteSttCapabilities> {
    let config = crate::commands::load_app_config(&state.db, "remote STT capabilities").await?;
    let paired = state.pairing_cache.load_paired_connection().await;
    let bearer = if paired.is_some() {
        state.pairing_cache.load_sharing_bearer().await
    } else {
        None
    };
    let Some(paired) = paired else {
        return Ok(RemoteSttCapabilities::default());
    };
    let Some(endpoint) = owned_paired_endpoints_offload(
        paired,
        bearer,
        config.clone(),
        std::sync::Arc::clone(&state.keys),
    )
    .await?
    .whisper
    else {
        return Ok(RemoteSttCapabilities::default());
    };
    fetch_remote_stt_capabilities(&endpoint, config.allow_public_endpoint).await
}

/// `GET /v1/stt/capabilities` on the office server's STT proxy — LAN first,
/// then Tailscale — carrying the stored bearer.
pub(crate) async fn fetch_remote_stt_capabilities(
    endpoint: &RemoteEndpoint,
    allow_public: bool,
) -> AppResult<RemoteSttCapabilities> {
    // The same gate the provider applies at construction: the bearer never
    // travels to a host the endpoint policy has not approved.
    medical_core::endpoint_policy::validate_endpoint_pair(
        endpoint.lan.as_deref(),
        endpoint.tailscale.as_deref(),
        allow_public,
    )
    .map_err(|e| AppError::invalid_endpoint_for(e, "stt_remote_host"))?;
    let base =
        medical_stt_providers::endpoint::current_base_url(&Some(endpoint.clone()), "", &mut None)
            .await?;
    let client = reqwest::Client::builder()
        .connect_timeout(std::time::Duration::from_secs(3))
        .timeout(std::time::Duration::from_secs(10))
        // The paired endpoint is the ONLY destination ever approved. A
        // redirect would send this request somewhere the endpoint policy
        // never saw, so none is followed — on this route or the legacy one.
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|e| AppError::stt_provider(format!("Cannot build STT client: {e}")))?;
    let get = |route: &str| {
        let mut request = client.get(format!("{base}{route}"));
        if let Some(bearer) = endpoint.bearer.as_deref().filter(|b| !b.is_empty()) {
            request = request.bearer_auth(bearer);
        }
        request
    };
    let offline = |e: &reqwest::Error| AppError::EndpointOffline {
        service: ServiceKind::RemoteStt,
        endpoint: base.clone(),
        reason: medical_core::preflight::classify_reqwest_error(e)
            .unwrap_or(OfflineReason::ConnectionRefused),
        provider_name: "Whisper STT".into(),
    };

    let response = get("/v1/stt/capabilities")
        .send()
        .await
        .map_err(|e| offline(&e))?;
    match response.status() {
        reqwest::StatusCode::OK => {
            let capabilities: SttCapabilities = response.json().await.map_err(|_| {
                AppError::stt_provider("Unexpected response from the office server")
            })?;
            Ok(RemoteSttCapabilities {
                uses_paired_server: true,
                legacy_server: false,
                active_engine: capabilities.active_engine,
                engines: capabilities.engines,
            })
        }
        // A v0.88.x server has no such route; its engine is still discoverable.
        reqwest::StatusCode::NOT_FOUND => {
            legacy_capabilities(get("/v1/models").send().await.map_err(|e| offline(&e))?).await
        }
        reqwest::StatusCode::UNAUTHORIZED | reqwest::StatusCode::FORBIDDEN => {
            Err(AppError::stt_provider(
                "Office server no longer recognizes this client \u{2014} please re-pair (Settings \u{2192} Sharing \u{2192} Unpair, then scan a fresh code from the office machine).",
            ))
        }
        status if status.is_redirection() => Err(AppError::stt_provider(
            "The office server tried to redirect the request to another address. \
             FerriScribe only ever talks to the paired server itself, so the redirect \
             was not followed \u{2014} check the server address with the office.",
        )),
        status => Err(AppError::stt_provider(format!(
            "The office server could not report its transcription engines ({status})."
        ))),
    }
}

/// A v0.88.x server predates the capability route. Its `/v1/models`
/// listing and `x-ferriscribe-stt-engine` header say which single engine it
/// serves; the other engine is reported as not installed there.
async fn legacy_capabilities(response: reqwest::Response) -> AppResult<RemoteSttCapabilities> {
    use medical_core::types::settings::LocalSttEngine;
    if response.status().is_redirection() {
        return Err(AppError::stt_provider(
            "The office server tried to redirect the request to another address. \
             FerriScribe only ever talks to the paired server itself, so the redirect \
             was not followed \u{2014} check the server address with the office.",
        ));
    }
    if !response.status().is_success() {
        return Err(AppError::stt_provider(
            "The office server could not report its transcription engines.",
        ));
    }
    let engine = response
        .headers()
        .get("x-ferriscribe-stt-engine")
        .and_then(|value| value.to_str().ok())
        .and_then(LocalSttEngine::from_wire)
        // Servers older than the header only ever ran Whisper.
        .unwrap_or(LocalSttEngine::Whisper);
    let listing: serde_json::Value = response
        .json()
        .await
        .map_err(|_| AppError::stt_provider("Unexpected response from the office server"))?;
    let model = listing["data"][0]["id"].as_str().unwrap_or("");
    let engines = [LocalSttEngine::Whisper, LocalSttEngine::Cohere]
        .map(|candidate| {
            SttEngineCapability::new(
                candidate,
                model,
                candidate == engine,
                candidate == engine,
                candidate == engine,
            )
        })
        .to_vec();
    Ok(RemoteSttCapabilities {
        uses_paired_server: true,
        legacy_server: true,
        active_engine: engine.as_str().into(),
        engines,
    })
}

// ──────────────────────────────────────────────────────────────────────────────
// Paired Office Server AI & OCR capabilities + provider adoption
// ──────────────────────────────────────────────────────────────────────────────

const AI_REPAIR_ERROR: &str = "Office server no longer recognizes this client \u{2014} please re-pair (Settings \u{2192} Sharing \u{2192} Unpair, then scan a fresh code from the office machine).";

const AI_REDIRECT_ERROR: &str = "The office server tried to redirect the request to another address. \
 FerriScribe only ever talks to the paired server itself, so the redirect \
 was not followed \u{2014} check the server address with the office.";

fn empty_ocr_capabilities() -> OcrCapabilities {
    OcrCapabilities {
        available: false,
        provider: None,
        default_model: None,
        configured_on_server: false,
    }
}

/// Per-provider status returned by `get_remote_ai_capabilities`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteAiProviderStatus {
    pub id: String,
    pub label: String,
    pub proxy_port: Option<u16>,
    pub available: bool,
    pub active: bool,
    pub running: bool,
    pub owned_by_pairing: bool,
    pub adoptable_from_pairing: bool,
    pub models: Vec<AiModelCapability>,
}

/// Result of `get_remote_ai_capabilities`: unified LLM + OCR + Translation
/// discovery from a paired office server for Settings → AI Models.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteAiCapabilities {
    pub paired: bool,
    pub active_uses_paired_server: bool,
    pub uses_paired_server: bool,
    pub legacy_server: bool,
    pub server_label: String,
    pub active_provider: String,
    pub default_model: String,
    pub default_translation_model: Option<String>,
    pub providers: Vec<RemoteAiProviderStatus>,
    pub ocr: OcrCapabilities,
}

impl Default for RemoteAiCapabilities {
    fn default() -> Self {
        Self {
            paired: false,
            active_uses_paired_server: false,
            uses_paired_server: false,
            legacy_server: false,
            server_label: String::new(),
            active_provider: String::new(),
            default_model: String::new(),
            default_translation_model: None,
            providers: Vec::new(),
            ocr: empty_ocr_capabilities(),
        }
    }
}

fn provider_host_port(config: &AppConfig, provider: AiProviderId) -> (&str, u16) {
    match provider {
        AiProviderId::Ollama => (&config.ollama_host, config.ollama_port),
        AiProviderId::LmStudio => (&config.lmstudio_host, config.lmstudio_port),
        AiProviderId::Omlx => (&config.omlx_host, config.omlx_port),
    }
}

fn set_provider_host_port(config: &mut AppConfig, provider: AiProviderId, host: String, port: u16) {
    match provider {
        AiProviderId::Ollama => {
            config.ollama_host = host;
            config.ollama_port = port;
        }
        AiProviderId::LmStudio => {
            config.lmstudio_host = host;
            config.lmstudio_port = port;
        }
        AiProviderId::Omlx => {
            config.omlx_host = host;
            config.omlx_port = port;
        }
    }
}

fn provider_host_field(provider: &str) -> &'static str {
    match provider {
        "ollama" => "ollama_host",
        "lmstudio" => "lmstudio_host",
        "omlx" => "omlx_host",
        _ => "ai_host",
    }
}

fn nonzero_port(port: u16) -> Option<u16> {
    (port != 0).then_some(port)
}

fn provider_paired_port(ports: &PairPorts, provider: AiProviderId) -> Option<u16> {
    match provider {
        AiProviderId::Ollama => nonzero_port(ports.ollama),
        AiProviderId::LmStudio => ports.lmstudio.and_then(nonzero_port),
        AiProviderId::Omlx => ports.omlx.and_then(nonzero_port),
    }
}

/// Per-provider API key snapshot read once on a blocking worker so async
/// capability-inspection paths never perform `KeyStorage` I/O on Tokio
/// workers. Secrets are zeroized on drop and never logged.
struct ProviderKeySnapshot {
    slots: [(
        AiProviderId,
        Option<Option<medical_security::Zeroizing<String>>>,
    ); 3],
}

impl ProviderKeySnapshot {
    fn load(keys: &medical_security::key_storage::KeyStorage) -> Self {
        Self {
            slots: AiProviderId::ALL.map(|id| {
                (
                    id,
                    keys.get_key(id.api_key_slot())
                        .ok()
                        .map(|opt| opt.map(medical_security::Zeroizing::new)),
                )
            }),
        }
    }

    fn matches_bearer(&self, provider: AiProviderId, bearer: Option<&str>) -> bool {
        match self.slots.iter().find(|(id, _)| *id == provider) {
            Some((_, Some(Some(key)))) => bearer == Some(key.as_str()),
            Some((_, Some(None))) => true,
            _ => false,
        }
    }
}

fn is_adoptable_from_pairing(
    paired: &PairedConnection,
    bearer: Option<&str>,
    config: &AppConfig,
    keys: &ProviderKeySnapshot,
    provider: AiProviderId,
    proxy_port: Option<u16>,
    owned_by_pairing: bool,
) -> bool {
    let Some(proxy_port) = proxy_port.and_then(nonzero_port) else {
        return false;
    };
    if owned_by_pairing {
        return false;
    }
    let (host, port) = provider_host_port(config, provider);
    let is_paired_host =
        paired.lan.as_deref() == Some(host) || paired.tailscale.as_deref() == Some(host);
    let untouched_or_paired = ((host.is_empty() || host == "localhost" || is_paired_host)
        && port == provider.default_port())
        || (is_paired_host && port == proxy_port);
    if !untouched_or_paired {
        return false;
    }
    keys.matches_bearer(provider, bearer)
}

fn ownership_flags(
    paired: &PairedConnection,
    bearer: Option<&str>,
    eps: &PairedEndpoints,
    config: &AppConfig,
    keys: &ProviderKeySnapshot,
    provider: AiProviderId,
    proxy_port: Option<u16>,
) -> (bool, bool) {
    let owned = eps.for_provider(provider.as_str()).is_some();
    let adoptable =
        is_adoptable_from_pairing(paired, bearer, config, keys, provider, proxy_port, owned);
    (owned, adoptable)
}

/// Paired Office Server AI/OCR/Translation capabilities for Settings → AI Models.
///
/// Strict SC-7 ownership rule: only the pairing's OWN control endpoint is ever
/// contacted, and ONLY when the active AI provider is owned by the pairing.
/// A custom Host/Port/key override is never contacted and never receives the
/// pairing bearer.
#[tauri::command]
pub async fn get_remote_ai_capabilities(
    state: tauri::State<'_, AppState>,
) -> AppResult<RemoteAiCapabilities> {
    remote_ai_capabilities(&state).await
}

/// Testable core of [`get_remote_ai_capabilities`]: takes `&AppState`.
pub(crate) async fn remote_ai_capabilities(state: &AppState) -> AppResult<RemoteAiCapabilities> {
    let config = crate::commands::load_app_config(&state.db, "remote AI capabilities").await?;
    let paired = state.pairing_cache.load_paired_connection().await;
    let bearer = if paired.is_some() {
        state.pairing_cache.load_sharing_bearer().await
    } else {
        None
    };
    let Some(paired) = paired else {
        return Ok(RemoteAiCapabilities::default());
    };
    let (eps, key_snapshot) = {
        let paired_c = paired.clone();
        let bearer_c = bearer.clone();
        let config_c = config.clone();
        let keys_c = std::sync::Arc::clone(&state.keys);
        tokio::task::spawn_blocking(move || {
            let eps = owned_paired_endpoints(&paired_c, bearer_c, &config_c, &keys_c);
            let key_snapshot = ProviderKeySnapshot::load(&keys_c);
            (eps, key_snapshot)
        })
        .await
        .map_err(crate::commands::join_err)?
    };
    // Strict SC-7 rule: if the active AI provider is custom-overridden, make
    // ZERO network calls and return truthful per-provider ownership flags.
    if eps.for_provider(&config.ai_provider).is_none() {
        let providers = AiProviderId::ALL
            .into_iter()
            .map(|id| {
                let proxy_port = provider_paired_port(&paired.ports, id);
                let (owned_by_pairing, adoptable_from_pairing) = ownership_flags(
                    &paired,
                    bearer.as_deref(),
                    &eps,
                    &config,
                    &key_snapshot,
                    id,
                    proxy_port,
                );
                RemoteAiProviderStatus {
                    id: id.as_str().to_string(),
                    label: id.display_name().to_string(),
                    proxy_port,
                    available: false,
                    active: false,
                    running: false,
                    owned_by_pairing,
                    adoptable_from_pairing,
                    models: Vec::new(),
                }
            })
            .collect();
        return Ok(RemoteAiCapabilities {
            paired: true,
            active_uses_paired_server: false,
            uses_paired_server: false,
            legacy_server: false,
            server_label: paired.label.clone(),
            active_provider: String::new(),
            default_model: String::new(),
            default_translation_model: None,
            providers,
            ocr: empty_ocr_capabilities(),
        });
    }

    fetch_remote_ai_capabilities(&paired, bearer.as_deref(), &eps, &config, &key_snapshot).await
}

fn build_no_redirect_ai_client_for_tls(
    tls_fingerprint: Option<&str>,
) -> AppResult<reqwest::Client> {
    let mut builder = reqwest::Client::builder()
        .connect_timeout(std::time::Duration::from_secs(3))
        .timeout(std::time::Duration::from_secs(10))
        .redirect(reqwest::redirect::Policy::none());
    if let Some(fp) = tls_fingerprint.map(str::trim).filter(|s| !s.is_empty()) {
        let tls_cfg = medical_core::tls_pin::build_pinned_client_config(fp).map_err(|e| {
            AppError::ai_provider(format!("Invalid paired Office Server TLS pin: {e}"))
        })?;
        builder = builder.tls_backend_preconfigured(tls_cfg);
    }
    builder
        .build()
        .map_err(|e| AppError::ai_provider(format!("Cannot build AI capability client: {e}")))
}

fn strip_ipv6_brackets(host: &str) -> &str {
    host.strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .unwrap_or(host)
}

fn canonical_paired_host(paired: &PairedConnection, resolved_host: &str) -> String {
    let bare = strip_ipv6_brackets(resolved_host);
    for candidate in [paired.lan.as_deref(), paired.tailscale.as_deref()]
        .into_iter()
        .flatten()
    {
        if strip_ipv6_brackets(candidate) == bare {
            return candidate.to_string();
        }
    }
    bare.to_string()
}

fn extract_resolved_host(base_url: &str) -> AppResult<String> {
    reqwest::Url::parse(base_url)
        .ok()
        .and_then(|u| u.host_str().map(str::to_string))
        .ok_or_else(|| AppError::ai_provider("Invalid paired office server address"))
}

async fn resolve_control_base(
    paired: &PairedConnection,
    bearer: Option<&str>,
    allow_public: bool,
    err_field: &str,
) -> AppResult<(String, String)> {
    let control_ep = RemoteEndpoint {
        lan: paired.lan.clone(),
        tailscale: paired.tailscale.clone(),
        port: paired.ports.pairing,
        bearer: bearer.map(str::to_string),
        tls_fingerprint: paired.tls_fingerprint.clone(),
    };
    medical_core::endpoint_policy::validate_endpoint_pair(
        control_ep.lan.as_deref(),
        control_ep.tailscale.as_deref(),
        allow_public,
    )
    .map_err(|e| AppError::invalid_endpoint_for(e, err_field))?;

    let use_tls = control_ep.use_tls();
    let base = control_ep.resolve_base_url().await.map_err(|probe| {
        let endpoint = probe
            .host
            .as_deref()
            .map(|h| medical_core::types::endpoint_url(h, control_ep.port, use_tls))
            .unwrap_or_else(|| format!("port {}", control_ep.port));
        AppError::EndpointOffline {
            service: ServiceKind::AiProvider,
            endpoint,
            reason: probe.reason,
            provider_name: "Office server".into(),
        }
    })?;
    let host = extract_resolved_host(&base)?;
    Ok((base, host))
}

async fn fetch_remote_ai_capabilities(
    paired: &PairedConnection,
    bearer: Option<&str>,
    eps: &PairedEndpoints,
    config: &AppConfig,
    keys: &ProviderKeySnapshot,
) -> AppResult<RemoteAiCapabilities> {
    let (base, winning_host) = resolve_control_base(
        paired,
        bearer,
        config.allow_public_endpoint,
        provider_host_field(&config.ai_provider),
    )
    .await?;
    let client = build_no_redirect_ai_client_for_tls(paired.tls_fingerprint.as_deref())?;
    let bearer_clean = bearer.filter(|b| !b.is_empty());

    let mut req = client.get(format!("{base}/v1/ai/capabilities"));
    if let Some(token) = bearer_clean {
        req = req.bearer_auth(token);
    }
    let response = req.send().await.map_err(|e| AppError::EndpointOffline {
        service: ServiceKind::AiProvider,
        endpoint: base.clone(),
        reason: medical_core::preflight::classify_reqwest_error(&e)
            .unwrap_or(OfflineReason::ConnectionRefused),
        provider_name: "Office server".into(),
    })?;

    match response.status() {
        reqwest::StatusCode::OK => {
            let caps: AiCapabilities = response
                .json()
                .await
                .map_err(|_| AppError::ai_provider("Unexpected response from the office server"))?;
            tracing::debug!(
                schema_version = caps.schema_version,
                provider_count = caps.providers.len(),
                ocr_available = caps.ocr.available,
                "fetched remote AI capabilities"
            );
            let providers = caps
                .providers
                .into_iter()
                .map(|p| {
                    let (owned_by_pairing, adoptable_from_pairing) = AiProviderId::from_wire(&p.id)
                        .map(|id| {
                            ownership_flags(
                                paired,
                                bearer_clean,
                                eps,
                                config,
                                keys,
                                id,
                                p.proxy_port,
                            )
                        })
                        .unwrap_or((false, false));
                    RemoteAiProviderStatus {
                        id: p.id,
                        label: p.label,
                        proxy_port: p.proxy_port,
                        available: p.available,
                        active: p.active,
                        running: p.running,
                        owned_by_pairing,
                        adoptable_from_pairing,
                        models: p.models,
                    }
                })
                .collect();
            Ok(RemoteAiCapabilities {
                paired: true,
                active_uses_paired_server: true,
                uses_paired_server: true,
                legacy_server: false,
                server_label: paired.label.clone(),
                active_provider: caps.active_provider,
                default_model: caps.default_model,
                default_translation_model: caps.default_translation_model,
                providers,
                ocr: caps.ocr,
            })
        }
        reqwest::StatusCode::NOT_FOUND | reqwest::StatusCode::METHOD_NOT_ALLOWED => {
            legacy_ai_capabilities(
                &client,
                &base,
                &winning_host,
                paired,
                bearer_clean,
                eps,
                config,
                keys,
            )
            .await
        }
        reqwest::StatusCode::UNAUTHORIZED | reqwest::StatusCode::FORBIDDEN => {
            Err(AppError::ai_provider(AI_REPAIR_ERROR))
        }
        status if status.is_redirection() => Err(AppError::ai_provider(AI_REDIRECT_ERROR)),
        status => Err(AppError::ai_provider(format!(
            "The office server could not report its AI providers ({status})."
        ))),
    }
}

enum LegacyProxyProbe {
    NotAdvertised,
    Unauthorized,
    Redirect,
    Ok(Vec<AiModelCapability>),
    HttpError,
    Offline {
        reason: OfflineReason,
        endpoint: String,
    },
}

fn parse_legacy_models_response(body: &serde_json::Value) -> Vec<AiModelCapability> {
    body.get("data")
        .and_then(|d| d.as_array())
        .into_iter()
        .flatten()
        .filter_map(|entry| {
            let id = entry.get("id").and_then(|v| v.as_str())?.trim();
            if id.is_empty() {
                return None;
            }
            let model_type = entry
                .get("model_type")
                .and_then(|v| v.as_str())
                .map(str::to_string);
            if !is_chat_model_type(model_type.as_deref()) {
                return None;
            }
            let name = entry
                .get("name")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(id)
                .to_string();
            let clinical = !is_specialized_model(id);
            let ocr = is_ocr_model(id)
                || model_type
                    .as_deref()
                    .is_some_and(|t| t.eq_ignore_ascii_case("vlm"));
            Some(AiModelCapability {
                id: id.to_string(),
                name,
                model_type,
                clinical,
                ocr,
            })
        })
        .collect()
}

async fn probe_legacy_proxy_models(
    client: &reqwest::Client,
    host: &str,
    port: Option<u16>,
    bearer: Option<&str>,
    use_tls: bool,
) -> LegacyProxyProbe {
    let Some(port) = port.and_then(nonzero_port) else {
        return LegacyProxyProbe::NotAdvertised;
    };
    let endpoint = medical_core::types::endpoint_url(host, port, use_tls);
    let mut req = client.get(format!("{endpoint}/v1/models"));
    if let Some(token) = bearer {
        req = req.bearer_auth(token);
    }
    let response = match req.send().await {
        Ok(resp) => resp,
        Err(e) => {
            return LegacyProxyProbe::Offline {
                reason: medical_core::preflight::classify_reqwest_error(&e)
                    .unwrap_or(OfflineReason::ConnectionRefused),
                endpoint,
            };
        }
    };
    match response.status() {
        reqwest::StatusCode::OK => match response.json::<serde_json::Value>().await {
            Ok(json) => LegacyProxyProbe::Ok(parse_legacy_models_response(&json)),
            Err(_) => LegacyProxyProbe::HttpError,
        },
        reqwest::StatusCode::UNAUTHORIZED | reqwest::StatusCode::FORBIDDEN => {
            LegacyProxyProbe::Unauthorized
        }
        status if status.is_redirection() => LegacyProxyProbe::Redirect,
        _ => LegacyProxyProbe::HttpError,
    }
}

/// Secure v0.89.x fallback when `GET :11436/v1/ai/capabilities` returns 404/405.
///
/// Because Axum answers 404 for unknown routes BEFORE auth on v0.89.x, this
/// fallback explicitly probes bearer-gated `GET :11436/ports` (falling back to
/// `paired.ports` on pre-`/ports` 404/405) AND concurrently probes bearer-gated
/// `GET :<proxy_port>/v1/models` on advertised providers (all `Policy::none()`).
/// Any 401/403 fails with the re-pair error; any 3xx fails with redirect
/// refusal; if all probes fail offline (no authenticated 200), returns
/// `EndpointOffline`.
#[allow(clippy::too_many_arguments)]
async fn legacy_ai_capabilities(
    client: &reqwest::Client,
    base: &str,
    winning_host: &str,
    paired: &PairedConnection,
    bearer: Option<&str>,
    eps: &PairedEndpoints,
    config: &AppConfig,
    keys: &ProviderKeySnapshot,
) -> AppResult<RemoteAiCapabilities> {
    let mut ports_req = client.get(format!("{base}/ports"));
    if let Some(token) = bearer {
        ports_req = ports_req.bearer_auth(token);
    }
    let mut ports_auth_ok = false;
    let effective_ports: [Option<u16>; 3] = match ports_req.send().await {
        Ok(resp) => match resp.status() {
            reqwest::StatusCode::OK => {
                let parsed: medical_sharing::mdns::ServerPorts =
                    resp.json().await.map_err(|_| {
                        AppError::ai_provider("Unexpected response from the office server")
                    })?;
                ports_auth_ok = true;
                [
                    parsed.ollama.and_then(nonzero_port),
                    parsed.lmstudio.and_then(nonzero_port),
                    parsed.omlx.and_then(nonzero_port),
                ]
            }
            reqwest::StatusCode::UNAUTHORIZED | reqwest::StatusCode::FORBIDDEN => {
                return Err(AppError::ai_provider(AI_REPAIR_ERROR));
            }
            status if status.is_redirection() => {
                return Err(AppError::ai_provider(AI_REDIRECT_ERROR));
            }
            reqwest::StatusCode::NOT_FOUND | reqwest::StatusCode::METHOD_NOT_ALLOWED => {
                // Pre-`/ports` older server: fall back to saved pairing ports.
                [
                    nonzero_port(paired.ports.ollama),
                    paired.ports.lmstudio.and_then(nonzero_port),
                    paired.ports.omlx.and_then(nonzero_port),
                ]
            }
            status => {
                return Err(AppError::ai_provider(format!(
                    "The office server could not report its AI providers ({status})."
                )));
            }
        },
        Err(e) => {
            return Err(AppError::EndpointOffline {
                service: ServiceKind::AiProvider,
                endpoint: base.to_string(),
                reason: medical_core::preflight::classify_reqwest_error(&e)
                    .unwrap_or(OfflineReason::ConnectionRefused),
                provider_name: "Office server".into(),
            });
        }
    };

    let use_tls = paired.tls_fingerprint.is_some();
    let (ollama_probe, lmstudio_probe, omlx_probe) = tokio::join!(
        probe_legacy_proxy_models(client, winning_host, effective_ports[0], bearer, use_tls),
        probe_legacy_proxy_models(client, winning_host, effective_ports[1], bearer, use_tls),
        probe_legacy_proxy_models(client, winning_host, effective_ports[2], bearer, use_tls),
    );
    let probes = [ollama_probe, lmstudio_probe, omlx_probe];

    let mut advertised_count = 0usize;
    let mut ok_count = 0usize;
    let mut offline_count = 0usize;
    let mut first_offline: Option<(OfflineReason, String)> = None;

    for probe in &probes {
        match probe {
            LegacyProxyProbe::Unauthorized => {
                return Err(AppError::ai_provider(AI_REPAIR_ERROR));
            }
            LegacyProxyProbe::Redirect => {
                return Err(AppError::ai_provider(AI_REDIRECT_ERROR));
            }
            LegacyProxyProbe::NotAdvertised => {}
            LegacyProxyProbe::Ok(_) => {
                advertised_count += 1;
                ok_count += 1;
            }
            LegacyProxyProbe::HttpError => {
                advertised_count += 1;
            }
            LegacyProxyProbe::Offline { reason, endpoint } => {
                advertised_count += 1;
                offline_count += 1;
                if first_offline.is_none() {
                    first_offline = Some((*reason, endpoint.clone()));
                }
            }
        }
    }

    if (!ports_auth_ok && ok_count == 0)
        || (ports_auth_ok && advertised_count > 0 && offline_count == advertised_count)
    {
        let (reason, endpoint) =
            first_offline.unwrap_or((OfflineReason::ConnectionRefused, base.to_string()));
        return Err(AppError::EndpointOffline {
            service: ServiceKind::AiProvider,
            endpoint,
            reason,
            provider_name: "Office server".into(),
        });
    }

    let providers: Vec<RemoteAiProviderStatus> = AiProviderId::ALL
        .into_iter()
        .zip(effective_ports)
        .zip(probes)
        .map(|((id, proxy_port), probe)| {
            let (available, running, models) = match probe {
                LegacyProxyProbe::Ok(models) => (true, true, models),
                _ => (false, false, Vec::new()),
            };
            let (owned_by_pairing, adoptable_from_pairing) =
                ownership_flags(paired, bearer, eps, config, keys, id, proxy_port);
            RemoteAiProviderStatus {
                id: id.as_str().to_string(),
                label: id.display_name().to_string(),
                proxy_port,
                available,
                active: false,
                running,
                owned_by_pairing,
                adoptable_from_pairing,
                models,
            }
        })
        .collect();

    // Synthesize OCR capabilities from discovered models (configured_on_server = false).
    // Prefer an OCR-tagged model on the client's active provider if available.
    let find_ocr = |p: &RemoteAiProviderStatus| {
        if !p.available {
            return None;
        }
        p.models
            .iter()
            .find(|m| m.ocr)
            .map(|m| (p.id.clone(), m.id.clone()))
    };
    let ocr_match = providers
        .iter()
        .find(|p| p.id == config.ai_provider)
        .and_then(find_ocr)
        .or_else(|| providers.iter().find_map(find_ocr));

    let ocr = match ocr_match {
        Some((provider, default_model)) => OcrCapabilities {
            available: true,
            provider: Some(provider),
            default_model: Some(default_model),
            configured_on_server: false,
        },
        None => empty_ocr_capabilities(),
    };

    tracing::debug!(
        provider_count = providers.len(),
        available_count = ok_count,
        ocr_available = ocr.available,
        "synthesized legacy remote AI capabilities"
    );

    Ok(RemoteAiCapabilities {
        paired: true,
        active_uses_paired_server: true,
        uses_paired_server: true,
        legacy_server: true,
        server_label: paired.label.clone(),
        active_provider: String::new(),
        default_model: String::new(),
        default_translation_model: None,
        providers,
        ocr,
    })
}

/// Tri-state IPC argument for optional nullable string fields (e.g. `ocrModel`):
/// - JSON key absent => [`Self::Keep`] (leave persisted value unchanged)
/// - JSON key present with `null` => [`Self::Clear`] (clear persisted value to `None`)
/// - JSON key present with string => [`Self::Set`]
///
/// Plain `Option<Option<String>>` cannot distinguish absent vs `null` through
/// Tauri's `CommandItem::deserialize_option`, because `serde_json::Value::Null`
/// visits `None` at the outer `Option` rather than `Some(None)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OptionalStringPatch {
    Keep,
    Clear,
    Set(String),
}

impl OptionalStringPatch {
    pub(crate) fn from_json_field(
        body: &tauri::ipc::InvokeBody,
        command_name: &'static str,
        key: &'static str,
    ) -> Result<Self, serde_json::Error> {
        use serde::de::Error;
        match body {
            tauri::ipc::InvokeBody::Raw(_) => Err(serde_json::Error::custom(format!(
                "command {command_name} expected a value for key {key} but the IPC call used a bytes payload"
            ))),
            tauri::ipc::InvokeBody::Json(v) => match v.get(key) {
                None => Ok(Self::Keep),
                Some(serde_json::Value::Null) => Ok(Self::Clear),
                Some(serde_json::Value::String(s)) => Ok(Self::Set(s.clone())),
                Some(_) => Err(serde_json::Error::custom(format!(
                    "command {command_name} expected a string or null for key {key}"
                ))),
            },
        }
    }

    pub(crate) fn into_option(self) -> Option<Option<String>> {
        match self {
            Self::Keep => None,
            Self::Clear => Some(None),
            Self::Set(s) => Some(Some(s)),
        }
    }
}

impl<'de, R: tauri::Runtime> tauri::ipc::CommandArg<'de, R> for OptionalStringPatch {
    fn from_command(
        command: tauri::ipc::CommandItem<'de, R>,
    ) -> Result<Self, tauri::ipc::InvokeError> {
        Self::from_json_field(command.message.payload(), command.name, command.key)
            .map_err(|e| tauri::ipc::InvokeError::from(e.to_string()))
    }
}

/// Atomically adopt a provider served by the paired office server (e.g. a
/// late-arriving oMLX or LM Studio proxy) without transiently dropping pairing
/// ownership.
///
/// Refreshes `PairedConnection.ports` if needed, verifies the provider is
/// served by the paired server, updates `AppConfig` host/port/provider/model +
/// `{provider}_api_key`, bumps `ai_generation`, rebuilds live AI providers, and
/// returns the updated `AppConfig`.
#[tauri::command]
pub async fn use_paired_ai_provider(
    state: tauri::State<'_, AppState>,
    provider: AiProviderId,
    model: Option<String>,
    ocr_model: OptionalStringPatch,
    translation_model: OptionalStringPatch,
) -> AppResult<AppConfig> {
    use_paired_ai_provider_inner(
        &state,
        provider,
        model,
        ocr_model.into_option(),
        translation_model.into_option(),
    )
    .await
}

/// Testable core of [`use_paired_ai_provider`]: takes `&AppState`.
pub(crate) async fn use_paired_ai_provider_inner(
    state: &AppState,
    provider: AiProviderId,
    model: Option<String>,
    ocr_model: Option<Option<String>>,
    translation_model: Option<Option<String>>,
) -> AppResult<AppConfig> {
    // Phase 1: snapshot pairing identity under the settings lock (no network I/O).
    let (original, token, config) = {
        let _snapshot = medical_stt_providers::models::cohere_settings_lock().await;
        if state.sharing.read().await.is_some() {
            return Err(AppError::Config(
                "Cannot adopt a paired office server while Office Sharing is running on this machine."
                    .into(),
            ));
        }
        let original = state
            .pairing_cache
            .load_paired_connection()
            .await
            .ok_or_else(|| {
                AppError::Config("This machine is not paired with an office server.".into())
            })?;
        let token = state
            .pairing_cache
            .load_sharing_bearer()
            .await
            .filter(|t| !t.is_empty())
            .ok_or_else(|| AppError::ai_provider(AI_REPAIR_ERROR))?;
        let config = crate::commands::load_app_config(&state.db, "use paired AI provider").await?;
        (original, token, config)
    };

    // Phase 2: resolve reachable host + verify/refresh live ports over the
    // network WITHOUT holding `cohere_settings_lock`.
    let (base, winning_host) = resolve_control_base(
        &original,
        Some(&token),
        config.allow_public_endpoint,
        provider_host_field(provider.as_str()),
    )
    .await?;
    let client = build_no_redirect_ai_client_for_tls(original.tls_fingerprint.as_deref())?;
    let ports_resp = client
        .get(format!("{base}/ports"))
        .bearer_auth(&token)
        .send()
        .await
        .map_err(|e| AppError::EndpointOffline {
            service: ServiceKind::AiProvider,
            endpoint: base.clone(),
            reason: medical_core::preflight::classify_reqwest_error(&e)
                .unwrap_or(OfflineReason::ConnectionRefused),
            provider_name: "Office server".into(),
        })?;

    let mut next_ports = original.ports.clone();
    let live_proxy_port: Option<u16> = match ports_resp.status() {
        reqwest::StatusCode::OK => {
            let live: medical_sharing::mdns::ServerPorts = ports_resp
                .json()
                .await
                .map_err(|_| AppError::ai_provider("Unexpected response from the office server"))?;
            if let Some(p) = live.ollama.and_then(nonzero_port) {
                next_ports.ollama = p;
            }
            if let Some(p) = live.whisper.and_then(nonzero_port) {
                next_ports.whisper = p;
            }
            if let Some(p) = live.pairing.and_then(nonzero_port) {
                next_ports.pairing = p;
            }
            next_ports.lmstudio = live.lmstudio.and_then(nonzero_port).or(next_ports.lmstudio);
            next_ports.omlx = live.omlx.and_then(nonzero_port).or(next_ports.omlx);
            next_ports.vocab = live.vocab.and_then(nonzero_port).or(next_ports.vocab);
            match provider {
                AiProviderId::Ollama => live.ollama.and_then(nonzero_port),
                AiProviderId::LmStudio => live.lmstudio.and_then(nonzero_port),
                AiProviderId::Omlx => live.omlx.and_then(nonzero_port),
            }
        }
        reqwest::StatusCode::UNAUTHORIZED | reqwest::StatusCode::FORBIDDEN => {
            return Err(AppError::ai_provider(AI_REPAIR_ERROR));
        }
        status if status.is_redirection() => {
            return Err(AppError::ai_provider(AI_REDIRECT_ERROR));
        }
        reqwest::StatusCode::NOT_FOUND | reqwest::StatusCode::METHOD_NOT_ALLOWED => {
            // Pre-`/ports` older server: fall back to the ports persisted at pairing time.
            provider_paired_port(&original.ports, provider)
        }
        status => {
            return Err(AppError::ai_provider(format!(
                "The office server could not report its AI providers ({status})."
            )));
        }
    };

    let proxy_port = live_proxy_port.ok_or_else(|| {
        AppError::Config(format!(
            "The paired office server does not currently serve {}.",
            provider.display_name()
        ))
    })?;

    // Phase 3: atomically verify pairing unchanged, persist AppConfig +
    // keychain + PairedConnection.ports, bump `ai_generation`, and rebuild
    // live AI providers under `cohere_settings_lock`.
    let mutation = std::sync::Arc::new(medical_stt_providers::models::cohere_settings_lock().await);
    if state.sharing.read().await.is_some() {
        return Err(AppError::Config(
            "Cannot adopt a paired office server while Office Sharing is running on this machine."
                .into(),
        ));
    }
    let current_paired = state.pairing_cache.load_paired_connection().await;
    let current_token = state.pairing_cache.load_sharing_bearer().await;
    if current_paired.as_ref() != Some(&original)
        || current_token.as_deref() != Some(token.as_str())
    {
        return Err(AppError::Config(
            "Office server pairing changed while switching providers — please try again.".into(),
        ));
    }

    let mut next_paired = original.clone();
    next_paired.ports = next_ports;
    match provider {
        AiProviderId::Ollama => next_paired.ports.ollama = proxy_port,
        AiProviderId::LmStudio => next_paired.ports.lmstudio = Some(proxy_port),
        AiProviderId::Omlx => next_paired.ports.omlx = Some(proxy_port),
    }

    let db = state.db.clone();
    let keys = state.keys.clone();
    let ai_generation = state.ai_generation.clone();
    let worker_mutation = std::sync::Arc::clone(&mutation);
    let worker_next = next_paired.clone();
    let worker_original = original.clone();
    let worker_token = token.clone();
    let worker_host = canonical_paired_host(&original, &winning_host);

    let (mut updated_cfg, ai_handles) = tokio::task::spawn_blocking(move || -> AppResult<_> {
        let _mutation = worker_mutation;
        let conn = db.conn()?;
        let mut cfg = medical_db::settings::SettingsRepo::load_config(&conn)?;
        cfg.migrate();
        medical_core::endpoint_policy::validate_local_endpoint(
            &worker_host,
            cfg.allow_public_endpoint,
        )
        .map_err(|e| AppError::invalid_endpoint_for(e, provider_host_field(provider.as_str())))?;
        medical_core::endpoint_policy::validate_endpoint_pair(
            worker_next.lan.as_deref(),
            worker_next.tailscale.as_deref(),
            cfg.allow_public_endpoint,
        )
        .map_err(|e| AppError::invalid_endpoint_for(e, provider_host_field(provider.as_str())))?;

        let prior_cfg = cfg.clone();
        let slot = provider.api_key_slot();
        let prior_key = keys
            .get_key(slot)
            .map_err(|e| AppError::security_with_source(e.to_string(), e))?;

        cfg.ai_provider = provider.as_str().to_string();
        set_provider_host_port(&mut cfg, provider, worker_host, proxy_port);
        if let Some(m) = model {
            let trimmed = m.trim();
            if !trimmed.is_empty() {
                cfg.ai_model = trimmed.to_string();
            }
        }
        if let Some(ocr_opt) = ocr_model {
            cfg.ocr_model = ocr_opt.and_then(|s| {
                let trimmed = s.trim();
                (!trimmed.is_empty()).then(|| trimmed.to_string())
            });
        }
        if let Some(tr_opt) = translation_model {
            cfg.translation_model = tr_opt.and_then(|s| {
                let trimmed = s.trim();
                (!trimmed.is_empty()).then(|| trimmed.to_string())
            });
        }

        // Fence stale AI rebuilds before writing external state.
        ai_generation.fetch_add(1, std::sync::atomic::Ordering::SeqCst);

        let key_changed = prior_key.as_deref() != Some(worker_token.as_str());
        if key_changed {
            keys.store_key(slot, &worker_token)
                .map_err(|e| AppError::security_with_source(e.to_string(), e))?;
        }
        let restore_key = || {
            if key_changed {
                match &prior_key {
                    Some(prev) => {
                        let _ = keys.store_key(slot, prev);
                    }
                    None => {
                        let _ = keys.remove_key(slot);
                    }
                }
            }
        };

        if let Err(e) = medical_db::settings::SettingsRepo::save_config(&conn, &cfg) {
            restore_key();
            return Err(e.into());
        }
        if worker_next != worker_original
            && let Err(e) = pairing::persist_connection_metadata(&worker_next)
        {
            let _ = medical_db::settings::SettingsRepo::save_config(&conn, &prior_cfg);
            restore_key();
            return Err(e);
        }

        let eps = owned_paired_endpoints(&worker_next, Some(worker_token), &cfg, &keys);
        let mut ai_handles =
            crate::state::init_ai_providers(&cfg, Some(&keys), eps.ollama, eps.lmstudio, eps.omlx);
        ai_handles.registry.set_active(&cfg.ai_provider);
        Ok((cfg, ai_handles))
    })
    .await
    .map_err(crate::commands::join_err)??;

    if next_paired != original {
        state.pairing_cache.invalidate();
    }

    crate::commands::providers::publish_ai_locked(state, ai_handles, &mutation).await;

    tracing::info!(
        provider = provider.as_str(),
        proxy_port,
        "adopted paired office server AI provider"
    );
    crate::commands::settings::scrub_config_secrets(&mut updated_cfg);
    Ok(updated_cfg)
}

/// Test seam: a paired client whose remote STT is still the office server's
/// own proxy, with the pairing bearer in the keychain mock and its slot.
/// Callers hold [`test_app_data_guard`] for the whole test and finish with
/// [`test_unpair`].
#[cfg(test)]
pub(crate) async fn test_paired_client(
    lan: &str,
    tailscale: Option<&str>,
    port: u16,
) -> (AppState, crate::testutil::StringSecretMockGuard) {
    test_paired_client_with(lan, tailscale, port, true).await
}

/// As [`test_paired_client`], choosing whether the OPTIONAL manual key slot
/// mirrors the pairing bearer. The pair flow stores it; ownership does not
/// require it, so `false` is a legitimate paired client too.
#[cfg(test)]
pub(crate) async fn test_paired_client_with(
    lan: &str,
    tailscale: Option<&str>,
    port: u16,
    manual_key: bool,
) -> (AppState, crate::testutil::StringSecretMockGuard) {
    use crate::commands::generation::test_helpers::build_test_state_with_recording;
    use medical_core::types::settings::{AppConfig, SttMode};

    let strings =
        crate::testutil::StringSecretMockGuard::with_secrets(std::collections::HashMap::from([(
            medical_security::keychain::KEYCHAIN_SHARING_BEARER_ACCOUNT.into(),
            TEST_BEARER.into(),
        )]));
    let config = AppConfig {
        stt_mode: SttMode::Remote,
        stt_remote_host: lan.into(),
        stt_remote_port: port,
        ..Default::default()
    };
    let (state, _) = build_test_state_with_recording(config, "synthetic").await;
    pairing::persist_connection_metadata(&PairedConnection {
        lan: Some(lan.into()),
        tailscale: tailscale.map(str::to_string),
        ports: PairPorts {
            whisper: port,
            ..Default::default()
        },
        label: "office".into(),
        tls_fingerprint: None,
    })
    .expect("persist pairing");
    if manual_key {
        state
            .keys
            .store_key("stt_remote_api_key", TEST_BEARER)
            .expect("store bearer");
    }
    (state, strings)
}

/// Bearer used by [`test_paired_client`] — a synthetic fixture token.
#[cfg(test)]
pub(crate) const TEST_BEARER: &str = "pairing-token";

/// Test seam: forget the pairing written by [`test_paired_client`].
#[cfg(test)]
pub(crate) fn test_unpair() {
    let path = paired_connection_path().expect("paired connection path");
    if path.exists() {
        std::fs::remove_file(path).expect("remove pairing");
    }
    crate::state::invalidate_pairing_cache();
}

/// The app's sharing persistence directory. Single source of truth —
/// previously derived independently in three places.
pub(super) fn app_data_dir() -> AppResult<std::path::PathBuf> {
    // Test seam: the pairing command tests redirect this to a tempdir so
    // they never touch the developer's real app-data directory. Set via
    // [`set_test_app_data_dir`] under `#[cfg(test)]` only.
    #[cfg(test)]
    if let Some(dir) = test_app_data_dir() {
        return Ok(dir);
    }
    let app_data = dirs::data_dir()
        .ok_or_else(|| AppError::Other("no app data dir".into()))?
        .join("rust-medical-assistant");
    std::fs::create_dir_all(&app_data)?;
    Ok(app_data)
}

pub(super) fn paired_connection_path() -> AppResult<std::path::PathBuf> {
    Ok(app_data_dir()?.join("sharing-paired.json"))
}

/// Persisted "this machine is the office server" config. Written when the
/// user clicks Start sharing, removed when they Stop sharing — NOT when the
/// app quits (quit-time sharing stops kill the whisper child but keep this
/// file, so office-server mode auto-resumes on the next launch). The presence
/// of this file at app startup is what triggers auto-resume.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServerConfig {
    /// Schema version. Bumped if/when fields are added so older installs
    /// can choose to ignore unrecognised configs rather than panic.
    #[serde(default = "default_server_config_version")]
    pub version: u32,
    pub friendly_name: String,
}

fn default_server_config_version() -> u32 {
    1
}

pub fn server_config_path() -> AppResult<std::path::PathBuf> {
    // Test seam, same pattern as `load_paired_connection`: once any test in
    // this binary opts in, marker writes/deletes land in the shared tempdir
    // instead of the developer's real app-data (whose live marker may be
    // the persisted server role of a concurrently running app instance).
    #[cfg(test)]
    if let Some(dir) = test_app_data_dir() {
        return Ok(dir.join("sharing-server.json"));
    }
    Ok(app_data_dir()?.join("sharing-server.json"))
}

pub(super) fn write_server_config(cfg: &ServerConfig) -> AppResult<()> {
    let path = server_config_path()?;
    let json = serde_json::to_string(cfg)?;
    std::fs::write(&path, json)?;
    Ok(())
}

/// Idempotently delete the persisted server config. Missing file is not an
/// error — Stop sharing should always succeed in clearing the auto-resume.
pub(super) fn delete_server_config() {
    if let Ok(path) = server_config_path() {
        let _ = std::fs::remove_file(&path);
    }
}

#[derive(Debug, Serialize)]
pub struct ClientDto {
    pub id: i64,
    pub label: String,
}

/// Test-only override for [`app_data_dir`]: a leaked tempdir shared by all
/// tests in this binary. Pairing tests opt in on first use so they never
/// touch the developer's real app-data directory; also serializes the
/// tests that write `sharing-paired.json` (they hold this mutex for their
/// duration).
#[cfg(test)]
pub(crate) fn test_app_data_dir() -> Option<std::path::PathBuf> {
    use std::sync::OnceLock;
    static DIR: OnceLock<std::path::PathBuf> = OnceLock::new();
    Some(
        DIR.get_or_init(|| {
            // keep() detaches the dir from the TempDir guard so it
            // survives for the life of the test binary.
            tempfile::tempdir().expect("test app-data tempdir").keep()
        })
        .clone(),
    )
}

/// Guard that serializes tests relying on [`test_app_data_dir`]. Hold it
/// for the duration of a test that reads/writes the paired-connection
/// file. Async-aware because the guarded tests are `#[tokio::test]`s.
#[cfg(test)]
pub(crate) async fn test_app_data_guard() -> tokio::sync::MutexGuard<'static, ()> {
    use std::sync::OnceLock;
    static SERIALIZE: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();
    SERIALIZE
        .get_or_init(|| tokio::sync::Mutex::new(()))
        .lock()
        .await
}

#[cfg(test)]
mod remote_stt_capabilities_tests {
    use super::*;
    use crate::commands::generation::test_helpers::build_test_state_with_recording;
    use crate::testutil::StringSecretMockGuard;
    use medical_core::types::settings::{AppConfig, LocalSttEngine, SttMode};
    use wiremock::matchers::{header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::{TEST_BEARER, test_paired_client, test_paired_client_with};

    const BEARER: &str = TEST_BEARER;

    fn paired(lan: &str, tailscale: Option<&str>, port: u16) -> PairedConnection {
        PairedConnection {
            lan: Some(lan.into()),
            tailscale: tailscale.map(str::to_string),
            ports: PairPorts {
                whisper: port,
                ..Default::default()
            },
            label: "office".into(),
            tls_fingerprint: None,
        }
    }

    fn row(
        engine: LocalSttEngine,
        model: &str,
        available: bool,
        active: bool,
        running: bool,
    ) -> medical_sharing::SttEngineCapability {
        medical_sharing::SttEngineCapability::new(engine, model, available, active, running)
    }

    fn document() -> serde_json::Value {
        serde_json::json!({
            "active_engine": "whisper",
            "engines": [
                {"id": "whisper", "label": "Whisper", "model": "large-v3-turbo",
                 "available": true, "active": true, "running": true},
                {"id": "cohere", "label": "Cohere Transcribe 2.0", "model": "cohere-transcribe-2.0",
                 "available": true, "active": false, "running": false}
            ]
        })
    }

    /// SC-1: the engines arrive over the pairing's own endpoint with the
    /// stored bearer — no host, port or key was typed in by the user.
    #[tokio::test]
    async fn paired_capabilities_are_fetched_with_the_stored_bearer() {
        let _serial = test_app_data_guard().await;
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/stt/capabilities"))
            .and(header("authorization", format!("Bearer {BEARER}")))
            .respond_with(ResponseTemplate::new(200).set_body_json(document()))
            .expect(1)
            .mount(&server)
            .await;
        let (state, _strings) =
            test_paired_client("127.0.0.1", None, server.address().port()).await;

        let caps = remote_stt_capabilities(&state).await.unwrap();
        assert_eq!(
            caps,
            RemoteSttCapabilities {
                uses_paired_server: true,
                legacy_server: false,
                active_engine: "whisper".into(),
                engines: vec![
                    row(LocalSttEngine::Whisper, "large-v3-turbo", true, true, true),
                    row(
                        LocalSttEngine::Cohere,
                        "cohere-transcribe-2.0",
                        true,
                        false,
                        false
                    ),
                ],
            }
        );
        test_unpair();
    }

    /// A redirect is not the paired server. The paired endpoint is the only
    /// destination ever approved, so discovery must refuse to follow one —
    /// and must never trust a document fetched from somewhere else.
    #[tokio::test]
    async fn discovery_never_follows_a_redirect() {
        let _serial = test_app_data_guard().await;
        let elsewhere = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_json(document()))
            .expect(0)
            .mount(&elsewhere)
            .await;
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/stt/capabilities"))
            .respond_with(ResponseTemplate::new(302).insert_header(
                "Location",
                format!("{}/v1/stt/capabilities", elsewhere.uri()),
            ))
            .mount(&server)
            .await;
        let (state, _strings) =
            test_paired_client("127.0.0.1", None, server.address().port()).await;

        let err = remote_stt_capabilities(&state)
            .await
            .expect_err("a redirect is not the paired server's answer");
        assert!(err.to_string().contains("redirect"), "{err}");
        elsewhere.verify().await;
        test_unpair();
    }

    /// The legacy `/v1/models` fallback gets the same refusal.
    #[tokio::test]
    async fn legacy_discovery_never_follows_a_redirect_either() {
        let _serial = test_app_data_guard().await;
        let elsewhere = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("x-ferriscribe-stt-engine", "whisper")
                    .set_body_json(serde_json::json!({"data": [{"id": "large-v3-turbo"}]})),
            )
            .expect(0)
            .mount(&elsewhere)
            .await;
        let server = MockServer::start().await;
        // No capability route: an old server answers 404, then redirects the
        // model listing.
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(
                ResponseTemplate::new(302)
                    .insert_header("Location", format!("{}/v1/models", elsewhere.uri())),
            )
            .mount(&server)
            .await;
        let (state, _strings) =
            test_paired_client("127.0.0.1", None, server.address().port()).await;

        assert!(
            remote_stt_capabilities(&state).await.is_err(),
            "a redirected model listing is not the paired server's answer"
        );
        elsewhere.verify().await;
        test_unpair();
    }

    /// The paired Test Connection goes through this command, and the
    /// optional manual key slot may legitimately be EMPTY. It must then
    /// still authenticate — with the pairing's stored bearer, never with a
    /// manual key — exactly as the office proxy requires.
    #[tokio::test]
    async fn the_paired_test_authenticates_without_any_manual_key() {
        let _serial = test_app_data_guard().await;
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/stt/capabilities"))
            .and(header("authorization", format!("Bearer {BEARER}")))
            .respond_with(ResponseTemplate::new(200).set_body_json(document()))
            .expect(1)
            .mount(&server)
            .await;
        // What the office proxy does to a request carrying no bearer.
        Mock::given(method("GET"))
            .and(path("/v1/stt/capabilities"))
            .respond_with(
                ResponseTemplate::new(401).insert_header("x-auth-reason", "missing-bearer"),
            )
            .expect(0)
            .mount(&server)
            .await;
        let (state, _strings) =
            test_paired_client_with("127.0.0.1", None, server.address().port(), false).await;
        assert_eq!(
            state.keys.get_key("stt_remote_api_key").unwrap(),
            None,
            "precondition: the optional manual key slot is empty"
        );

        let capabilities = remote_stt_capabilities(&state)
            .await
            .expect("authenticated by the pairing's bearer alone");
        assert!(capabilities.uses_paired_server);
        server.verify().await;
        test_unpair();
    }

    /// A pairing the server no longer recognizes is an error to act on —
    /// never a "Connected".
    #[tokio::test]
    async fn an_unrecognized_pairing_bearer_is_not_reported_as_connected() {
        let _serial = test_app_data_guard().await;
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/stt/capabilities"))
            .and(header("authorization", "Bearer the-token-the-server-knows"))
            .respond_with(ResponseTemplate::new(200).set_body_json(document()))
            .expect(0)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/v1/stt/capabilities"))
            .respond_with(
                ResponseTemplate::new(401).insert_header("x-auth-reason", "unknown-token"),
            )
            .mount(&server)
            .await;
        let (state, _strings) =
            test_paired_client("127.0.0.1", None, server.address().port()).await;

        let err = remote_stt_capabilities(&state)
            .await
            .expect_err("the server does not know this client's bearer");
        assert!(err.to_string().contains("re-pair"), "{err}");
        server.verify().await;
        test_unpair();
    }

    /// SC-7: a custom Host/Port/key override is the user's own server. It is
    /// never contacted with the pairing's bearer, and the UI is told so.
    #[tokio::test]
    async fn a_custom_override_is_reported_without_contacting_any_server() {
        let _serial = test_app_data_guard().await;
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_json(document()))
            .expect(0)
            .mount(&server)
            .await;
        let port = server.address().port();
        let _strings = StringSecretMockGuard::with_secrets(std::collections::HashMap::from([(
            medical_security::keychain::KEYCHAIN_SHARING_BEARER_ACCOUNT.into(),
            BEARER.into(),
        )]));
        let custom = AppConfig {
            stt_mode: SttMode::Remote,
            stt_remote_host: "localhost".into(),
            stt_remote_port: port,
            ..Default::default()
        };
        let (state, _) = build_test_state_with_recording(custom, "synthetic").await;
        pairing::persist_connection_metadata(&paired("127.0.0.1", None, port)).unwrap();
        state.keys.store_key("stt_remote_api_key", BEARER).unwrap();

        assert_eq!(
            remote_stt_capabilities(&state).await.unwrap(),
            RemoteSttCapabilities::default(),
            "a typed-in host is not the paired server"
        );
        server.verify().await;

        // Not paired at all: same answer, still no request.
        test_unpair();
        assert_eq!(
            remote_stt_capabilities(&state).await.unwrap(),
            RemoteSttCapabilities::default()
        );
        server.verify().await;
    }

    /// SC-1: the office is unreachable on its LAN address, so the same
    /// request goes out over Tailscale — with the same bearer.
    #[tokio::test]
    async fn an_unreachable_lan_address_falls_back_to_tailscale() {
        let _serial = test_app_data_guard().await;
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/stt/capabilities"))
            .and(header("authorization", format!("Bearer {BEARER}")))
            .respond_with(ResponseTemplate::new(200).set_body_json(document()))
            .expect(1)
            .mount(&server)
            .await;
        let port = server.address().port();
        // Nothing listens on the LAN address's port; Tailscale is the mock.
        let (state, _strings) = test_paired_client("127.0.0.2", Some("127.0.0.1"), port).await;

        let caps = remote_stt_capabilities(&state).await.unwrap();
        assert!(caps.uses_paired_server);
        assert_eq!(caps.active_engine, "whisper");
        test_unpair();
    }

    /// SC-8: a v0.88.x server has no capability route. Its 404 falls back to
    /// the model listing and engine header — read-only, with a flag so the
    /// UI can say the server is older.
    #[tokio::test]
    async fn a_legacy_server_falls_back_to_its_model_listing_and_engine_header() {
        let _serial = test_app_data_guard().await;
        let server = MockServer::start().await;
        // No `/v1/stt/capabilities` mock: wiremock answers 404, as an old
        // server's proxy does for a route its engine does not implement.
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .and(header("authorization", format!("Bearer {BEARER}")))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("x-ferriscribe-stt-engine", "cohere")
                    .set_body_json(serde_json::json!({
                        "object": "list",
                        "data": [{"id": "cohere-transcribe-2.0-nano", "owned_by": "cohere"}]
                    })),
            )
            .expect(1)
            .mount(&server)
            .await;
        let (state, _strings) =
            test_paired_client("127.0.0.1", None, server.address().port()).await;

        assert_eq!(
            remote_stt_capabilities(&state).await.unwrap(),
            RemoteSttCapabilities {
                uses_paired_server: true,
                legacy_server: true,
                active_engine: "cohere".into(),
                engines: vec![
                    row(LocalSttEngine::Whisper, "", false, false, false),
                    row(
                        LocalSttEngine::Cohere,
                        "cohere-transcribe-2.0-nano",
                        true,
                        true,
                        true
                    ),
                ],
            }
        );
        test_unpair();
    }

    /// An offline office is an offline error (the existing dialog owns it);
    /// a server that no longer knows this client says to re-pair. Neither
    /// is reported as an engine list.
    #[tokio::test]
    async fn offline_and_unrecognised_servers_are_errors_not_engine_lists() {
        let _serial = test_app_data_guard().await;
        let closed = {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            drop(listener);
            port
        };
        let (state, _strings) = test_paired_client("127.0.0.1", None, closed).await;
        let err = remote_stt_capabilities(&state).await.unwrap_err();
        assert!(
            matches!(err, AppError::EndpointOffline { .. }),
            "an unreachable office is an offline error: {err:?}"
        );
        test_unpair();

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/stt/capabilities"))
            .respond_with(
                ResponseTemplate::new(401).insert_header("x-auth-reason", "unknown-token"),
            )
            .mount(&server)
            .await;
        let (state, _strings) =
            test_paired_client("127.0.0.1", None, server.address().port()).await;
        let err = remote_stt_capabilities(&state).await.unwrap_err();
        assert!(
            err.to_string().contains("re-pair"),
            "an orphaned pairing says to re-pair: {err}"
        );
        test_unpair();
    }

    /// The bearer only ever travels to a host the endpoint policy approved —
    /// the same gate the provider applies at construction. A TEST-NET-3
    /// literal classifies as public without any name resolution.
    #[tokio::test]
    async fn an_unapproved_public_host_never_receives_the_bearer() {
        let _serial = test_app_data_guard().await;
        let (state, _strings) = test_paired_client("203.0.113.10", None, 8081).await;
        let err = remote_stt_capabilities(&state).await.unwrap_err();
        assert!(
            err.to_string().contains("203.0.113.10"),
            "the policy refusal names the host: {err}"
        );
        test_unpair();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn server_config_round_trips_through_json() {
        let cfg = ServerConfig {
            version: 1,
            friendly_name: "Clinic Server".into(),
        };
        let json = serde_json::to_string(&cfg).unwrap();
        let back: ServerConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(back.version, 1);
        assert_eq!(back.friendly_name, "Clinic Server");
    }

    #[test]
    fn server_config_defaults_version_when_missing() {
        // An older install (or hand-edited file) might lack `version`. We
        // accept it and default to 1 so we don't reject our own writes.
        let json = r#"{"friendly_name":"Old Format"}"#;
        let back: ServerConfig = serde_json::from_str(json).unwrap();
        assert_eq!(back.version, 1);
        assert_eq!(back.friendly_name, "Old Format");
    }

    #[test]
    fn write_then_delete_server_config_is_idempotent() {
        // `server_config_path` routes through the cfg(test) app-data seam,
        // so this writes the shared test tempdir — never the developer's
        // real app-data. Snapshot/restore stays as belt-and-braces for a
        // hand-run variant against a different path.
        let path = match server_config_path() {
            Ok(p) => p,
            Err(_) => return, // headless / sandboxed env without data_dir — nothing to test
        };
        let saved = std::fs::read(&path).ok();

        // Ensure clean slate.
        let _ = std::fs::remove_file(&path);
        delete_server_config(); // idempotent — file already missing

        // Write, confirm, then delete twice.
        write_server_config(&ServerConfig {
            version: 1,
            friendly_name: "Test".into(),
        })
        .expect("write should succeed");
        assert!(path.exists(), "config should exist after write");
        delete_server_config();
        assert!(!path.exists(), "config should be gone after delete");
        delete_server_config(); // second delete is a no-op

        // Restore prior state if any.
        if let Some(bytes) = saved {
            std::fs::write(&path, bytes).ok();
        }
    }
}

#[cfg(test)]
mod remote_ai_capabilities_tests {
    use super::*;
    use crate::commands::generation::test_helpers::build_test_state_with_recording;
    use crate::testutil::StringSecretMockGuard;
    use medical_core::types::settings::{AiProviderId, AppConfig};
    use wiremock::matchers::{header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    const BEARER: &str = TEST_BEARER;

    fn closed_port() -> u16 {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        drop(l);
        port
    }

    fn ai_capabilities_doc(ollama_port: u16, omlx_port: u16) -> serde_json::Value {
        serde_json::json!({
            "schema_version": 1,
            "active_provider": "omlx",
            "default_model": "Qwen3-32B",
            "default_translation_model": "Qwen3-4B",
            "providers": [
                {
                    "id": "ollama",
                    "label": "Ollama",
                    "proxy_port": ollama_port,
                    "available": true,
                    "active": false,
                    "running": true,
                    "models": [
                        {"id": "llama3:8b", "name": "llama3:8b", "clinical": true, "ocr": false}
                    ]
                },
                {
                    "id": "lmstudio",
                    "label": "LM Studio",
                    "available": false,
                    "active": false,
                    "running": false,
                    "models": []
                },
                {
                    "id": "omlx",
                    "label": "oMLX",
                    "proxy_port": omlx_port,
                    "available": true,
                    "active": true,
                    "running": true,
                    "models": [
                        {"id": "Qwen3-32B", "name": "Qwen3-32B", "model_type": "llm", "clinical": true, "ocr": false},
                        {"id": "GLM-OCR-bf16", "name": "GLM-OCR-bf16", "model_type": "vlm", "clinical": false, "ocr": true}
                    ]
                }
            ],
            "ocr": {
                "available": true,
                "provider": "omlx",
                "default_model": "GLM-OCR-bf16",
                "configured_on_server": true
            }
        })
    }

    async fn paired_ai_state(
        lan: &str,
        tailscale: Option<&str>,
        ports: PairPorts,
        config: AppConfig,
        store_slots: &[&str],
    ) -> (AppState, StringSecretMockGuard) {
        let strings = StringSecretMockGuard::with_secrets(std::collections::HashMap::from([(
            medical_security::keychain::KEYCHAIN_SHARING_BEARER_ACCOUNT.into(),
            BEARER.into(),
        )]));
        let (state, _) = build_test_state_with_recording(config, "synthetic").await;
        pairing::persist_connection_metadata(&PairedConnection {
            lan: Some(lan.into()),
            tailscale: tailscale.map(str::to_string),
            ports,
            label: "Clinic Mac".into(),
            tls_fingerprint: None,
        })
        .expect("persist pairing");
        for slot in store_slots {
            state.keys.store_key(slot, BEARER).expect("store bearer");
        }
        (state, strings)
    }

    #[tokio::test]
    async fn paired_ai_capabilities_fetched_with_bearer_and_ownership_flags() {
        let _serial = test_app_data_guard().await;
        let control = MockServer::start().await;
        let pairing_port = control.address().port();
        Mock::given(method("GET"))
            .and(path("/v1/ai/capabilities"))
            .and(header("authorization", format!("Bearer {BEARER}")))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(ai_capabilities_doc(11435, 8001)),
            )
            .expect(1)
            .mount(&control)
            .await;

        // Client paired to Ollama; oMLX booted later (still at untouched default
        // localhost:8000 -> adoptable_from_pairing = true); LM Studio customized
        // to another machine -> adoptable_from_pairing = false.
        let config = AppConfig {
            ai_provider: "ollama".into(),
            ollama_host: "127.0.0.1".into(),
            ollama_port: 11435,
            lmstudio_host: "192.168.1.99".into(),
            lmstudio_port: 1234,
            omlx_host: "localhost".into(),
            omlx_port: 8000,
            ..Default::default()
        };
        let ports = PairPorts {
            ollama: 11435,
            whisper: 8081,
            pairing: pairing_port,
            lmstudio: None,
            omlx: None,
            vocab: None,
        };
        let (state, _strings) =
            paired_ai_state("127.0.0.1", None, ports, config, &["ollama_api_key"]).await;

        let caps = remote_ai_capabilities(&state).await.expect("capabilities");
        assert!(caps.paired);
        assert!(caps.active_uses_paired_server);
        assert!(caps.uses_paired_server);
        assert!(!caps.legacy_server);
        assert_eq!(caps.server_label, "Clinic Mac");
        assert_eq!(caps.active_provider, "omlx");
        assert_eq!(caps.default_model, "Qwen3-32B");
        assert_eq!(caps.default_translation_model.as_deref(), Some("Qwen3-4B"));
        assert!(caps.ocr.available);
        assert_eq!(caps.ocr.provider.as_deref(), Some("omlx"));
        assert_eq!(caps.ocr.default_model.as_deref(), Some("GLM-OCR-bf16"));
        assert!(caps.ocr.configured_on_server);

        let ollama = caps.providers.iter().find(|p| p.id == "ollama").unwrap();
        assert!(ollama.owned_by_pairing);
        assert!(!ollama.adoptable_from_pairing);

        let omlx = caps.providers.iter().find(|p| p.id == "omlx").unwrap();
        assert!(!omlx.owned_by_pairing);
        assert!(
            omlx.adoptable_from_pairing,
            "late-arriving oMLX with untouched local default must be adoptable"
        );

        let lm = caps.providers.iter().find(|p| p.id == "lmstudio").unwrap();
        assert!(!lm.owned_by_pairing);
        assert!(!lm.adoptable_from_pairing);

        control.verify().await;
        test_unpair();
    }

    /// Strict SC-7: when active provider is custom-overridden (or unpaired),
    /// ZERO network calls are made and the pairing bearer is never sent.
    #[tokio::test]
    async fn ai_capabilities_custom_override_makes_zero_network_calls_sc7() {
        let _serial = test_app_data_guard().await;
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200))
            .expect(0)
            .mount(&server)
            .await;

        let config = AppConfig {
            ai_provider: "lmstudio".into(),
            // Ollama is still owned by pairing, but active LM Studio is custom host!
            ollama_host: "127.0.0.1".into(),
            ollama_port: 11435,
            lmstudio_host: "localhost".into(),
            lmstudio_port: 1234,
            ..Default::default()
        };
        let ports = PairPorts {
            ollama: 11435,
            whisper: 8081,
            pairing: server.address().port(),
            lmstudio: Some(1235),
            omlx: None,
            vocab: None,
        };
        let (state, _strings) =
            paired_ai_state("127.0.0.1", None, ports, config, &["ollama_api_key"]).await;

        let caps = remote_ai_capabilities(&state).await.expect("sc7 zero net");
        assert!(caps.paired);
        assert!(!caps.active_uses_paired_server);
        assert!(!caps.uses_paired_server);
        assert!(!caps.legacy_server);
        assert_eq!(caps.server_label, "Clinic Mac");
        let ollama = caps.providers.iter().find(|p| p.id == "ollama").unwrap();
        assert!(ollama.owned_by_pairing);
        let lm = caps.providers.iter().find(|p| p.id == "lmstudio").unwrap();
        assert!(!lm.owned_by_pairing);
        assert!(lm.adoptable_from_pairing);
        server.verify().await;

        // Unpaired: returns default with zero network calls.
        test_unpair();
        let unpaired = remote_ai_capabilities(&state).await.expect("unpaired");
        assert_eq!(unpaired, RemoteAiCapabilities::default());
        server.verify().await;
    }

    #[tokio::test]
    async fn ai_capabilities_lan_unreachable_falls_back_to_tailscale() {
        let _serial = test_app_data_guard().await;
        let tailscale_srv = MockServer::start().await;
        let port = tailscale_srv.address().port();
        Mock::given(method("GET"))
            .and(path("/v1/ai/capabilities"))
            .and(header("authorization", format!("Bearer {BEARER}")))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(ai_capabilities_doc(11435, 8001)),
            )
            .expect(1)
            .mount(&tailscale_srv)
            .await;

        let config = AppConfig {
            ai_provider: "ollama".into(),
            ollama_host: "127.0.0.1".into(),
            ollama_port: 11435,
            ..Default::default()
        };
        let ports = PairPorts {
            ollama: 11435,
            whisper: 8081,
            pairing: port,
            lmstudio: None,
            omlx: None,
            vocab: None,
        };
        // Dead LAN IP 127.0.0.2 -> falls back to Tailscale 127.0.0.1
        let (state, _strings) =
            paired_ai_state("127.0.0.2", Some("127.0.0.1"), ports, config, &[]).await;

        let caps = remote_ai_capabilities(&state).await.expect("tailscale ok");
        assert!(caps.uses_paired_server);
        assert_eq!(caps.active_provider, "omlx");
        tailscale_srv.verify().await;
        test_unpair();
    }

    #[tokio::test]
    async fn ai_capabilities_refuses_redirects_and_surfaces_401_repair() {
        let _serial = test_app_data_guard().await;
        let elsewhere = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200))
            .expect(0)
            .mount(&elsewhere)
            .await;
        let control = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/ai/capabilities"))
            .respond_with(ResponseTemplate::new(302).insert_header(
                "Location",
                format!("{}/v1/ai/capabilities", elsewhere.uri()),
            ))
            .mount(&control)
            .await;

        let config = AppConfig {
            ai_provider: "ollama".into(),
            ollama_host: "127.0.0.1".into(),
            ollama_port: 11435,
            ..Default::default()
        };
        let ports = PairPorts {
            ollama: 11435,
            whisper: 8081,
            pairing: control.address().port(),
            lmstudio: None,
            omlx: None,
            vocab: None,
        };
        let (state, _strings) =
            paired_ai_state("127.0.0.1", None, ports, config.clone(), &[]).await;
        let err = remote_ai_capabilities(&state).await.unwrap_err();
        assert!(err.to_string().contains("redirect"), "{err}");
        elsewhere.verify().await;
        test_unpair();

        let auth_fail = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/ai/capabilities"))
            .respond_with(ResponseTemplate::new(401))
            .mount(&auth_fail)
            .await;
        let ports_401 = PairPorts {
            ollama: 11435,
            whisper: 8081,
            pairing: auth_fail.address().port(),
            lmstudio: None,
            omlx: None,
            vocab: None,
        };
        let (state, _strings) = paired_ai_state("127.0.0.1", None, ports_401, config, &[]).await;
        let err = remote_ai_capabilities(&state).await.unwrap_err();
        assert!(err.to_string().contains("re-pair"), "{err}");
        test_unpair();
    }

    #[tokio::test]
    async fn ai_capabilities_legacy_v089_404_fallback_probes_ports_and_proxies() {
        let _serial = test_app_data_guard().await;
        let control = MockServer::start().await;
        let omlx_proxy = MockServer::start().await;
        let omlx_port = omlx_proxy.address().port();

        // /v1/ai/capabilities is 404 (not mounted), /ports returns 200 with bearer.
        Mock::given(method("GET"))
            .and(path("/ports"))
            .and(header("authorization", format!("Bearer {BEARER}")))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "ollama": null,
                "whisper": 8081,
                "pairing": control.address().port(),
                "lmstudio": null,
                "omlx": omlx_port
            })))
            .expect(1)
            .mount(&control)
            .await;

        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .and(header("authorization", format!("Bearer {BEARER}")))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "data": [
                    {"id": "Qwen3-32B", "model_type": "llm"},
                    {"id": "GLM-OCR-bf16", "model_type": "vlm"},
                    {"id": "bge-large", "model_type": "embedding"}
                ]
            })))
            .expect(1)
            .mount(&omlx_proxy)
            .await;

        let config = AppConfig {
            ai_provider: "omlx".into(),
            omlx_host: "127.0.0.1".into(),
            omlx_port,
            ..Default::default()
        };
        let ports = PairPorts {
            ollama: 11435,
            whisper: 8081,
            pairing: control.address().port(),
            lmstudio: None,
            omlx: Some(omlx_port),
            vocab: None,
        };
        let (state, _strings) =
            paired_ai_state("127.0.0.1", None, ports, config, &["omlx_api_key"]).await;

        let caps = remote_ai_capabilities(&state).await.expect("legacy ok");
        assert!(caps.paired);
        assert!(caps.uses_paired_server);
        assert!(caps.legacy_server);
        assert_eq!(caps.active_provider, "");
        assert_eq!(caps.default_model, "");
        assert!(!caps.ocr.configured_on_server);
        assert!(caps.ocr.available);
        assert_eq!(caps.ocr.provider.as_deref(), Some("omlx"));
        assert_eq!(caps.ocr.default_model.as_deref(), Some("GLM-OCR-bf16"));

        let omlx = caps.providers.iter().find(|p| p.id == "omlx").unwrap();
        assert!(omlx.available && omlx.running);
        // Embedding model must be filtered out; clinical and ocr flags set truthfully.
        assert_eq!(omlx.models.len(), 2);
        assert!(
            omlx.models
                .iter()
                .any(|m| m.id == "Qwen3-32B" && m.clinical && !m.ocr)
        );
        assert!(
            omlx.models
                .iter()
                .any(|m| m.id == "GLM-OCR-bf16" && !m.clinical && m.ocr)
        );

        control.verify().await;
        omlx_proxy.verify().await;
        test_unpair();
    }

    #[tokio::test]
    async fn ai_capabilities_legacy_v089_401_3xx_and_offline_fail_closed() {
        let _serial = test_app_data_guard().await;

        // 1. /v1/ai/capabilities -> 404, /ports -> 401 => re-pair error.
        let control_401 = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/ports"))
            .respond_with(ResponseTemplate::new(401))
            .mount(&control_401)
            .await;
        let cfg_base = AppConfig {
            ai_provider: "ollama".into(),
            ollama_host: "127.0.0.1".into(),
            ollama_port: 11435,
            ..Default::default()
        };
        let ports_401 = PairPorts {
            ollama: 11435,
            whisper: 8081,
            pairing: control_401.address().port(),
            lmstudio: None,
            omlx: None,
            vocab: None,
        };
        let (state, _s) =
            paired_ai_state("127.0.0.1", None, ports_401, cfg_base.clone(), &[]).await;
        let err = remote_ai_capabilities(&state).await.unwrap_err();
        assert!(err.to_string().contains("re-pair"), "{err}");
        test_unpair();

        // 2. Pre-/ports server (/ports -> 404) + proxy returns 302 => redirect refusal.
        let control_404 = MockServer::start().await;
        let proxy_302 = MockServer::start().await;
        let elsewhere = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200))
            .expect(0)
            .mount(&elsewhere)
            .await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(
                ResponseTemplate::new(302)
                    .insert_header("Location", format!("{}/v1/models", elsewhere.uri())),
            )
            .mount(&proxy_302)
            .await;
        let cfg_302 = AppConfig {
            ai_provider: "ollama".into(),
            ollama_host: "127.0.0.1".into(),
            ollama_port: proxy_302.address().port(),
            ..Default::default()
        };
        let ports_302 = PairPorts {
            ollama: proxy_302.address().port(),
            whisper: 8081,
            pairing: control_404.address().port(),
            lmstudio: None,
            omlx: None,
            vocab: None,
        };
        let (state, _s) = paired_ai_state("127.0.0.1", None, ports_302, cfg_302, &[]).await;
        let err = remote_ai_capabilities(&state).await.unwrap_err();
        assert!(err.to_string().contains("redirect"), "{err}");
        elsewhere.verify().await;
        test_unpair();

        // 3. Pre-/ports server (/ports -> 404) + all proxies closed => EndpointOffline (never connected!).
        let dead = closed_port();
        let cfg_offline = AppConfig {
            ai_provider: "ollama".into(),
            ollama_host: "127.0.0.1".into(),
            ollama_port: dead,
            ..Default::default()
        };
        let ports_offline = PairPorts {
            ollama: dead,
            whisper: 8081,
            pairing: control_404.address().port(),
            lmstudio: None,
            omlx: None,
            vocab: None,
        };
        let (state, _s) = paired_ai_state("127.0.0.1", None, ports_offline, cfg_offline, &[]).await;
        let err = remote_ai_capabilities(&state).await.unwrap_err();
        assert!(
            matches!(err, AppError::EndpointOffline { .. }),
            "all legacy probes offline must fail closed with EndpointOffline: {err:?}"
        );
        test_unpair();
    }

    #[tokio::test]
    async fn use_paired_ai_provider_atomically_adopts_late_arriving_provider() {
        let _serial = test_app_data_guard().await;
        let control = MockServer::start().await;
        let omlx_proxy = MockServer::start().await;
        let omlx_port = omlx_proxy.address().port();

        Mock::given(method("GET"))
            .and(path("/ports"))
            .and(header("authorization", format!("Bearer {BEARER}")))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "ollama": 11435,
                "whisper": 8081,
                "pairing": control.address().port(),
                "lmstudio": null,
                "omlx": omlx_port
            })))
            .mount(&control)
            .await;

        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .and(header("authorization", format!("Bearer {BEARER}")))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "data": [{"id": "Qwen3-32B"}]
            })))
            .expect(1)
            .mount(&omlx_proxy)
            .await;

        let config = AppConfig {
            ai_provider: "ollama".into(),
            ollama_host: "127.0.0.1".into(),
            ollama_port: 11435,
            omlx_host: "localhost".into(),
            omlx_port: 8000,
            ..Default::default()
        };
        let ports = PairPorts {
            ollama: 11435,
            whisper: 8081,
            pairing: control.address().port(),
            lmstudio: None,
            omlx: None, // oMLX was NOT present at initial pairing
            vocab: None,
        };
        let (state, _strings) =
            paired_ai_state("127.0.0.1", None, ports, config, &["ollama_api_key"]).await;
        let gen_before = state
            .ai_generation
            .load(std::sync::atomic::Ordering::SeqCst);

        // Unserved provider is rejected cleanly without mutating config.
        let err = use_paired_ai_provider_inner(&state, AiProviderId::LmStudio, None, None, None)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("LM Studio"), "{err}");

        // Adopt late-arriving oMLX atomically with model + ocr_model + translation_model.
        let updated = use_paired_ai_provider_inner(
            &state,
            AiProviderId::Omlx,
            Some("Qwen3-32B".into()),
            Some(Some("GLM-OCR-bf16".into())),
            Some(Some("Qwen3-4B".into())),
        )
        .await
        .expect("adopt omlx");

        assert_eq!(updated.ai_provider, "omlx");
        assert_eq!(updated.omlx_host, "127.0.0.1");
        assert_eq!(updated.omlx_port, omlx_port);
        assert_eq!(updated.ai_model, "Qwen3-32B");
        assert_eq!(updated.ocr_model.as_deref(), Some("GLM-OCR-bf16"));
        assert_eq!(updated.translation_model.as_deref(), Some("Qwen3-4B"));
        assert_eq!(
            state.keys.get_key("omlx_api_key").unwrap().as_deref(),
            Some(BEARER)
        );
        assert!(
            state
                .ai_generation
                .load(std::sync::atomic::Ordering::SeqCst)
                > gen_before,
            "ai_generation must bump on adoption"
        );
        // Persisted PairedConnection.ports now includes omlx.
        let persisted = crate::state::load_paired_connection().unwrap();
        assert_eq!(persisted.ports.omlx, Some(omlx_port));

        // Live active AI provider immediately routes through the paired oMLX proxy with bearer!
        let dispatch = crate::commands::providers::capture_active_ai_dispatch(&state)
            .await
            .expect("active dispatch");
        assert_eq!(dispatch.provider.name(), "omlx");
        let bound = dispatch.bound.expect("bound omlx provider");
        assert_eq!(bound.bearer(), Some(BEARER));
        let models = dispatch.provider.available_models().await.unwrap();
        assert_eq!(models[0].id, "Qwen3-32B");
        omlx_proxy.verify().await;

        // Clearing ocr_model & translation_model via Some(None) persists None cleanly.
        let cleared =
            use_paired_ai_provider_inner(&state, AiProviderId::Omlx, None, Some(None), Some(None))
                .await
                .expect("clear ocr_model and translation_model");
        assert_eq!(cleared.ocr_model, None);
        assert_eq!(cleared.translation_model, None);
        assert_eq!(cleared.ai_model, "Qwen3-32B");

        test_unpair();
    }

    /// P1 #16: `use_paired_ai_provider_inner` must scrub `backup_append_token`
    /// from its returned `AppConfig` so the plaintext secret never crosses
    /// Tauri IPC into the webview JS heap, while keeping the SQLite copy intact.
    #[tokio::test]
    async fn use_paired_ai_provider_scrubs_backup_append_token_while_preserving_db_copy() {
        use medical_core::types::settings::SecretString;

        let _serial = test_app_data_guard().await;
        let control = MockServer::start().await;
        let omlx_proxy = MockServer::start().await;
        let omlx_port = omlx_proxy.address().port();

        Mock::given(method("GET"))
            .and(path("/ports"))
            .and(header("authorization", format!("Bearer {BEARER}")))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "ollama": 11435,
                "whisper": 8081,
                "pairing": control.address().port(),
                "lmstudio": null,
                "omlx": omlx_port
            })))
            .mount(&control)
            .await;

        let config = AppConfig {
            ai_provider: "ollama".into(),
            ollama_host: "127.0.0.1".into(),
            ollama_port: 11435,
            omlx_host: "localhost".into(),
            omlx_port: 8000,
            backup_target_url: Some("https://backup.clinic.local:8443".into()),
            backup_append_token: Some(SecretString("super-secret-append-token".into())),
            ..Default::default()
        };
        let ports = PairPorts {
            ollama: 11435,
            whisper: 8081,
            pairing: control.address().port(),
            lmstudio: None,
            omlx: Some(omlx_port),
            vocab: None,
        };
        let (state, _strings) =
            paired_ai_state("127.0.0.1", None, ports, config, &["ollama_api_key"]).await;

        let updated = use_paired_ai_provider_inner(
            &state,
            AiProviderId::Omlx,
            Some("Qwen3-32B".into()),
            None,
            None,
        )
        .await
        .expect("switch to omlx");

        assert_eq!(updated.ai_provider, "omlx");
        assert!(
            updated.backup_append_token.is_none(),
            "plaintext backup_append_token must never be returned over IPC"
        );
        assert_eq!(
            updated.backup_target_url.as_deref(),
            Some("https://backup.clinic.local:8443")
        );

        let conn = state.db.conn().unwrap();
        let persisted = medical_db::settings::SettingsRepo::load_config(&conn).unwrap();
        assert_eq!(persisted.ai_provider, "omlx");
        assert_eq!(
            persisted.backup_append_token.as_ref().map(|s| s.0.as_str()),
            Some("super-secret-append-token"),
            "SQLite copy of backup_append_token must remain intact"
        );

        test_unpair();
    }

    #[test]
    fn optional_string_patch_distinguishes_absent_null_and_string() {
        let absent = tauri::ipc::InvokeBody::Json(serde_json::json!({
            "provider": "ollama",
            "model": "qwen3:8b"
        }));
        assert_eq!(
            OptionalStringPatch::from_json_field(&absent, "use_paired_ai_provider", "ocrModel")
                .unwrap()
                .into_option(),
            None
        );

        let clear = tauri::ipc::InvokeBody::Json(serde_json::json!({
            "provider": "ollama",
            "model": null,
            "ocrModel": null
        }));
        assert_eq!(
            OptionalStringPatch::from_json_field(&clear, "use_paired_ai_provider", "ocrModel")
                .unwrap()
                .into_option(),
            Some(None)
        );

        let set = tauri::ipc::InvokeBody::Json(serde_json::json!({
            "provider": "omlx",
            "model": "Qwen3-32B",
            "ocrModel": "GLM-OCR-bf16"
        }));
        assert_eq!(
            OptionalStringPatch::from_json_field(&set, "use_paired_ai_provider", "ocrModel")
                .unwrap()
                .into_option(),
            Some(Some("GLM-OCR-bf16".into()))
        );

        let invalid = tauri::ipc::InvokeBody::Json(serde_json::json!({
            "provider": "omlx",
            "ocrModel": 42
        }));
        assert!(
            OptionalStringPatch::from_json_field(&invalid, "use_paired_ai_provider", "ocrModel")
                .is_err()
        );
    }

    #[tokio::test]
    async fn remote_stt_capabilities_uses_pairing_cache_and_invalidates_on_unpair() {
        use medical_core::types::settings::SttMode;

        let _serial = test_app_data_guard().await;
        let _strings = StringSecretMockGuard::with_secrets(std::collections::HashMap::from([(
            medical_security::keychain::KEYCHAIN_SHARING_BEARER_ACCOUNT.to_string(),
            BEARER.to_string(),
        )]));

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/stt/capabilities"))
            .and(header("authorization", format!("Bearer {BEARER}")))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "active_engine": "whisper",
                "engines": []
            })))
            .expect(2)
            .mount(&server)
            .await;

        let port = server.address().port();
        let data = tempfile::tempdir().unwrap();
        let (mut state, _) = build_test_state_with_recording(
            AppConfig {
                stt_mode: SttMode::Remote,
                stt_remote_host: "127.0.0.1".into(),
                stt_remote_port: port,
                ..Default::default()
            },
            "synthetic",
        )
        .await;
        state.data_dir = data.path().to_owned();
        pairing::persist_connection_metadata(&PairedConnection {
            lan: Some("127.0.0.1".into()),
            tailscale: None,
            ports: PairPorts {
                whisper: port,
                ..Default::default()
            },
            label: "office".into(),
            tls_fingerprint: None,
        })
        .unwrap();
        state.keys.store_key("stt_remote_api_key", BEARER).unwrap();

        let first = remote_stt_capabilities(&state).await.unwrap();
        let second = remote_stt_capabilities(&state).await.unwrap();
        assert!(first.uses_paired_server);
        assert!(second.uses_paired_server);
        assert_eq!(
            state.pairing_cache.paired_miss_count(),
            1,
            "second remote_stt_capabilities call must hit AppState::pairing_cache for metadata"
        );
        assert_eq!(
            state.pairing_cache.bearer_miss_count(),
            1,
            "second remote_stt_capabilities call must hit AppState::pairing_cache for bearer"
        );
        server.verify().await;

        // Unpair invalidates cache: subsequent capability check makes zero network calls.
        pairing::unpair_inner(&state).await.unwrap();
        let after = remote_stt_capabilities(&state).await.unwrap();
        assert!(
            !after.uses_paired_server,
            "unpair must invalidate pairing_cache so stale pairing is not reused"
        );
        assert_eq!(
            state.pairing_cache.paired_miss_count(),
            2,
            "unpair must invalidate pairing_cache and trigger a fresh metadata read"
        );
    }
}

#[cfg(test)]
mod chip_push_integration_tests {
    use super::*;
    use medical_db::condition_chips::ConditionChipsRepo;
    use tauri::Manager as _;
    use wiremock::matchers::{header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    struct ClearPairing;
    impl Drop for ClearPairing {
        fn drop(&mut self) {
            test_unpair();
        }
    }

    #[tokio::test]
    async fn add_and_increment_commands_push_offline_tombstones() {
        let _serial = test_app_data_guard().await;
        let server = MockServer::start().await;
        let (state, _strings) =
            test_paired_client("127.0.0.1", None, server.address().port()).await;
        let _clear = ClearPairing;
        let mut paired = state.pairing_cache.load_paired_connection().await.unwrap();
        paired.ports.vocab = Some(server.address().port());
        pairing::persist_connection_metadata(&paired).unwrap();
        {
            let conn = state.db.conn().unwrap();
            let mut cfg = medical_db::settings::SettingsRepo::load_config(&conn).unwrap();
            cfg.sync_condition_chips = true;
            medical_db::settings::SettingsRepo::save_config(&conn, &cfg).unwrap();
            let now = chrono::Utc::now().to_rfc3339();
            ConditionChipsRepo::add(&conn, "Deleted synthetic condition", &now).unwrap();
            ConditionChipsRepo::remove_by_text(&conn, "Deleted synthetic condition", &now).unwrap();
        }
        let (requests, mut received) = tokio::sync::mpsc::unbounded_channel();
        Mock::given(method("POST"))
            .and(path("/v1/condition-chips/sync"))
            .and(header("authorization", format!("Bearer {TEST_BEARER}")))
            .respond_with(move |request: &wiremock::Request| {
                requests.send(request.body.clone()).unwrap();
                ResponseTemplate::new(200).set_body_json(serde_json::json!([]))
            })
            .expect(2)
            .mount(&server)
            .await;
        let app = tauri::test::mock_app();
        app.manage(state);
        for increment in [false, true] {
            if increment {
                crate::commands::conditions::increment_condition_chip_use(
                    app.state(),
                    "Active synthetic condition".into(),
                )
                .await
                .unwrap();
            } else {
                crate::commands::conditions::add_condition_chip(
                    app.state(),
                    "Active synthetic condition".into(),
                )
                .await
                .unwrap();
            }
            let body = tokio::time::timeout(std::time::Duration::from_secs(3), received.recv())
                .await
                .unwrap()
                .unwrap();
            let chips: Vec<medical_core::types::condition_chip::ConditionChip> =
                serde_json::from_slice(&body).unwrap();
            assert!(
                chips
                    .iter()
                    .any(|chip| chip.text == "Deleted synthetic condition"
                        && chip.deleted_at.is_some()),
                "each command must send the offline deletion alongside active chips"
            );
            assert!(
                chips
                    .iter()
                    .any(|chip| chip.text == "Active synthetic condition"
                        && chip.deleted_at.is_none())
            );
        }
        server.verify().await;
    }
}
