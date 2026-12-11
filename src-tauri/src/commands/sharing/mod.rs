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
use medical_sharing::{SharingStatus, SttCapabilities, SttEngineCapability, qr::PairPorts};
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

pub fn paired_endpoints(paired: &PairedConnection, bearer: Option<String>) -> PairedEndpoints {
    let endpoint = |port| medical_core::types::RemoteEndpoint {
        lan: paired.lan.clone(),
        tailscale: paired.tailscale.clone(),
        port,
        bearer: bearer.clone(),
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
    let paired = crate::state::load_paired_connection_offload().await;
    let bearer = if paired.is_some() {
        crate::state::load_sharing_bearer_offload().await
    } else {
        None
    };
    let Some(paired) = paired else {
        return Ok(RemoteSttCapabilities::default());
    };
    let Some(endpoint) = owned_paired_endpoints(&paired, bearer, &config, &state.keys).whisper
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
