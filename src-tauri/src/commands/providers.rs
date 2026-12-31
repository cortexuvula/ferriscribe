use std::sync::Arc;
use std::time::Duration;

use tracing::info;

use medical_core::error::{AppError, AppResult, OfflineReason, ServiceKind};
use medical_core::preflight::classify_reqwest_error;
use medical_core::traits::SttProvider;
use medical_core::types::settings::LocalSttEngine;

use crate::state::{self, AppState};
use medical_stt_providers::remote_provider::BoundRemote;

/// Validate that `host` is a local/LAN endpoint per the endpoint policy,
/// unless the user has opted into public endpoints via `allow_public_endpoint`.
/// Called by every test/probe command before firing an outbound request, so a
/// crafted frontend payload can't make the app contact an arbitrary public host
/// (AGENTS.md: no hosted AI APIs, no telemetry).
async fn validate_probe_host(state: &AppState, host: &str) -> AppResult<()> {
    // Load allow_public_endpoint off the async worker — SQLite pool checkout
    // and any busy-wait must not stall the Tokio runtime.
    let db = std::sync::Arc::clone(&state.db);
    let allow_public = tokio::task::spawn_blocking(move || -> AppResult<bool> {
        let conn = db.conn()?;
        Ok(medical_db::settings::SettingsRepo::load_config(&conn)
            .map(|mut c| {
                c.migrate();
                c.allow_public_endpoint
            })
            .unwrap_or(false))
    })
    .await
    .map_err(crate::commands::join_err)??;

    let effective = if host.is_empty() { "localhost" } else { host };
    medical_core::endpoint_policy::validate_local_endpoint(effective, allow_public)
        .map_err(|e| AppError::invalid_endpoint_for(e, "probe_host"))?;
    Ok(())
}

/// Check whether `(host, port)` matches the currently paired Office Server's
/// advertised host and service port, and if so return its pinned TLS
/// fingerprint (`Some("sha256:...")`). Returns `None` for custom/local
/// servers or legacy plaintext pairings.
async fn resolve_paired_tls_for_target(state: &AppState, host: &str, port: u16) -> Option<String> {
    let paired = state.pairing_cache.load_paired_connection().await?;
    let fp = paired.tls_fingerprint.as_deref()?;
    let norm_host = host
        .trim()
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(host.trim());
    let host_matches = [paired.lan.as_deref(), paired.tailscale.as_deref()]
        .into_iter()
        .flatten()
        .any(|h| {
            let bare = h
                .trim()
                .strip_prefix('[')
                .and_then(|s| s.strip_suffix(']'))
                .unwrap_or(h.trim());
            bare.eq_ignore_ascii_case(norm_host)
        });
    if !host_matches {
        return None;
    }
    let port_matches = port == paired.ports.ollama
        || port == paired.ports.whisper
        || port == paired.ports.pairing
        || paired.ports.lmstudio == Some(port)
        || paired.ports.omlx == Some(port)
        || paired.ports.vocab == Some(port);
    port_matches.then(|| fp.to_string())
}

fn build_probe_client_for_tls(
    fallback: &reqwest::Client,
    tls_fingerprint: Option<&str>,
    timeout: Duration,
) -> AppResult<(reqwest::Client, bool)> {
    if let Some(fp) = tls_fingerprint {
        let client = medical_core::tls_pin::build_pinned_reqwest_client(fp, Some(timeout))
            .map_err(|e| AppError::Config(format!("Invalid paired Office Server TLS pin: {e}")))?;
        Ok((client, true))
    } else {
        Ok((fallback.clone(), false))
    }
}

/// Inner reachability check — exposed as a pure async fn so unit tests can
/// call it without constructing `tauri::State`. The Tauri command is a thin
/// wrapper around this.
///
/// Returns Ok(()) for any HTTP response *except* 401/403 — auth failures
/// surface as EndpointOffline so the polling pill reflects them. Network
/// errors (connect/timeout/DNS/TLS) flow through classify_reqwest_error.
#[cfg(test)]
async fn probe_endpoint_reachable_inner(
    client: &reqwest::Client,
    service: ServiceKind,
    provider_name: String,
    host: String,
    port: u16,
    probe_path: String,
    api_key: Option<String>,
) -> AppResult<()> {
    probe_endpoint_reachable_inner_with_tls(
        client,
        service,
        provider_name,
        host,
        port,
        probe_path,
        api_key,
        false,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn probe_endpoint_reachable_inner_with_tls(
    client: &reqwest::Client,
    service: ServiceKind,
    provider_name: String,
    host: String,
    port: u16,
    probe_path: String,
    api_key: Option<String>,
    use_tls: bool,
) -> AppResult<()> {
    let effective_host = if host.is_empty() {
        "localhost".to_string()
    } else {
        host
    };
    let base_url = medical_core::types::endpoint_url(&effective_host, port, use_tls);
    let url = format!(
        "{}/{}",
        base_url.trim_end_matches('/'),
        probe_path.trim_start_matches('/'),
    );

    let mut req = client.get(&url).timeout(Duration::from_secs(3));
    if let Some(key) = api_key.as_deref().filter(|s| !s.is_empty()) {
        req = req.header("Authorization", format!("Bearer {key}"));
    }

    let response = req.send().await.map_err(|e| {
        let reason = classify_reqwest_error(&e).unwrap_or(OfflineReason::ConnectionRefused);
        AppError::EndpointOffline {
            service,
            endpoint: base_url.clone(),
            reason,
            provider_name: provider_name.clone(),
        }
    })?;

    if response.status() == reqwest::StatusCode::UNAUTHORIZED
        || response.status() == reqwest::StatusCode::FORBIDDEN
    {
        return Err(AppError::EndpointOffline {
            service,
            endpoint: base_url,
            reason: OfflineReason::ConnectionRefused,
            provider_name,
        });
    }

    // Any other HTTP status (200/3xx/404/5xx) = reachable.
    Ok(())
}

/// Lenient reachability probe for the background endpointHealth poller.
/// Returns Ok for any HTTP response except 401/403. Returns
/// `AppError::EndpointOffline` for network errors and auth failures.
///
/// Used by `src/lib/stores/endpointHealth.ts`. NOT used by Settings →
/// Test Connection buttons (those use the strict `test_*_connection` commands
/// which probe `/v1/models` and treat 404 as failure — appropriate for
/// explicit user-triggered "can list models?" checks).
#[tauri::command]
pub async fn probe_endpoint_reachable(
    state: tauri::State<'_, AppState>,
    service: ServiceKind,
    provider_name: String,
    host: String,
    port: u16,
    probe_path: String,
    api_key: Option<String>,
) -> AppResult<()> {
    validate_probe_host(&state, &host).await?;
    let tls_fp = resolve_paired_tls_for_target(&state, &host, port).await;
    let (client, use_tls) = build_probe_client_for_tls(
        &state.http_client,
        tls_fp.as_deref(),
        Duration::from_secs(3),
    )?;
    probe_endpoint_reachable_inner_with_tls(
        &client,
        service,
        provider_name,
        host,
        port,
        probe_path,
        api_key,
        use_tls,
    )
    .await
}

/// Captured under the same boundary as settings and pair/unpair. The revision
/// lets publication reject work paused after this snapshot without blocking unpair.
pub(crate) struct ProviderSnapshot {
    pub config: medical_core::types::settings::AppConfig,
    pub endpoints: crate::commands::sharing::PairedEndpoints,
    generation: u64,
    ai_generation: u64,
}

pub(crate) async fn capture_provider_snapshot(state: &AppState) -> AppResult<ProviderSnapshot> {
    let mutation = medical_stt_providers::models::cohere_settings_lock().await;
    let mut snapshot = capture_provider_snapshot_locked(state, &mutation).await?;
    snapshot.generation = state
        .stt_generation
        .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
        + 1;
    Ok(snapshot)
}

async fn capture_provider_snapshot_locked(
    state: &AppState,
    _mutation: &tokio::sync::MutexGuard<'static, ()>,
) -> AppResult<ProviderSnapshot> {
    let config = crate::commands::load_app_config(&state.db, "provider").await?;
    let paired = state.pairing_cache.load_paired_connection().await;
    let bearer = if paired.is_some() {
        state.pairing_cache.load_sharing_bearer().await
    } else {
        None
    };
    let endpoints = if let Some(p) = paired {
        crate::commands::sharing::owned_paired_endpoints_offload(
            p,
            bearer,
            config.clone(),
            Arc::clone(&state.keys),
        )
        .await?
    } else {
        crate::commands::sharing::PairedEndpoints {
            ollama: None,
            lmstudio: None,
            omlx: None,
            whisper: None,
        }
    };
    let generation = state
        .stt_generation
        .load(std::sync::atomic::Ordering::SeqCst);
    let ai_generation = state
        .ai_generation
        .load(std::sync::atomic::Ordering::SeqCst);
    Ok(ProviderSnapshot {
        config,
        endpoints,
        generation,
        ai_generation,
    })
}

pub(crate) async fn publish_stt_locked(
    state: &AppState,
    handles: state::SttProviderHandles,
    _mutation: &tokio::sync::MutexGuard<'static, ()>,
) {
    // Acquire all three slots before changing any of them.
    let mut dispatch = state.stt_providers.lock().await;
    let mut remote = state.remote_stt_provider.write().await;
    let mut local = state.local_stt_provider.write().await;
    *dispatch = handles.provider;
    *remote = handles.remote;
    *local = handles.local;
}

/// Atomically publish a freshly built AI provider registry alongside its typed
/// handles so `capture_ai_dispatch` never observes a split between
/// `state.ai_providers` and `{ollama,lmstudio,omlx}_provider`.
pub(crate) async fn publish_ai_locked(
    state: &AppState,
    handles: state::AiProviderHandles,
    _mutation: &tokio::sync::MutexGuard<'static, ()>,
) {
    let state::AiProviderHandles {
        registry,
        ollama: new_ollama,
        lmstudio: new_lmstudio,
        omlx: new_omlx,
    } = handles;
    // Acquire the dispatch lock first (matching `capture_ai_dispatch` lock
    // order) and all three typed slots before swapping any of them.
    let mut dispatch = state.ai_providers.lock().await;
    let mut ollama = state.ollama_provider.write().await;
    let mut lmstudio = state.lmstudio_provider.write().await;
    let mut omlx = state.omlx_provider.write().await;
    *dispatch = registry;
    *ollama = new_ollama;
    *lmstudio = new_lmstudio;
    *omlx = new_omlx;
}

pub(crate) async fn publish_stt_snapshot(state: &AppState, snapshot: ProviderSnapshot) -> bool {
    if snapshot.generation
        != state
            .stt_generation
            .load(std::sync::atomic::Ordering::SeqCst)
    {
        return false;
    }
    // Build STT handles on the blocking pool WITHOUT holding
    // `cohere_settings_lock`, then re-check the generation under the lock
    // before publishing so concurrent saves/unpairs still win atomically.
    let data_dir = state.data_dir.clone();
    let config = snapshot.config;
    let keys = Arc::clone(&state.keys);
    let whisper_ep = snapshot.endpoints.whisper;
    let Ok(handles) = tokio::task::spawn_blocking(move || {
        state::init_stt_providers_with_keys(&data_dir, &config, Some(keys.as_ref()), whisper_ep)
    })
    .await
    else {
        return false;
    };
    let mutation = medical_stt_providers::models::cohere_settings_lock().await;
    if snapshot.generation
        != state
            .stt_generation
            .load(std::sync::atomic::Ordering::SeqCst)
    {
        return false;
    }
    publish_stt_locked(state, handles, &mutation).await;
    true
}

/// Shared by the post-download path: never reuse a config loaded before download.
pub(crate) async fn rebuild_stt_after_download(state: &AppState) -> AppResult<()> {
    let snapshot = capture_provider_snapshot(state).await?;
    publish_stt_snapshot(state, snapshot).await;
    Ok(())
}

/// Rebuild AI + STT provider registries (e.g. after LM Studio host/port changes).
///
/// Returns the list of available AI provider names after reinitialization.
#[tauri::command]
pub async fn reinit_providers(state: tauri::State<'_, AppState>) -> AppResult<Vec<String>> {
    let snapshot = capture_provider_snapshot(&state).await?;
    reinit_from_snapshot(&state, snapshot).await
}

async fn reinit_from_snapshot(
    state: &AppState,
    snapshot: ProviderSnapshot,
) -> AppResult<Vec<String>> {
    let orig_stt_gen = snapshot.generation;
    let orig_ai_gen = snapshot.ai_generation;

    let (want_ai, want_stt, fresh_opt) = {
        let mutation = medical_stt_providers::models::cohere_settings_lock().await;
        let want_stt = orig_stt_gen
            == state
                .stt_generation
                .load(std::sync::atomic::Ordering::SeqCst);
        let want_ai = orig_ai_gen
            == state
                .ai_generation
                .load(std::sync::atomic::Ordering::SeqCst);
        if !want_ai && !want_stt {
            (false, false, None)
        } else {
            // A full reinit must apply the latest saved AI configuration even
            // when an STT-only request superseded it. This read does not
            // supersede STT work.
            let fresh = capture_provider_snapshot_locked(state, &mutation).await?;
            (want_ai, want_stt, Some(fresh))
        }
    };

    let Some(fresh) = fresh_opt else {
        let available = state.ai_providers.lock().await.list_available();
        info!(providers = ?available, "Providers reinitialized");
        return Ok(available);
    };

    // Build provider registries on the blocking pool WITHOUT holding
    // `cohere_settings_lock` so KeyStorage reads never stall Tokio workers or
    // block concurrent settings/pairing lock acquisitions.
    let data_dir = state.data_dir.clone();
    let keys = Arc::clone(&state.keys);
    let config = fresh.config;
    let eps = fresh.endpoints;
    let (ai_handles, stt_handles) = tokio::task::spawn_blocking(move || {
        let ai_handles = if want_ai {
            let mut handles = state::init_ai_providers(
                &config,
                Some(keys.as_ref()),
                eps.ollama,
                eps.lmstudio,
                eps.omlx,
            );
            // Restore the user's active provider preference from saved settings
            // so reinit doesn't silently switch to a random provider.
            handles.registry.set_active(&config.ai_provider);
            Some(handles)
        } else {
            None
        };
        let stt_handles = if want_stt {
            Some(state::init_stt_providers_with_keys(
                &data_dir,
                &config,
                Some(keys.as_ref()),
                eps.whisper,
            ))
        } else {
            None
        };
        (ai_handles, stt_handles)
    })
    .await
    .map_err(crate::commands::join_err)?;

    let mutation = medical_stt_providers::models::cohere_settings_lock().await;
    let publish_ai = want_ai
        && orig_ai_gen
            == state
                .ai_generation
                .load(std::sync::atomic::Ordering::SeqCst);
    let publish_stt = want_stt
        && orig_stt_gen
            == state
                .stt_generation
                .load(std::sync::atomic::Ordering::SeqCst);

    let available = if publish_ai && let Some(handles) = ai_handles {
        let available = handles.registry.list_available();
        publish_ai_locked(state, handles, &mutation).await;
        available
    } else {
        state.ai_providers.lock().await.list_available()
    };

    // A stale full snapshot must not undo a newer download rebuild, unpair
    // (including fail-closed cleanup), or model switch. Only publish its STT
    // portion when its original revision is still current.
    if publish_stt && let Some(handles) = stt_handles {
        publish_stt_locked(state, handles, &mutation).await;
    }

    info!(providers = ?available, "Providers reinitialized");

    Ok(available)
}

/// Per-service knobs for [`test_models_endpoint`]. The test-connection
/// commands differ only in these; everything else (bearer header, offline
/// error classification, 401/403 wording, model counting, success message
/// shape) is shared.
struct ProbeSpec {
    /// Human-readable service name for error messages ("LM Studio",
    /// "the Whisper server", "Ollama").
    service: &'static str,
    /// Endpoint path: "/v1/models" (OpenAI-compatible) or "/api/tags" (Ollama).
    path: &'static str,
    /// JSON array key holding the model listing: "data" or "models".
    array_key: &'static str,
    /// Per-request timeout.
    timeout: Duration,
    /// Success wording: Ollama reports "installed", others "available".
    installed_wording: bool,
    /// Error constructor — selects the `AppError` category surfaced to the UI.
    err: fn(String) -> AppError,
}

/// Shared body of the test-connection commands: GET the service's model
/// listing (with a Bearer key when supplied), classify transport failures
/// into actionable messages, and count the advertised models.
#[cfg(test)]
async fn test_models_endpoint(
    http_client: &reqwest::Client,
    host: &str,
    port: u16,
    api_key: Option<&str>,
    spec: &ProbeSpec,
) -> AppResult<String> {
    test_models_endpoint_with_tls(http_client, host, port, api_key, false, spec).await
}

async fn test_models_endpoint_with_tls(
    http_client: &reqwest::Client,
    host: &str,
    port: u16,
    api_key: Option<&str>,
    use_tls: bool,
    spec: &ProbeSpec,
) -> AppResult<String> {
    let effective_host = if host.is_empty() { "localhost" } else { host };
    let url = format!(
        "{}{}",
        medical_core::types::endpoint_url(effective_host, port, use_tls),
        spec.path
    );

    info!(url = %url, "Testing {} connection", spec.service);

    let mut req = http_client.get(&url).timeout(spec.timeout);
    if let Some(key) = api_key.filter(|s| !s.is_empty()) {
        req = req.header("Authorization", format!("Bearer {key}"));
    }
    let response = req.send().await.map_err(|e| {
        use medical_core::error::OfflineReason;
        use medical_core::preflight::classify_reqwest_error;
        let err = spec.err;
        match classify_reqwest_error(&e) {
            Some(OfflineReason::ConnectionRefused) => err(format!(
                "Connection refused — is {} running at {}:{}?",
                spec.service, effective_host, port
            )),
            Some(OfflineReason::Timeout) => err(format!(
                "Connection timed out — check that {}:{} is reachable",
                effective_host, port
            )),
            Some(OfflineReason::DnsFailure) => {
                err(format!("Cannot resolve hostname '{effective_host}'"))
            }
            Some(OfflineReason::TlsFailure) => {
                err(format!("TLS handshake failed at {effective_host}:{port}"))
            }
            None => err(format!("Connection failed: {e}")),
        }
    })?;

    if response.status() == reqwest::StatusCode::UNAUTHORIZED
        || response.status() == reqwest::StatusCode::FORBIDDEN
    {
        return Err((spec.err)(
            "Authentication failed \u{2014} verify the API key, or if this is a paired client, \
             re-pair the office server (Settings \u{2192} Sharing \u{2192} Unpair, then scan a fresh code)."
                .to_string(),
        ));
    }
    if !response.status().is_success() {
        let status = response.status();
        let body = medical_core::http_error_body::read_error_body(response, 200).await;
        return Err((spec.err)(format!("Server returned HTTP {status}: {body}")));
    }

    let body: serde_json::Value = response
        .json()
        .await
        .map_err(|e| (spec.err)(format!("Invalid response from server: {e}")))?;

    let model_count = body
        .get(spec.array_key)
        .and_then(|d| d.as_array())
        .map(|a| a.len())
        .unwrap_or(0);

    let noun = if spec.installed_wording {
        "installed"
    } else {
        "available"
    };
    Ok(format!(
        "Connected — {model_count} model{} {noun}",
        if model_count == 1 { "" } else { "s" }
    ))
}

/// Test connectivity to an LM Studio server.
///
/// Makes a GET request to `http://{host}:{port}/v1/models` with a 5-second
/// timeout. If `api_key` is present and non-empty, an `Authorization: Bearer …`
/// header is sent. Returns a success message with the model count, or an error.
#[tauri::command]
pub async fn test_lmstudio_connection(
    state: tauri::State<'_, AppState>,
    host: String,
    port: u16,
    api_key: Option<String>,
) -> AppResult<String> {
    validate_probe_host(&state, &host).await?;
    let tls_fp = resolve_paired_tls_for_target(&state, &host, port).await;
    let (client, use_tls) = build_probe_client_for_tls(
        &state.http_client,
        tls_fp.as_deref(),
        Duration::from_secs(5),
    )?;
    test_models_endpoint_with_tls(
        &client,
        &host,
        port,
        api_key.as_deref(),
        use_tls,
        &ProbeSpec {
            service: "LM Studio",
            path: "/v1/models",
            array_key: "data",
            timeout: Duration::from_secs(5),
            installed_wording: false,
            err: |m| AppError::ai_provider(m),
        },
    )
    .await
}

/// Test connectivity to an oMLX server (OpenAI-compatible).
///
/// Makes a GET request to `http://{host}:{port}/v1/models` with a 5-second
/// timeout. If `api_key` is present and non-empty, an
/// `Authorization: Bearer …` header is sent. Returns a success message with
/// the model count, or an error.
#[tauri::command]
pub async fn test_omlx_connection(
    state: tauri::State<'_, AppState>,
    host: String,
    port: u16,
    api_key: Option<String>,
) -> AppResult<String> {
    validate_probe_host(&state, &host).await?;
    let tls_fp = resolve_paired_tls_for_target(&state, &host, port).await;
    let (client, use_tls) = build_probe_client_for_tls(
        &state.http_client,
        tls_fp.as_deref(),
        Duration::from_secs(5),
    )?;
    test_models_endpoint_with_tls(
        &client,
        &host,
        port,
        api_key.as_deref(),
        use_tls,
        &ProbeSpec {
            service: "oMLX",
            path: "/v1/models",
            array_key: "data",
            timeout: Duration::from_secs(5),
            installed_wording: false,
            err: |m| AppError::ai_provider(m),
        },
    )
    .await
}

/// Test connectivity to a remote Whisper server (OpenAI-compatible).
///
/// Makes a GET request to `http://{host}:{port}/v1/models` with a 10-second
/// timeout. If `api_key` is present and non-empty, an
/// `Authorization: Bearer …` header is sent.
#[tauri::command]
pub async fn test_stt_remote_connection(
    state: tauri::State<'_, AppState>,
    host: String,
    port: u16,
    api_key: Option<String>,
) -> AppResult<String> {
    validate_probe_host(&state, &host).await?;
    let tls_fp = resolve_paired_tls_for_target(&state, &host, port).await;
    let (client, use_tls) = build_probe_client_for_tls(
        &state.http_client,
        tls_fp.as_deref(),
        Duration::from_secs(10),
    )?;
    test_models_endpoint_with_tls(
        &client,
        &host,
        port,
        api_key.as_deref(),
        use_tls,
        &ProbeSpec {
            service: "the Whisper server",
            path: "/v1/models",
            array_key: "data",
            timeout: Duration::from_secs(10),
            installed_wording: false,
            err: |m| AppError::stt_provider(m),
        },
    )
    .await
}

/// Test connectivity to an Ollama server.
///
/// Makes a GET request to `http://{host}:{port}/api/tags` with a 5-second
/// timeout. If `api_key` is present and non-empty, an `Authorization: Bearer …`
/// header is sent. Returns a success message including the installed-model count,
/// or a user-readable error.
#[tauri::command]
pub async fn test_ollama_connection(
    state: tauri::State<'_, AppState>,
    host: String,
    port: u16,
    api_key: Option<String>,
) -> AppResult<String> {
    validate_probe_host(&state, &host).await?;
    let tls_fp = resolve_paired_tls_for_target(&state, &host, port).await;
    let (client, use_tls) = build_probe_client_for_tls(
        &state.http_client,
        tls_fp.as_deref(),
        Duration::from_secs(5),
    )?;
    test_models_endpoint_with_tls(
        &client,
        &host,
        port,
        api_key.as_deref(),
        use_tls,
        &ProbeSpec {
            service: "Ollama",
            path: "/api/tags",
            array_key: "models",
            timeout: Duration::from_secs(5),
            installed_wording: true,
            err: |m| AppError::ai_provider(m),
        },
    )
    .await
}

/// The AI provider captured ONCE for a single command invocation, before
/// preflight and inference.
///
/// For real local/paired providers (`OllamaProvider`, `LmStudioProvider`,
/// `OmlxProvider`), `provider` wraps a frozen [`BoundAiProvider`] whose route
/// (endpoint, bearer, thinking flag) cannot be mutated by concurrent
/// `start_sharing`, `stop_sharing`, `pair_with_server`, `unpair`, or
/// `reinit_providers`. For unit-test mock providers registered directly in
/// `ProviderRegistry`, `provider` carries the registry's `Arc<dyn AiProvider>`
/// and `bound` is `None`.
pub(crate) struct AiDispatch {
    pub provider: Arc<dyn medical_core::traits::AiProvider>,
    pub bound: Option<medical_ai_providers::BoundAiProvider>,
}

async fn bind_registry_provider(
    state: &AppState,
    arc: Arc<dyn medical_core::traits::AiProvider>,
) -> AiDispatch {
    // Called while holding `state.ai_providers` lock (same lock order as
    // `publish_ai_locked`: dispatch lock -> typed RwLock), so the registry
    // entry and typed handle come from the exact same publication.
    if let Some(ollama) = state.ollama_provider.read().await.clone()
        && Arc::ptr_eq(
            &arc,
            &(ollama.clone() as Arc<dyn medical_core::traits::AiProvider>),
        )
    {
        let bound = ollama.bound().await;
        return AiDispatch {
            provider: Arc::new(bound.clone()) as Arc<dyn medical_core::traits::AiProvider>,
            bound: Some(bound),
        };
    }
    if let Some(lmstudio) = state.lmstudio_provider.read().await.clone()
        && Arc::ptr_eq(
            &arc,
            &(lmstudio.clone() as Arc<dyn medical_core::traits::AiProvider>),
        )
    {
        let bound = lmstudio.bound().await;
        return AiDispatch {
            provider: Arc::new(bound.clone()) as Arc<dyn medical_core::traits::AiProvider>,
            bound: Some(bound),
        };
    }
    if let Some(omlx) = state.omlx_provider.read().await.clone()
        && Arc::ptr_eq(
            &arc,
            &(omlx.clone() as Arc<dyn medical_core::traits::AiProvider>),
        )
    {
        let bound = omlx.bound().await;
        return AiDispatch {
            provider: Arc::new(bound.clone()) as Arc<dyn medical_core::traits::AiProvider>,
            bound: Some(bound),
        };
    }
    AiDispatch {
        provider: arc,
        bound: None,
    }
}

/// Capture a named AI provider WITHOUT falling back to the active provider.
///
/// Used when the caller targets an explicit provider (e.g. `list_models(Some(name))`
/// or chat commands dispatching against `cfg.ai_provider`) so an unregistered or
/// misconfigured provider returns a clear error instead of silently routing to
/// a different provider.
pub(crate) async fn capture_exact_ai_dispatch(
    state: &AppState,
    provider_name: &str,
) -> AppResult<AiDispatch> {
    let registry = state.ai_providers.lock().await;
    let arc = registry.get_arc(provider_name).ok_or_else(|| {
        AppError::ai_provider(format!(
            "AI provider '{provider_name}' is not configured or not available."
        ))
    })?;
    Ok(bind_registry_provider(state, arc).await)
}

/// Capture a named AI provider (falling back to the active provider) as a
/// frozen [`AiDispatch`].
pub(crate) async fn capture_ai_dispatch(
    state: &AppState,
    provider_name: &str,
) -> AppResult<AiDispatch> {
    let registry = state.ai_providers.lock().await;
    let arc = registry
        .get_arc(provider_name)
        .or_else(|| registry.get_active_arc())
        .ok_or_else(|| {
            AppError::ai_provider(
                "No AI provider configured. Check LM Studio / Ollama / oMLX settings.".to_string(),
            )
        })?;
    Ok(bind_registry_provider(state, arc).await)
}

/// Capture the currently active AI provider as a frozen [`AiDispatch`].
pub(crate) async fn capture_active_ai_dispatch(state: &AppState) -> AppResult<AiDispatch> {
    let registry = state.ai_providers.lock().await;
    let arc = registry
        .get_active_arc()
        .ok_or_else(|| AppError::ai_provider("No active AI provider configured".to_string()))?;
    Ok(bind_registry_provider(state, arc).await)
}

fn is_loopback_origin_host(host: &str) -> bool {
    let stripped = host
        .strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .unwrap_or(host);
    matches!(stripped, "localhost" | "127.0.0.1" | "::1")
        || stripped
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

/// Extract the host from an origin URL, failing closed when the URL is
/// malformed or has no host (never falling back to `""` / loopback).
fn extract_origin_host(origin: &str) -> AppResult<String> {
    let invalid = || {
        AppError::invalid_endpoint_for(
            medical_core::endpoint_policy::EndpointPolicyError::Blocked {
                host: String::new(),
                kind: medical_core::endpoint_policy::EndpointKind::Unknown,
            },
            "ai_provider",
        )
    };
    let parsed = reqwest::Url::parse(origin).map_err(|_| invalid())?;
    let host = parsed
        .host_str()
        .filter(|h| !h.is_empty())
        .ok_or_else(invalid)?;
    Ok(host.to_string())
}

/// Bound-target preflight for an already-captured [`AiDispatch`].
///
/// Probes the exact frozen endpoint and bearer that `dispatch.provider` will
/// send to (including LAN-then-Tailscale failover for paired endpoints), so a
/// concurrent config/sharing change can never desynchronize preflight from the
/// completion call. Falls back to [`preflight_for_command`] for non-bound mock
/// providers used in unit tests.
pub(crate) async fn preflight_ai_dispatch(
    state: &AppState,
    kind: medical_core::preflight::CommandKind,
    config: &medical_core::types::settings::AppConfig,
    dispatch: &AiDispatch,
) -> AppResult<()> {
    let Some(bound) = dispatch.bound.as_ref() else {
        return preflight_for_command(state, kind, config).await;
    };
    let origin = if bound.target_endpoint().is_some() {
        bound.resolve_origin_url().await?
    } else {
        bound.static_origin_url().to_string()
    };
    let host = extract_origin_host(&origin)?;
    if is_loopback_origin_host(&host) {
        return Ok(());
    }
    if let Some(fp) = bound
        .target_endpoint()
        .and_then(|ep| ep.tls_fingerprint.as_deref())
    {
        return probe_pinned_endpoint_for_command(
            ServiceKind::AiProvider,
            bound.display_name(),
            &origin,
            bound.probe_path(),
            bound.bearer(),
            fp,
        )
        .await;
    }
    medical_core::preflight::probe_endpoint_for_command(
        ServiceKind::AiProvider,
        bound.display_name(),
        &origin,
        bound.probe_path(),
        bound.bearer(),
        config.allow_public_endpoint,
    )
    .await
}

/// Command-preflight probe over pinned self-signed HTTPS, preserving the exact
/// `ProceedOnResponseTimeout` semantics of `probe_endpoint_for_command`.
async fn probe_pinned_endpoint_for_command(
    service: ServiceKind,
    provider_name: &str,
    base_url: &str,
    probe_path: &str,
    bearer: Option<&str>,
    tls_fingerprint: &str,
) -> AppResult<()> {
    let tls_cfg = medical_core::tls_pin::build_pinned_client_config(tls_fingerprint)
        .map_err(|e| AppError::Config(format!("Invalid paired Office Server TLS pin: {e}")))?;
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(medical_core::preflight::PROBE_CONNECT_TIMEOUT)
        .timeout(medical_core::preflight::PROBE_TIMEOUT)
        .tls_backend_preconfigured(tls_cfg)
        .build()
        .map_err(|e| AppError::Config(format!("Cannot build pinned preflight client: {e}")))?;
    let url = format!(
        "{}/{}",
        base_url.trim_end_matches('/'),
        probe_path.trim_start_matches('/'),
    );
    let mut req = client.get(&url);
    if let Some(token) = bearer.filter(|s| !s.is_empty()) {
        req = req.bearer_auth(token);
    }
    match req.send().await {
        Ok(_) => Ok(()),
        Err(e) => {
            if e.is_timeout() && !e.is_connect() {
                tracing::warn!(
                    provider = provider_name,
                    "pinned preflight response timed out after connect; proceeding"
                );
                return Ok(());
            }
            let reason = classify_reqwest_error(&e).unwrap_or(OfflineReason::ConnectionRefused);
            Err(AppError::EndpointOffline {
                service,
                endpoint: base_url.to_string(),
                reason,
                provider_name: provider_name.to_string(),
            })
        }
    }
}

/// Keep secrets at the application boundary; core probes receive only this call's bearer.
pub(crate) async fn preflight_for_command(
    state: &AppState,
    kind: medical_core::preflight::CommandKind,
    config: &medical_core::types::settings::AppConfig,
) -> AppResult<()> {
    if !medical_core::preflight::remote_probe_needed(kind, config)? {
        return Ok(());
    }
    let (slot, target_host, target_port, probe_path, service, provider_name) = match kind {
        medical_core::preflight::CommandKind::Transcribe => (
            "stt_remote_api_key".to_string(),
            config.stt_remote_host.clone(),
            config.stt_remote_port,
            "/v1/models",
            ServiceKind::RemoteStt,
            "Whisper STT",
        ),
        _ => match config.ai_provider.as_str() {
            "lmstudio" => (
                "lmstudio_api_key".to_string(),
                config.lmstudio_host.clone(),
                config.lmstudio_port,
                "/v1/models",
                ServiceKind::AiProvider,
                "LM Studio",
            ),
            "omlx" => (
                "omlx_api_key".to_string(),
                config.omlx_host.clone(),
                config.omlx_port,
                "/v1/models",
                ServiceKind::AiProvider,
                "oMLX",
            ),
            _ => (
                "ollama_api_key".to_string(),
                config.ollama_host.clone(),
                config.ollama_port,
                "/api/tags",
                ServiceKind::AiProvider,
                "Ollama",
            ),
        },
    };
    let keys = Arc::clone(&state.keys);
    let bearer = tokio::task::spawn_blocking(move || keys.get_key(&slot))
        .await
        .map_err(crate::commands::join_err)?
        .map_err(|_| AppError::Config("Cannot read preflight credential".into()))?;
    if let Some(fp) = resolve_paired_tls_for_target(state, &target_host, target_port).await {
        let origin = medical_core::types::https_url(&target_host, target_port);
        return probe_pinned_endpoint_for_command(
            service,
            provider_name,
            &origin,
            probe_path,
            bearer.as_deref(),
            &fp,
        )
        .await;
    }
    medical_core::preflight::preflight_with_bearer(kind, config, bearer.as_deref()).await
}

/// The providers that will upload one recording — captured ONCE, before any
/// check, and used for the upload itself.
///
/// Saving settings and rebuilding the providers are two steps. Between them
/// — or when the rebuild fails — saved configuration and the live provider
/// disagree about the engine. A check about saved configuration would then
/// not describe the engine that receives the audio, so every pre-upload
/// check here is about THIS, and the upload goes through it too.
///
/// The remote half is BOUND: a copy of the provider's routing — destination,
/// credential and engine — that the provider's own rewiring (Office Sharing
/// starting or stopping on this machine) cannot reach. A check made about it
/// stays true of the upload made through it.
pub(crate) struct Dispatch {
    /// The provider every request for this recording goes through. For a
    /// remote dispatch this is the bound routing, never the live provider.
    pub stt: Option<Arc<dyn SttProvider + Send + Sync>>,
    /// The same provider, typed and bound to the routing it was captured
    /// with. `Some` only when the dispatch provider IS the remote one.
    pub remote: Option<BoundRemote>,
}

/// Capture the providers that will upload. Both slots are read under the
/// dispatch lock — which publication takes first — so the pair comes from a
/// single publication, and the remote routing is bound before the lock is
/// released.
pub(crate) async fn capture_dispatch(state: &AppState) -> Dispatch {
    let dispatch = state.stt_providers.lock().await;
    let remote = state
        .remote_stt_provider
        .read()
        .await
        .clone()
        .filter(|remote| {
            dispatch.as_ref().is_some_and(|stt| {
                Arc::ptr_eq(stt, &(remote.clone() as Arc<dyn SttProvider + Send + Sync>))
            })
        });
    let Some(provider) = remote else {
        return Dispatch {
            stt: dispatch.clone(),
            remote: None,
        };
    };
    let bound = provider.bound().await;
    Dispatch {
        stt: Some(Arc::new(bound.clone()) as Arc<dyn SttProvider + Send + Sync>),
        remote: Some(bound),
    }
}

pub(crate) const COHERE_LANGUAGE_ERROR: &str = "Cohere cannot transcribe this language. \
     Choose a supported explicit transcription language under \
     Settings \u{2192} Audio (Auto-detect, Hindi, and Russian are not \
     available), or switch the STT engine.";

const COHERE_LANGUAGE_UNRESOLVED: &str = "Cohere cannot transcribe this language, and FerriScribe \
     could not confirm which engine the office server uses ({why}). Choose \
     the engine explicitly under Settings \u{2192} Audio, or try again.";

/// Whether the language this run uses — a per-call override, else the app's
/// transcription language — is one Cohere cannot transcribe. Auto-detect (no
/// language at all) counts as refused.
fn cohere_refuses_language(app_language: &str, language: Option<&str>) -> bool {
    use medical_core::types::settings::cohere_supports_language;
    let effective = language
        .map(str::to_owned)
        .or_else(|| Some(app_language.to_owned()))
        .filter(|language| !language.is_empty());
    !effective.is_some_and(|language| cohere_supports_language(&language))
}

/// The engine one upload must ask for, decided on the provider that will
/// send it: `Ok(None)` leaves the choice to the provider, `Ok(Some(engine))`
/// binds this upload to `engine`, `Err` refuses the upload.
async fn plan_upload(
    remote: &BoundRemote,
    config: &medical_core::types::settings::AppConfig,
    language: Option<&str>,
) -> AppResult<Option<LocalSttEngine>> {
    // A language Cohere can transcribe needs no answer from anyone.
    if !cohere_refuses_language(&config.language, language) {
        return Ok(None);
    }
    let target = remote.target();
    match target.engine {
        // This request would be routed to Cohere.
        Some(LocalSttEngine::Cohere) => Err(AppError::stt_provider(COHERE_LANGUAGE_ERROR)),
        // This request already names Whisper.
        Some(LocalSttEngine::Whisper) => Ok(None),
        // Headerless: it gets whatever the server runs itself.
        None => {
            // A custom server's engine is unknown, and is not assumed.
            let Some(endpoint) = target.endpoint else {
                return Ok(None);
            };
            // Following the PAIRED server: establish which engine that is
            // BEFORE a language Cohere refuses is uploaded, and bind this
            // upload to the answer — the check and the upload must not be two
            // separate observations of a server that can change in between.
            let unresolved = |why: String| {
                AppError::stt_provider(COHERE_LANGUAGE_UNRESOLVED.replace("{why}", &why))
            };
            let engine = match crate::commands::sharing::fetch_remote_stt_capabilities(
                &endpoint,
                config.allow_public_endpoint,
            )
            .await
            {
                Ok(answer) if answer.active_engine == LocalSttEngine::Whisper.as_str() => {
                    LocalSttEngine::Whisper
                }
                Ok(answer) if answer.active_engine == LocalSttEngine::Cohere.as_str() => {
                    return Err(AppError::stt_provider(COHERE_LANGUAGE_ERROR));
                }
                Ok(answer) => {
                    return Err(unresolved(format!(
                        "it reported an engine FerriScribe does not know ({})",
                        answer.active_engine
                    )));
                }
                Err(e) => return Err(unresolved(e.to_string())),
            };
            Ok(Some(engine))
        }
    }
}

/// Apply the engine/language rule to the providers that will upload. A
/// refusal happens before anything is sent; a resolved engine binds the
/// upload to it.
pub(crate) async fn language_guard(
    dispatch: &mut Dispatch,
    config: &medical_core::types::settings::AppConfig,
    language: Option<&str>,
) -> AppResult<()> {
    let Some(remote) = dispatch.remote.clone() else {
        return Ok(());
    };
    if let Some(engine) = plan_upload(&remote, config, language).await? {
        dispatch.stt = Some(remote.pinned(engine));
    }
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use std::time::Duration;

    use wiremock::matchers::{header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use medical_core::error::AppError;

    use super::{ProbeSpec, probe_endpoint_reachable_inner, test_models_endpoint};

    #[tokio::test]
    async fn local_preflight_never_opens_a_broken_key_store_but_remote_fails_closed() {
        use medical_core::{
            preflight::CommandKind,
            types::settings::{AppConfig, LocalSttEngine, SttMode},
        };
        let dir = tempfile::tempdir().unwrap();
        let (mut state, _) =
            crate::commands::generation::test_helpers::build_test_state_with_recording(
                AppConfig::default(),
                "synthetic",
            )
            .await;
        state.keys = std::sync::Arc::new(
            medical_security::key_storage::KeyStorage::open(dir.path()).unwrap(),
        );
        std::fs::write(dir.path().join("keys.json"), b"invalid JSON").unwrap();
        for engine in [LocalSttEngine::Whisper, LocalSttEngine::Cohere] {
            let config = AppConfig {
                local_stt_engine: engine,
                ..Default::default()
            };
            super::preflight_for_command(&state, CommandKind::Transcribe, &config)
                .await
                .unwrap();
            super::preflight_for_command(&state, CommandKind::Chat, &config)
                .await
                .unwrap();
        }
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200))
            .expect(0)
            .mount(&server)
            .await;
        let config = AppConfig {
            stt_mode: SttMode::Remote,
            stt_remote_host: "localhost.".into(),
            stt_remote_port: server.address().port(),
            ..Default::default()
        };
        assert!(
            super::preflight_for_command(&state, CommandKind::Transcribe, &config)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn command_preflight_reads_the_active_provider_bearer_from_keys() {
        use crate::commands::generation::test_helpers::build_test_state_with_recording;
        use medical_core::{
            preflight::CommandKind,
            types::settings::{AppConfig, SttMode},
        };
        use wiremock::matchers::{header, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .and(header("authorization", "Bearer synthetic"))
            .respond_with(ResponseTemplate::new(200))
            .expect(2)
            .mount(&server)
            .await;
        let config = AppConfig {
            ai_provider: "omlx".into(),
            omlx_host: "localhost.".into(),
            omlx_port: server.address().port(),
            stt_mode: SttMode::Remote,
            stt_remote_host: "localhost.".into(),
            stt_remote_port: server.address().port(),
            ..Default::default()
        };
        let (state, _) = build_test_state_with_recording(config.clone(), "synthetic").await;
        state.keys.store_key("omlx_api_key", "synthetic").unwrap();
        state
            .keys
            .store_key("stt_remote_api_key", "synthetic")
            .unwrap();
        super::preflight_for_command(&state, CommandKind::Chat, &config)
            .await
            .unwrap();
        super::preflight_for_command(&state, CommandKind::Transcribe, &config)
            .await
            .unwrap();
    }

    /// A pairing fixture for this test process, removed again when dropped —
    /// on a failed assertion too, so no later test inherits a pairing.
    pub(crate) struct PairedFixture(std::path::PathBuf);

    impl Drop for PairedFixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
            crate::state::invalidate_pairing_cache();
        }
    }

    /// Pair this test process to `whisper_port` on `host`: the fixture the
    /// provider rebuild reads to decide which server is "the paired one".
    /// Callers hold `sharing::test_app_data_guard()` for as long as they
    /// keep the returned fixture.
    pub(crate) fn pair_whisper_to(host: &str, whisper_port: u16) -> PairedFixture {
        let paired = crate::commands::sharing::PairedConnection {
            lan: Some(host.into()),
            tailscale: None,
            label: "fixture".into(),
            ports: medical_sharing::qr::PairPorts {
                pairing: 18081,
                whisper: whisper_port,
                ollama: 18083,
                lmstudio: None,
                omlx: None,
                vocab: None,
            },
            tls_fingerprint: None,
        };
        let path = crate::commands::sharing::test_app_data_dir()
            .unwrap()
            .join("sharing-paired.json");
        std::fs::write(&path, serde_json::to_vec(&paired).unwrap()).unwrap();
        crate::state::invalidate_pairing_cache();
        PairedFixture(path)
    }

    /// The remote provider `reinit_from_snapshot` publishes for `config`,
    /// built exactly as `reinit_providers` builds it — plus the scratch data
    /// directory, which the caller keeps alive for as long as it uses the
    /// provider.
    async fn rebuilt_remote_provider(
        config: medical_core::types::settings::AppConfig,
    ) -> (
        std::sync::Arc<medical_stt_providers::remote_provider::RemoteSttProvider>,
        tempfile::TempDir,
    ) {
        use crate::commands::generation::test_helpers::build_test_state_with_recording;
        let (mut state, _) = build_test_state_with_recording(config, "synthetic").await;
        // A scratch data directory, never this machine's real one.
        let data = tempfile::tempdir().unwrap();
        state.data_dir = data.path().to_owned();
        let snapshot = super::capture_provider_snapshot(&state).await.unwrap();
        super::reinit_from_snapshot(&state, snapshot).await.unwrap();
        let provider = state
            .remote_stt_provider
            .read()
            .await
            .clone()
            .expect("remote provider rebuilt");
        (provider, data)
    }

    /// One second of silence, as a recording's upload would carry it.
    fn silence() -> (
        medical_core::types::stt::AudioData,
        medical_core::types::stt::SttConfig,
    ) {
        (
            medical_core::types::stt::AudioData {
                samples: vec![0.0; 16_000],
                sample_rate: 16_000,
                channels: 1,
            },
            medical_core::types::stt::SttConfig::default(),
        )
    }

    /// SC-5 (backend half): switching the remote engine is an ordinary
    /// settings save followed by `reinit_providers` — the newly saved
    /// `stt_remote_engine` must reach the provider that path builds, on the
    /// wire, for the PAIRED server it was chosen for.
    #[tokio::test]
    async fn reinit_applies_the_saved_remote_engine_to_the_provider() {
        use crate::commands::sharing;
        use medical_core::traits::SttProvider;
        use medical_core::types::settings::{AppConfig, LocalSttEngine, SttMode};
        use tokio_util::sync::CancellationToken;
        let _serial = sharing::test_app_data_guard().await;
        let _strings = crate::testutil::StringSecretMockGuard::empty();
        let office = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/audio/transcriptions"))
            .and(header("x-ferriscribe-stt-engine", "cohere"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"text": "ok", "segments": []})),
            )
            .expect(1)
            .mount(&office)
            .await;
        // The paired office server IS this mock: an engine choice applies
        // to that server alone.
        let _paired = pair_whisper_to("127.0.0.1", office.address().port());

        let (provider, _data_dir) = rebuilt_remote_provider(AppConfig {
            stt_mode: SttMode::Remote,
            stt_remote_host: "127.0.0.1".into(),
            stt_remote_port: office.address().port(),
            stt_remote_engine: Some(LocalSttEngine::Cohere),
            ..Default::default()
        })
        .await;

        let (audio, stt_config) = silence();
        provider
            .transcribe(audio, stt_config, CancellationToken::new())
            .await
            .expect("transcribe with the saved engine");
        office.verify().await;
    }

    /// W1.a (backend half, through the real rebuild): a Cohere choice made
    /// for the paired server is RETAINED when transcription is pointed at a
    /// different server — and must not be sent there. That server's engine
    /// is unknown; deciding it from the stale choice is exactly the false
    /// restriction (languages disabled, uploads refused) W1.a names.
    #[tokio::test]
    async fn a_retained_engine_choice_is_not_sent_to_a_custom_server() {
        use crate::commands::sharing;
        use medical_core::traits::SttProvider;
        use medical_core::types::settings::{AppConfig, LocalSttEngine, SttMode};
        use tokio_util::sync::CancellationToken;
        let _serial = sharing::test_app_data_guard().await;
        let _strings = crate::testutil::StringSecretMockGuard::empty();
        let office = MockServer::start().await;
        let custom = MockServer::start().await;
        // Mounted FIRST, so an upload that still names Cohere is answered
        // here — and fails the test.
        Mock::given(method("POST"))
            .and(path("/v1/audio/transcriptions"))
            .and(header("x-ferriscribe-stt-engine", "cohere"))
            .respond_with(ResponseTemplate::new(500))
            .expect(0)
            .mount(&custom)
            .await;
        Mock::given(method("POST"))
            .and(path("/v1/audio/transcriptions"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"text": "ok", "segments": []})),
            )
            .expect(1)
            .mount(&custom)
            .await;
        // Paired to one office server with Cohere chosen; transcription is
        // then pointed at ANOTHER server, which keeps the saved choice.
        let _paired = pair_whisper_to("127.0.0.1", office.address().port());

        let (provider, _data_dir) = rebuilt_remote_provider(AppConfig {
            stt_mode: SttMode::Remote,
            stt_remote_host: "127.0.0.1".into(),
            stt_remote_port: custom.address().port(),
            stt_remote_engine: Some(LocalSttEngine::Cohere),
            ..Default::default()
        })
        .await;

        let (audio, stt_config) = silence();
        provider
            .transcribe(audio, stt_config, CancellationToken::new())
            .await
            .expect("the custom server transcribes without the stale choice");
        custom.verify().await;
    }

    /// A provider snapshot captured BEFORE an engine-only save is pinned to
    /// the previous engine, so the save must retire it: it may no longer
    /// publish over the engine the user just chose.
    #[tokio::test]
    async fn an_engine_only_save_retires_snapshots_captured_before_it() {
        use crate::commands::generation::test_helpers::build_test_state_with_recording;
        use crate::commands::{settings::save_settings_config, sharing};
        use medical_core::types::settings::{AppConfig, LocalSttEngine, SttMode};
        let _serial = sharing::test_app_data_guard().await;
        let _strings = crate::testutil::StringSecretMockGuard::empty();
        let paired_path = sharing::test_app_data_dir()
            .unwrap()
            .join("sharing-paired.json");
        if paired_path.exists() {
            std::fs::remove_file(paired_path).unwrap();
        }
        let before = AppConfig {
            stt_mode: SttMode::Remote,
            stt_remote_host: "127.0.0.1".into(),
            stt_remote_port: 18082,
            stt_remote_engine: Some(LocalSttEngine::Whisper),
            ..Default::default()
        };
        let (state, _) = build_test_state_with_recording(before.clone(), "synthetic").await;
        let stale = super::capture_provider_snapshot(&state).await.unwrap();

        let mut after = before.clone();
        after.stt_remote_engine = Some(LocalSttEngine::Cohere);
        save_settings_config(&state, &after, None).await.unwrap();

        assert!(
            !super::publish_stt_snapshot(&state, stale).await,
            "a snapshot captured before the save must no longer publish"
        );
    }

    #[tokio::test]
    async fn stt_download_does_not_skip_full_ai_reinitialization() {
        use crate::commands::{
            generation::test_helpers::build_test_state_with_recording,
            settings::save_settings_config, sharing,
        };
        use medical_core::{
            traits::AiProvider,
            types::settings::{AppConfig, LocalSttEngine},
        };
        let _serial = sharing::test_app_data_guard().await;
        let _strings = crate::testutil::StringSecretMockGuard::empty();
        let paired_path = sharing::test_app_data_dir()
            .unwrap()
            .join("sharing-paired.json");
        if paired_path.exists() {
            std::fs::remove_file(paired_path).unwrap();
        }
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "data": [{"id": "configured-model"}], "models": [{"name": "configured-model"}]
            })))
            .expect(4)
            .mount(&server)
            .await;
        let data = tempfile::tempdir().unwrap();
        let old = AppConfig {
            ai_provider: "ollama".into(),
            ..AppConfig::default()
        };
        let (mut state, _) = build_test_state_with_recording(old.clone(), "synthetic").await;
        state.data_dir = data.path().to_owned();
        assert_eq!(
            state.ai_providers.lock().await.active().unwrap().name(),
            "ollama"
        );
        let mut config = old;
        config.ai_provider = "omlx".into();
        config.omlx_host = "127.0.0.1".into();
        config.omlx_port = server.address().port();
        config.ollama_host = "127.0.0.1".into();
        config.ollama_port = server.address().port();
        config.lmstudio_host = "127.0.0.1".into();
        config.lmstudio_port = server.address().port();
        config.local_stt_engine = LocalSttEngine::Cohere;
        config.cohere_model = "cohere-transcribe-2.0-nano".into();
        save_settings_config(&state, &config, None).await.unwrap();
        // Pause the full command at its snapshot boundary, finish an STT-only
        // download rebuild, then resume the SAME full-command implementation.
        let paused_full = super::capture_provider_snapshot(&state).await.unwrap();
        super::rebuild_stt_after_download(&state).await.unwrap();
        let current_stt = state.stt_providers.lock().await.clone().unwrap();
        let available = super::reinit_from_snapshot(&state, paused_full)
            .await
            .unwrap();
        assert!(available.contains(&"omlx".to_string()));
        assert!(std::sync::Arc::ptr_eq(
            &current_stt,
            state.stt_providers.lock().await.as_ref().unwrap()
        ));
        let dispatch = state.ai_providers.lock().await.get_active_arc().unwrap();
        assert_eq!(dispatch.name(), "omlx");
        assert_eq!(
            dispatch.available_models().await.unwrap()[0].id,
            "configured-model"
        );
        let omlx = state.omlx_provider.read().await.clone().unwrap();
        let ollama = state.ollama_provider.read().await.clone().unwrap();
        let lmstudio = state.lmstudio_provider.read().await.clone().unwrap();
        assert_eq!(
            omlx.available_models().await.unwrap()[0].id,
            "configured-model"
        );
        assert_eq!(
            ollama.available_models().await.unwrap()[0].id,
            "configured-model"
        );
        assert_eq!(
            lmstudio.available_models().await.unwrap()[0].id,
            "configured-model"
        );
        let typed_dispatch: std::sync::Arc<dyn AiProvider> = omlx;
        assert!(std::sync::Arc::ptr_eq(&dispatch, &typed_dispatch));
        assert_eq!(
            state.stt_providers.lock().await.as_ref().unwrap().name(),
            "cohere-local"
        );
        assert!(state.remote_stt_provider.read().await.is_none());
        assert!(state.local_stt_provider.read().await.is_none());
        server.verify().await;
    }

    #[tokio::test]
    async fn remote_snapshot_cannot_publish_after_unpair_completes() {
        use crate::commands::{generation::test_helpers::build_test_state_with_recording, sharing};
        use medical_core::types::settings::{AppConfig, SttMode};
        let _serial = sharing::test_app_data_guard().await;
        let _strings = crate::testutil::StringSecretMockGuard::empty();
        let data = tempfile::tempdir().unwrap();
        let (mut state, _) = build_test_state_with_recording(
            AppConfig {
                stt_mode: SttMode::Remote,
                stt_remote_host: "127.0.0.1".into(),
                stt_remote_port: 18082,
                ..AppConfig::default()
            },
            "synthetic",
        )
        .await;
        state.data_dir = data.path().to_owned();
        let paired = sharing::PairedConnection {
            lan: Some("127.0.0.1".into()),
            tailscale: None,
            label: "fixture".into(),
            ports: medical_sharing::qr::PairPorts {
                pairing: 18081,
                whisper: 18082,
                ollama: 18083,
                lmstudio: None,
                omlx: None,
                vocab: None,
            },
            tls_fingerprint: None,
        };
        let path = sharing::test_app_data_dir()
            .unwrap()
            .join("sharing-paired.json");
        std::fs::write(&path, serde_json::to_vec(&paired).unwrap()).unwrap();
        medical_security::keychain::set_string_secret(
            medical_security::keychain::KEYCHAIN_SHARING_BEARER_ACCOUNT,
            "synthetic-bearer",
        )
        .unwrap();
        let paused = super::capture_provider_snapshot(&state).await.unwrap();
        assert_eq!(
            paused.endpoints.whisper.as_ref().unwrap().bearer.as_deref(),
            Some("synthetic-bearer")
        );
        sharing::pairing::unpair_inner(&state).await.unwrap();
        assert!(!super::publish_stt_snapshot(&state, paused).await);
        assert!(state.remote_stt_provider.read().await.is_none());
        assert_eq!(
            state.stt_providers.lock().await.as_ref().unwrap().name(),
            "local"
        );
    }

    #[tokio::test]
    async fn delayed_model_a_and_post_download_snapshots_cannot_replace_b() {
        use crate::commands::{
            generation::test_helpers::build_test_state_with_recording, models::delete_cohere_model,
            settings::save_settings_config, sharing,
        };
        use medical_core::types::settings::{AppConfig, LocalSttEngine};
        let _serial = sharing::test_app_data_guard().await;
        let _strings = crate::testutil::StringSecretMockGuard::empty();
        let data = tempfile::tempdir().unwrap();
        let config = AppConfig {
            local_stt_engine: LocalSttEngine::Cohere,
            ..AppConfig::default()
        };
        let (mut state, _) = build_test_state_with_recording(config.clone(), "synthetic").await;
        state.data_dir = data.path().to_owned();
        let a = medical_stt_providers::models::cohere_model_path(data.path(), &config.cohere_model)
            .unwrap();
        std::fs::create_dir_all(&a).unwrap();
        let paused_a = super::capture_provider_snapshot(&state).await.unwrap();
        let save_only_a = super::ProviderSnapshot {
            config: paused_a.config.clone(),
            endpoints: crate::commands::sharing::PairedEndpoints {
                ollama: paused_a.endpoints.ollama.clone(),
                lmstudio: paused_a.endpoints.lmstudio.clone(),
                omlx: paused_a.endpoints.omlx.clone(),
                whisper: paused_a.endpoints.whisper.clone(),
            },
            generation: paused_a.generation,
            ai_generation: paused_a.ai_generation,
        };
        let mut b = config.clone();
        b.cohere_model = "cohere-transcribe-2.0-nano".into();
        save_settings_config(&state, &b, None).await.unwrap();
        // Isolate save invalidation: no later capture/rebuild has advanced the revision.
        assert!(!super::publish_stt_snapshot(&state, save_only_a).await);
        super::rebuild_stt_after_download(&state).await.unwrap();
        let live_b = state.stt_providers.lock().await.clone().unwrap();
        delete_cohere_model(&state, &config.cohere_model)
            .await
            .unwrap();
        assert!(!a.exists());
        assert!(!super::publish_stt_snapshot(&state, paused_a).await);
        assert!(std::sync::Arc::ptr_eq(
            &live_b,
            state.stt_providers.lock().await.as_ref().unwrap()
        ));
        assert!(state.remote_stt_provider.read().await.is_none());
        // A delayed post-download request also captures the current B config,
        // rather than reusing the selection from when its download began.
        super::rebuild_stt_after_download(&state).await.unwrap();
        assert_eq!(
            crate::commands::load_app_config(&state.db, "test")
                .await
                .unwrap()
                .cohere_model,
            b.cohere_model
        );
        assert!(!a.exists());
    }

    fn omlx_spec() -> ProbeSpec {
        ProbeSpec {
            service: "oMLX",
            path: "/v1/models",
            array_key: "data",
            timeout: Duration::from_secs(5),
            installed_wording: false,
            err: |m| AppError::ai_provider(m),
        }
    }

    #[tokio::test]
    async fn test_models_endpoint_omlx_counts_models_from_data_array() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "data": [{"id": "qwen3-8b"}, {"id": "llama-8b"}]
            })))
            .expect(1)
            .mount(&server)
            .await;

        let parsed: reqwest::Url = server.uri().parse().unwrap();
        let host = parsed.host_str().unwrap().to_string();
        let port = parsed.port().unwrap();

        let client = reqwest::Client::new();
        let msg = test_models_endpoint(&client, &host, port, None, &omlx_spec())
            .await
            .expect("mocked /v1/models should succeed");
        assert_eq!(msg, "Connected — 2 models available");
        server.verify().await;
    }

    #[tokio::test]
    async fn test_models_endpoint_omlx_connection_refused_errors() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);

        let client = reqwest::Client::new();
        let result = test_models_endpoint(&client, "127.0.0.1", port, None, &omlx_spec()).await;
        let err = result.expect_err("dead port must error");
        assert!(
            matches!(
                err,
                AppError::AiProvider { .. } | AppError::EndpointOffline { .. }
            ),
            "transport failure must surface as a provider error; got {err:?}"
        );
    }

    #[tokio::test]
    async fn probe_endpoint_reachable_returns_ok_on_any_2xx() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(ResponseTemplate::new(200).set_body_string("{}"))
            .mount(&server)
            .await;

        let parsed: reqwest::Url = server.uri().parse().unwrap();
        let host = parsed.host_str().unwrap().to_string();
        let port = parsed.port().unwrap();

        let client = reqwest::Client::new();
        let result = probe_endpoint_reachable_inner(
            &client,
            medical_core::error::ServiceKind::RemoteStt,
            "Whisper STT".to_string(),
            host,
            port,
            "/v1/models".to_string(),
            None,
        )
        .await;

        assert!(result.is_ok(), "200 should be Ok; got {result:?}");
    }

    #[tokio::test]
    async fn probe_endpoint_reachable_returns_ok_on_404() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(ResponseTemplate::new(404).set_body_string("File Not Found"))
            .mount(&server)
            .await;

        let parsed: reqwest::Url = server.uri().parse().unwrap();
        let host = parsed.host_str().unwrap().to_string();
        let port = parsed.port().unwrap();

        let client = reqwest::Client::new();
        let result = probe_endpoint_reachable_inner(
            &client,
            medical_core::error::ServiceKind::RemoteStt,
            "Whisper STT".to_string(),
            host,
            port,
            "/v1/models".to_string(),
            None,
        )
        .await;

        assert!(
            result.is_ok(),
            "404 means 'server alive, route absent' — must be Ok for reachability; got {result:?}"
        );
    }

    #[tokio::test]
    async fn probe_endpoint_reachable_returns_endpoint_offline_on_401() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(ResponseTemplate::new(401))
            .mount(&server)
            .await;

        let parsed: reqwest::Url = server.uri().parse().unwrap();
        let host = parsed.host_str().unwrap().to_string();
        let port = parsed.port().unwrap();

        let client = reqwest::Client::new();
        let result = probe_endpoint_reachable_inner(
            &client,
            medical_core::error::ServiceKind::RemoteStt,
            "Whisper STT".to_string(),
            host,
            port,
            "/v1/models".to_string(),
            None,
        )
        .await;

        let err = result.expect_err("401 must surface as Err so the pill reflects auth issues");
        assert!(
            matches!(err, AppError::EndpointOffline { .. }),
            "auth failure must produce EndpointOffline; got {err:?}"
        );
    }

    #[tokio::test]
    async fn probe_endpoint_reachable_forwards_bearer_when_provided() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .and(wiremock::matchers::header(
                "authorization",
                "Bearer secret-token",
            ))
            .respond_with(ResponseTemplate::new(200).set_body_string("{}"))
            .mount(&server)
            .await;

        let parsed: reqwest::Url = server.uri().parse().unwrap();
        let host = parsed.host_str().unwrap().to_string();
        let port = parsed.port().unwrap();

        let client = reqwest::Client::new();
        let result = probe_endpoint_reachable_inner(
            &client,
            medical_core::error::ServiceKind::RemoteStt,
            "Whisper STT".to_string(),
            host,
            port,
            "/v1/models".to_string(),
            Some("secret-token".to_string()),
        )
        .await;

        assert!(
            result.is_ok(),
            "authenticated 200 should be Ok; got {result:?}"
        );
    }

    #[tokio::test]
    async fn probe_endpoint_reachable_returns_endpoint_offline_on_connect_refused() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);

        let client = reqwest::Client::new();
        let result = probe_endpoint_reachable_inner(
            &client,
            medical_core::error::ServiceKind::RemoteStt,
            "Whisper STT".to_string(),
            "127.0.0.1".to_string(),
            port,
            "/v1/models".to_string(),
            None,
        )
        .await;

        let err = result.expect_err("connect refused must error");
        assert!(matches!(err, AppError::EndpointOffline { .. }));
    }

    #[tokio::test]
    async fn captured_ai_dispatch_stays_isolated_across_concurrent_endpoint_mutation() {
        use crate::commands::generation::test_helpers::build_test_state_with_recording;
        use medical_core::types::{RemoteEndpoint, settings::AppConfig};

        let server_a = MockServer::start().await;
        let server_b = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .and(header("authorization", "Bearer token-a"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "data": [{"id": "model-a"}]
            })))
            .expect(1)
            .mount(&server_a)
            .await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200))
            .expect(0)
            .mount(&server_b)
            .await;

        let config = AppConfig {
            ai_provider: "omlx".into(),
            omlx_host: "127.0.0.1".into(),
            omlx_port: server_a.address().port(),
            ..Default::default()
        };
        let (state, _) = build_test_state_with_recording(config.clone(), "synthetic").await;
        let ep_a = RemoteEndpoint {
            lan: Some("127.0.0.1".into()),
            tailscale: None,
            port: server_a.address().port(),
            bearer: Some("token-a".into()),
            tls_fingerprint: None,
        };
        let mut handles =
            crate::state::init_ai_providers(&config, Some(&state.keys), None, None, Some(ep_a));
        handles.registry.set_active("omlx");
        {
            let mutation = medical_stt_providers::models::cohere_settings_lock().await;
            super::publish_ai_locked(&state, handles, &mutation).await;
        }

        // Capture frozen dispatch BEFORE concurrent endpoint mutation.
        let dispatch = super::capture_active_ai_dispatch(&state)
            .await
            .expect("capture active ai dispatch");
        assert!(dispatch.bound.is_some());

        // Mutate the live provider to point at server_b with token-b.
        let ep_b = RemoteEndpoint {
            lan: Some("127.0.0.1".into()),
            tailscale: None,
            port: server_b.address().port(),
            bearer: Some("token-b".into()),
            tls_fingerprint: None,
        };
        state
            .omlx_provider
            .read()
            .await
            .clone()
            .unwrap()
            .set_endpoint(Some(ep_b), false)
            .await
            .unwrap();

        // Preflight and call through the frozen dispatch STILL hit server_a with token-a!
        super::preflight_ai_dispatch(
            &state,
            medical_core::preflight::CommandKind::Chat,
            &config,
            &dispatch,
        )
        .await
        .expect("bound preflight");
        let models = dispatch.provider.available_models().await.unwrap();
        assert_eq!(models[0].id, "model-a");
        server_a.verify().await;
        server_b.verify().await;
    }

    #[tokio::test]
    async fn stale_reinit_snapshot_does_not_publish_ai_after_ai_generation_bump() {
        use crate::commands::{
            generation::test_helpers::build_test_state_with_recording,
            settings::save_settings_config, sharing,
        };
        use medical_core::types::settings::AppConfig;

        let _serial = sharing::test_app_data_guard().await;
        let _strings = crate::testutil::StringSecretMockGuard::empty();
        sharing::test_unpair();
        let data = tempfile::tempdir().unwrap();
        let initial = AppConfig {
            ai_provider: "ollama".into(),
            ..Default::default()
        };
        let (mut state, _) = build_test_state_with_recording(initial.clone(), "synthetic").await;
        state.data_dir = data.path().to_owned();

        // Publish initial AI providers cleanly.
        let snap1 = super::capture_provider_snapshot(&state).await.unwrap();
        super::reinit_from_snapshot(&state, snap1).await.unwrap();
        let live_initial = state.ollama_provider.read().await.clone().unwrap();

        // Capture a snapshot that pauses before a newer AI config save bumps ai_generation.
        let paused = super::capture_provider_snapshot(&state).await.unwrap();
        let mut updated = initial.clone();
        updated.ai_provider = "omlx".into();
        save_settings_config(&state, &updated, None).await.unwrap();

        // The stale snapshot must NOT overwrite the live AI providers.
        super::reinit_from_snapshot(&state, paused).await.unwrap();
        assert!(
            std::sync::Arc::ptr_eq(
                &live_initial,
                state.ollama_provider.read().await.as_ref().unwrap()
            ),
            "stale reinit snapshot must not publish AI providers after ai_generation advanced"
        );
    }

    #[tokio::test]
    async fn capture_provider_snapshot_uses_pairing_cache_and_invalidates_on_unpair() {
        use crate::commands::{generation::test_helpers::build_test_state_with_recording, sharing};
        use medical_core::types::settings::{AppConfig, SttMode};

        let _serial = sharing::test_app_data_guard().await;
        let _strings = crate::testutil::StringSecretMockGuard::with_secrets(
            std::collections::HashMap::from([(
                medical_security::keychain::KEYCHAIN_SHARING_BEARER_ACCOUNT.to_string(),
                "cached-bearer".to_string(),
            )]),
        );

        let _paired = pair_whisper_to("127.0.0.1", 18082);
        let data = tempfile::tempdir().unwrap();
        let (mut state, _) = build_test_state_with_recording(
            AppConfig {
                stt_mode: SttMode::Remote,
                stt_remote_host: "127.0.0.1".into(),
                stt_remote_port: 18082,
                ..Default::default()
            },
            "synthetic",
        )
        .await;
        state.data_dir = data.path().to_owned();

        let snap1 = super::capture_provider_snapshot(&state).await.unwrap();
        let snap2 = super::capture_provider_snapshot(&state).await.unwrap();
        assert_eq!(
            snap1.endpoints.whisper.as_ref().unwrap().bearer.as_deref(),
            Some("cached-bearer")
        );
        assert_eq!(
            snap2.endpoints.whisper.as_ref().unwrap().bearer.as_deref(),
            Some("cached-bearer")
        );
        assert_eq!(
            state.pairing_cache.paired_miss_count(),
            1,
            "second capture_provider_snapshot must hit AppState::pairing_cache for metadata"
        );
        assert_eq!(
            state.pairing_cache.bearer_miss_count(),
            1,
            "second capture_provider_snapshot must hit AppState::pairing_cache for bearer"
        );

        // Unpair must invalidate pairing_cache so subsequent snapshots see unpaired state.
        sharing::pairing::unpair_inner(&state).await.unwrap();
        let snap_after = super::capture_provider_snapshot(&state).await.unwrap();
        assert!(
            snap_after.endpoints.whisper.is_none(),
            "post-unpair snapshot must not see stale cached pairing endpoints"
        );
        assert_eq!(
            state.pairing_cache.paired_miss_count(),
            2,
            "unpair must invalidate pairing_cache and trigger a fresh metadata read"
        );
    }

    #[test]
    fn origin_host_extraction_fails_closed_on_malformed_or_hostless_urls() {
        assert!(!super::is_loopback_origin_host(""));
        assert!(super::is_loopback_origin_host("localhost"));
        assert!(super::is_loopback_origin_host("127.0.0.1"));
        assert!(super::is_loopback_origin_host("[::1]"));
        assert!(!super::is_loopback_origin_host("192.168.1.10"));

        for bad in [
            "",
            "not-a-url",
            "://missing-scheme",
            "mailto:user@example.com",
        ] {
            let err = super::extract_origin_host(bad).expect_err("must fail closed");
            assert!(matches!(err, AppError::InvalidEndpoint { .. }), "{err:?}");
        }
        assert_eq!(
            super::extract_origin_host("http://192.168.1.50:11434").unwrap(),
            "192.168.1.50"
        );
        assert_eq!(
            super::extract_origin_host("http://[::1]:11434").unwrap(),
            "[::1]"
        );
    }

    #[tokio::test]
    async fn preflight_ai_dispatch_proceeds_on_post_connect_response_timeout_and_fails_on_closed_port()
     {
        use crate::commands::generation::test_helpers::build_test_state_with_recording;
        use medical_ai_providers::http_client::RetryConfig;
        use medical_ai_providers::ollama::OllamaProvider;
        use medical_core::error::OfflineReason;
        use medical_core::preflight::CommandKind;
        use medical_core::types::settings::AppConfig;
        use std::sync::Arc;
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/tags"))
            .respond_with(ResponseTemplate::new(200).set_delay(std::time::Duration::from_secs(7)))
            .mount(&server)
            .await;

        let port = server.address().port();
        let cfg = AppConfig {
            ai_provider: "ollama".into(),
            ollama_host: "localhost.".into(),
            ollama_port: port,
            ..Default::default()
        };
        let (state, _) = build_test_state_with_recording(cfg.clone(), "synthetic").await;
        let url = format!("http://localhost.:{port}");
        let provider = OllamaProvider::new(Some(&url), false, None, RetryConfig::default())
            .expect("build ollama provider");
        let bound = provider.bound().await;
        let dispatch = super::AiDispatch {
            provider: Arc::new(provider),
            bound: Some(bound),
        };

        let res =
            super::preflight_ai_dispatch(&state, CommandKind::GenerateSoap, &cfg, &dispatch).await;
        assert!(
            res.is_ok(),
            "preflight_ai_dispatch must proceed on post-connect response timeout; got {res:?}"
        );

        // Closed port on a non-loopback-skipped host still fails immediately with ConnectionRefused.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let closed_port = listener.local_addr().unwrap().port();
        drop(listener);
        let closed_url = format!("http://localhost.:{closed_port}");
        let closed_provider =
            OllamaProvider::new(Some(&closed_url), false, None, RetryConfig::default())
                .expect("build closed ollama provider");
        let closed_bound = closed_provider.bound().await;
        let closed_dispatch = super::AiDispatch {
            provider: Arc::new(closed_provider),
            bound: Some(closed_bound),
        };
        let err =
            super::preflight_ai_dispatch(&state, CommandKind::GenerateSoap, &cfg, &closed_dispatch)
                .await
                .expect_err("closed port must fail preflight_ai_dispatch");
        assert!(
            matches!(
                err,
                AppError::EndpointOffline {
                    reason: OfflineReason::ConnectionRefused,
                    ..
                }
            ),
            "expected ConnectionRefused, got {err:?}"
        );
    }
}
