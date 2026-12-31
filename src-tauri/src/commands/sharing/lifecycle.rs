//! Office-server lifecycle: start / stop / status. Owns the heavy
//! `start_sharing_inner` body and the `build_sharing_config` builder.

use std::sync::Arc;

use medical_core::error::{AppError, AppResult};
use medical_sharing::{SharingConfig, SharingService};
use tauri::State;

use crate::state::AppState;

use super::{ServerConfig, SharingStatusDto, delete_server_config, write_server_config};

#[tauri::command]
pub async fn start_sharing(
    state: State<'_, AppState>,
    app_handle: tauri::AppHandle,
    friendly_name: String,
) -> AppResult<()> {
    let _ = state;
    tokio::spawn(async move {
        use tauri::Manager;
        let state = app_handle.state::<AppState>();
        start_sharing_inner(&state, friendly_name.clone(), app_handle.clone()).await?;
        write_server_config(&ServerConfig {
            version: 1,
            friendly_name,
        })
    })
    .await
    .map_err(crate::commands::join_err)?
}

/// Body of the `start_sharing` command, factored out so the app-startup
/// auto-resume hook can call exactly the same logic without going through
/// the Tauri command dispatcher. Does NOT persist `sharing-server.json` —
/// that's the caller's concern (auto-resume reads it; the Tauri command
/// writes it).
///
/// `app_handle` is used to emit `sharing-readiness-changed` events to the
/// frontend when the ReadinessWatcher brings a late-arriving upstream online,
/// and by the vocab API to emit recording-refresh events. It is a required
/// (non-optional) parameter so the invariant is enforced at compile time.
pub async fn start_sharing_inner(
    state: &AppState,
    friendly_name: String,
    app_handle: tauri::AppHandle,
) -> AppResult<()> {
    // Serialize the WHOLE start against stop/other starts. The old slot
    // check alone let a Stop land mid-start (slot still empty), return Ok,
    // and the start then finished installing a running server the user had
    // stopped. Holding this across start() only delays concurrent
    // lifecycle ops — status polling reads the sharing slot, never this.
    let _lifecycle = state.sharing_lifecycle.lock().await;
    let _mutation = medical_stt_providers::models::cohere_settings_lock().await;
    let settings = crate::commands::load_app_config(&state.db, "sharing start").await?;
    let config = build_sharing_config(state, friendly_name, &settings).await?;
    start_sharing_locked(state, config, Some(app_handle), None).await
}

async fn start_sharing_locked(
    state: &AppState,
    cfg: SharingConfig,
    app_handle: Option<tauri::AppHandle>,
    model_start_timeout: Option<std::time::Duration>,
) -> AppResult<()> {
    {
        let sharing_slot = state.sharing.read().await;
        if sharing_slot.is_some() {
            return Err(AppError::Other("sharing already running".into()));
        }
    }
    // The ReadinessWatcher's probe client has no dependency on the started
    // service — build it before start() so its (rare) failure doesn't need
    // service cleanup.
    let watcher_client = if app_handle.is_some() {
        Some(
            reqwest::Client::builder()
                .connect_timeout(std::time::Duration::from_secs(3))
                .timeout(std::time::Duration::from_secs(3))
                .build()
                .map_err(|e| AppError::Other(e.to_string()))?,
        )
    } else {
        None
    };
    let service =
        start_prepared_sharing_service(cfg, std::time::Duration::from_secs(5), model_start_timeout)
            .await?;
    let vocab_handle = if let Some(app_handle) = app_handle {
        // Spawn the vocab CRUD API on the configured port. Failures here are
        // logged but don't abort sharing — clients on older versions don't
        // expect a vocab API anyway, so they degrade gracefully. The app handle
        // lets the vocab API emit Tauri events to this server's own frontend
        // when a remote client pushes recordings (so the Recordings view
        // refreshes).
        let vocab_handle = match crate::sharing_vocab_api::spawn_with_tls(
            std::sync::Arc::clone(&state.db),
            service.token_store(),
            service.config().vocab_port,
            state.data_dir.clone(),
            app_handle.clone(),
            service.tls_acceptor(),
        )
        .await
        {
            Ok(h) => Some(h),
            Err(e) => {
                tracing::warn!("vocab API failed to start: {e}");
                None
            }
        };
        // Spawn the ReadinessWatcher (10s probe loop) and a tiny forwarder that
        // turns watch-channel changes into a Tauri event the frontend listens to.
        // Layering: SharingService is a library crate with no tauri dep, so the
        // emit() happens here.
        if let Some(watcher_client) = watcher_client {
            service.spawn_readiness_watcher(watcher_client);
        }
        {
            let mut rx = service.readiness_changes();
            let handle = app_handle.clone();
            tauri::async_runtime::spawn(async move {
                use tauri::Emitter;
                // Skip the initial value; only emit on actual changes.
                while rx.changed().await.is_ok() {
                    let _ = handle.emit("sharing-readiness-changed", ());
                }
            });
        }
        // Wire up the persistent Ollama service the wizard promises ("FerriScribe
        // will configure persistent Ollama..."). Idempotent: skip when already
        // installed; surface install failures via warn rather than aborting
        // sharing so that a missing ollama binary or write-protected
        // LaunchAgents directory doesn't block the in-process services.
        use medical_sharing::service_installer::{
            ServiceState, install_persistent_ollama, ollama_service_state,
        };
        if matches!(ollama_service_state(), ServiceState::Missing) {
            // install_persistent_ollama logs its own outcome (installed vs.
            // skipped because port 11434 is already bound externally). Only log
            // here on hard failure.
            if let Err(e) = install_persistent_ollama() {
                tracing::warn!("persistent ollama install failed: {e}");
            }
        }
        vocab_handle
    } else {
        None
    };

    // All fallible wiring runs BEFORE the state slots are assigned: a failure
    // here unwinds (stop service, abort the vocab API) instead of leaving a
    // dead service wedged in `state.sharing` — which would make every later
    // start fail with "sharing already running" while an orphaned vocab API
    // keeps serving PHI over HTTP until restart.
    if let Err(e) = wire_upstream_endpoints(state, service.config()).await {
        if let Some(v) = vocab_handle {
            // Detach before aborting: the forwarders outlive the serve
            // task and would leak otherwise.
            (v.detach)();
            v.server.abort();
            let _ = v.server.await;
        }
        let _ = service.stop().await;
        return Err(e);
    }

    // Brief write lock: just the assignment. Everything above ran unlocked
    // and nothing after this point can fail.
    *state.sharing.write().await = Some(service.clone());
    *state.vocab_api.write().await = vocab_handle;

    Ok(())
}

/// Post-start wiring for the office server's own AI/STT providers: points the
/// providers at the local upstream ports of the service that was JUST started.
/// Runs before `state.sharing` is assigned so a failure unwinds the whole
/// start (see `start_sharing_inner`).
///
/// Reads engine and port identity strictly from `config` (the started
/// `SharingConfig`), NEVER from the database — during a transactional
/// settings switch (`save_settings_with_sharing`), the prepared service is
/// started BEFORE the proposed settings are committed to the DB.
async fn wire_upstream_endpoints(state: &AppState, config: &SharingConfig) -> AppResult<()> {
    // Heavy-box routing: this machine IS the office server, so route AI/STT
    // calls to the upstream services on localhost directly — no proxy hop, no
    // bearer needed. Ports are the upstream ports (Ollama 11434, LM Studio
    // 1234, oMLX 8000, primary STT child on `config.whisper_internal_port`),
    // NOT the proxy ports (11435 / 1235 / 8001 / 8081). Every destination is
    // loopback (`127.0.0.1`), so `allow_public` is always `false`.
    let allow_public = false;
    use medical_core::types::RemoteEndpoint;
    let endpoint = |port: u16| {
        Some(RemoteEndpoint {
            lan: Some("127.0.0.1".to_string()),
            tailscale: None,
            port,
            bearer: None,
            tls_fingerprint: None,
        })
    };
    let local_ollama = endpoint(11434);
    let local_lmstudio = endpoint(config.lmstudio_internal_port.unwrap_or(1234));
    let local_omlx = endpoint(config.omlx_internal_port.unwrap_or(8000));

    {
        let provider = { state.ollama_provider.read().await.clone() };
        if let Some(p) = provider
            && let Err(e) = p.set_endpoint(local_ollama, allow_public).await
        {
            return Err(e);
        }
    }
    {
        let provider = { state.lmstudio_provider.read().await.clone() };
        if let Some(p) = provider
            && let Err(e) = p.set_endpoint(local_lmstudio, allow_public).await
        {
            return Err(e);
        }
    }
    {
        let provider = { state.omlx_provider.read().await.clone() };
        if let Some(p) = provider
            && let Err(e) = p.set_endpoint(local_omlx, allow_public).await
        {
            return Err(e);
        }
    }
    // The office server's primary STT child, which runs the started service's
    // own primary engine on its configured loopback port.
    point_remote_stt_at_local_upstream(
        state,
        config.whisper_internal_port,
        config.primary_stt_engine(),
        allow_public,
    )
    .await
}

/// Point the remote STT provider at this machine's own upstream — the office
/// server's primary child on `port`, which runs `host_engine`.
///
/// The engine travels WITH the routing. Whatever engine this provider asked
/// of the server it followed before was that server's to answer for; the
/// upstream runs the host's own choice, and a language check has to be about
/// THAT engine from the moment the routing changes — not refuse Hindi on
/// behalf of a Cohere the audio is no longer going to.
pub(crate) async fn point_remote_stt_at_local_upstream(
    state: &AppState,
    port: u16,
    host_engine: medical_core::types::settings::LocalSttEngine,
    allow_public: bool,
) -> AppResult<()> {
    use medical_core::types::RemoteEndpoint;
    let local = Some(RemoteEndpoint {
        lan: Some("127.0.0.1".to_string()),
        tailscale: None,
        port,
        bearer: None,
        tls_fingerprint: None,
    });
    let provider = { state.remote_stt_provider.read().await.clone() };
    match provider {
        Some(p) => p.set_endpoint(local, Some(host_engine), allow_public).await,
        None => Ok(()),
    }
}

#[tauri::command]
pub async fn stop_sharing(state: State<'_, AppState>) -> AppResult<()> {
    // Clear the auto-resume marker FIRST — before the lifecycle lock and
    // any await — so an explicit Stop wins over an unrelated startup race
    // (e.g. user stops sharing immediately on launch, before the resume
    // hook gets to the marker). Only this user-driven command clears the
    // persisted server role: the quit-time callers of `stop_sharing_inner`
    // (window close, coordinated quit) kill the whisper child but KEEP the
    // marker, so office-server mode auto-resumes on the next launch.
    delete_server_config();
    stop_sharing_inner(&state).await
}

/// Core stop logic, factored out so the app-close / window-close handler can
/// call it without the Tauri command wrapper. Does NOT clear the persisted
/// `sharing-server.json` auto-resume marker — that's the explicit Stop
/// command's concern (`stop_sharing`), mirroring how `start_sharing_inner`
/// leaves `write_server_config` to its command wrapper.
pub async fn stop_sharing_inner(state: &AppState) -> AppResult<()> {
    // Wait out an in-flight start (see start_sharing_inner): a Stop clicked
    // during a slow start now blocks until the service registers, then
    // cleanly stops it — instead of racing to an empty slot and returning
    // Ok while the start installs a running server behind us.
    let _lifecycle = state.sharing_lifecycle.lock().await;
    stop_sharing_locked(state).await
}

async fn stop_sharing_locked(state: &AppState) -> AppResult<()> {
    // Stop the sharing service, but keep its error for the return: the
    // vocab API teardown below must run regardless — early-returning on a
    // service-stop failure would leave the HTTP API (and its event
    // forwarders) alive after sharing is down.
    let mut service_stop_err = None;
    if let Some(s) = state.sharing.write().await.take()
        && let Err(e) = s.stop().await
    {
        service_stop_err = Some(AppError::Other(e.to_string()));
    }
    if let Some(v) = state.vocab_api.write().await.take() {
        // Unlisten the mobile job forwarders BEFORE aborting the serve
        // task: the listeners are registered on the app handle, not the
        // task, and would keep firing (holding the dead JobRegistry) until
        // the app exits — accumulating two per stop→start cycle.
        (v.detach)();
        v.server.abort();
        let _ = v.server.await;
    }
    if let Some(e) = service_stop_err {
        return Err(e);
    }

    // Restore provider routing to what it was before sharing — under the
    // same per-service ownership every other rebuild applies: a pairing is
    // authority only over the endpoints and keys the saved settings still
    // name. A server the user typed in stays theirs.
    let config = crate::commands::load_app_config(&state.db, "sharing stop").await?;
    let allow_public = config.allow_public_endpoint;
    let paired = state.pairing_cache.load_paired_connection().await;
    let bearer = if paired.is_some() {
        state.pairing_cache.load_sharing_bearer().await
    } else {
        None
    };

    let eps = if let Some(p) = paired {
        super::owned_paired_endpoints_offload(p, bearer, config.clone(), Arc::clone(&state.keys))
            .await?
    } else {
        super::PairedEndpoints {
            ollama: None,
            lmstudio: None,
            omlx: None,
            whisper: None,
        }
    };

    {
        let provider = { state.ollama_provider.read().await.clone() };
        if let Some(p) = provider {
            p.set_endpoint(eps.ollama, allow_public).await?;
        }
    }
    {
        let provider = { state.lmstudio_provider.read().await.clone() };
        if let Some(p) = provider {
            p.set_endpoint(eps.lmstudio, allow_public).await?;
        }
    }
    {
        let provider = { state.omlx_provider.read().await.clone() };
        if let Some(p) = provider {
            p.set_endpoint(eps.omlx, allow_public).await?;
        }
    }
    {
        let provider = { state.remote_stt_provider.read().await.clone() };
        if let Some(p) = provider {
            // The engine choice saved for the paired server applies again —
            // to that server alone.
            let engine = crate::state::remote_engine_preference(&config, eps.whisper.as_ref());
            p.set_endpoint(eps.whisper, engine, allow_public).await?;
        }
    }

    Ok(())
}

pub(crate) fn sharing_stt_changed(
    a: &medical_core::types::settings::AppConfig,
    b: &medical_core::types::settings::AppConfig,
) -> bool {
    a.local_stt_engine != b.local_stt_engine
        || match b.local_stt_engine {
            medical_core::types::settings::LocalSttEngine::Cohere => {
                a.cohere_model != b.cohere_model
            }
            medical_core::types::settings::LocalSttEngine::Whisper => {
                a.whisper_model != b.whisper_model
            }
        }
}

/// The config a failed transactional settings change rolls back to: the
/// running service's start-time config, with the clinical-LLM defaults it
/// advertises RIGHT NOW.
///
/// The advertised defaults are live — every settings save moves them
/// ([`refresh_sharing_defaults`]) while `service.config()` keeps the
/// start-time copy — so a rollback reseeded from the bare config would
/// advertise the model the host had BEFORE its last change.
async fn rollback_sharing_config(state: &AppState) -> Option<SharingConfig> {
    let service = state.sharing.read().await.clone()?;
    let mut config = service.config().clone();
    config.defaults = service.default_ai().await;
    Some(config)
}

/// Prebuild before committing settings. Start consumes that exact prepared
/// configuration; any startup/save failure restores the previous service.
pub(crate) async fn save_settings_with_sharing(
    state: &AppState,
    proposed: &medical_core::types::settings::AppConfig,
    confirmation: Option<u32>,
    app: tauri::AppHandle,
) -> AppResult<()> {
    let _lifecycle = state.sharing_lifecycle.lock().await;
    let mutation = Arc::new(medical_stt_providers::models::cohere_settings_lock().await);
    let previous = crate::commands::load_app_config(&state.db, "sharing settings").await?;
    let current = rollback_sharing_config(state).await;
    let Some(current) = current.filter(|_| sharing_stt_changed(&previous, proposed)) else {
        return crate::commands::settings::save_settings_config_locked(
            state,
            proposed,
            confirmation,
            mutation,
        )
        .await;
    };
    let prepared = build_sharing_config(state, current.friendly_name.clone(), proposed).await?;
    run_prepared_sharing_transaction(
        state,
        current,
        prepared,
        proposed,
        confirmation,
        mutation,
        Some(app),
    )
    .await
}

/// Production transactional switch body: stop the previous service, start and
/// wire `prepared` BEFORE committing `proposed` to the database, and roll back
/// to `current` (re-wiring its actual identity) if startup or commit fails.
async fn run_prepared_sharing_transaction(
    state: &AppState,
    current: SharingConfig,
    prepared: SharingConfig,
    proposed: &medical_core::types::settings::AppConfig,
    confirmation: Option<u32>,
    mutation: Arc<tokio::sync::MutexGuard<'static, ()>>,
    app: Option<tauri::AppHandle>,
) -> AppResult<()> {
    let proposed_identity = (
        prepared.cohere_server_binary.clone(),
        prepared.whisper_model_path.clone(),
    );
    apply_prepared_sharing_change(
        current,
        prepared,
        |config| {
            let check_ready = (
                config.cohere_server_binary.clone(),
                config.whisper_model_path.clone(),
            ) == proposed_identity;
            let app = app.clone();
            Box::pin(async move {
                start_sharing_locked(
                    state,
                    config,
                    app,
                    check_ready.then_some(std::time::Duration::from_secs(60)),
                )
                .await?;
                Ok(())
            })
        },
        || Box::pin(stop_sharing_locked(state)),
        || {
            Box::pin(crate::commands::settings::save_settings_config_locked(
                state,
                proposed,
                confirmation,
                mutation.clone(),
            ))
        },
    )
    .await
}

/// Shared by the production start path and process-level switch regressions.
/// A slow model gets a separate deadline; any failed child is stopped/reaped.
async fn start_prepared_sharing_service(
    config: SharingConfig,
    gate: std::time::Duration,
    model_timeout: Option<std::time::Duration>,
) -> AppResult<Arc<SharingService>> {
    let service = Arc::new(
        SharingService::new(config)
            .map_err(|_| AppError::Config("Cannot prepare Office Sharing".into()))?,
    );
    let result = match service.start_with_gate(gate).await {
        Ok(()) => match model_timeout {
            Some(timeout) => service.wait_for_stt_ready(timeout).await,
            None => Ok(()),
        },
        Err(error) => Err(error),
    };
    if let Err(error) = result {
        let _ = service.stop().await;
        return Err(AppError::Config(error.to_string()));
    }
    Ok(service)
}

type SharingOperation<'a> =
    std::pin::Pin<Box<dyn std::future::Future<Output = AppResult<()>> + Send + 'a>>;

/// Commit only after startup succeeds; rollback uses the original exact config.
async fn apply_prepared_sharing_change<'a>(
    previous: SharingConfig,
    prepared: SharingConfig,
    mut start: impl FnMut(SharingConfig) -> SharingOperation<'a>,
    mut stop: impl FnMut() -> SharingOperation<'a>,
    commit: impl FnOnce() -> SharingOperation<'a>,
) -> AppResult<()> {
    stop().await?;
    let result = match start(prepared).await {
        Ok(()) => commit().await,
        Err(error) => Err(error),
    };
    if let Err(error) = result {
        let _ = stop().await;
        if start(previous).await.is_err() {
            return Err(AppError::Config("Settings unchanged; Office Sharing could not restart. Resolve the port/runtime error and start sharing again.".into()));
        }
        return Err(error);
    }
    Ok(())
}

#[tauri::command]
pub async fn sharing_status(state: State<'_, AppState>) -> AppResult<SharingStatusDto> {
    if let Some(s) = state.sharing.read().await.as_ref() {
        Ok(s.status().await.into())
    } else {
        Ok(SharingStatusDto {
            enabled: false,
            ollama_ok: false,
            whisper_ok: false,
            stt_engine: String::new(),
            stt_model: String::new(),
            lmstudio_ok: false,
            omlx_ok: false,
            mdns_ok: false,
            pairing_ok: false,
            paired_clients: 0,
        })
    }
}

async fn build_sharing_config(
    state: &AppState,
    friendly_name: String,
    settings: &medical_core::types::settings::AppConfig,
) -> AppResult<SharingConfig> {
    use medical_security::keychain;
    use rand::RngCore;

    // Reuse the SQLCipher DB key as the sharing-store key — same keychain
    // entry, no new secret to manage. The keychain read is blocking (OS
    // IPC, possibly a permission prompt) — off the async worker.
    let key = tokio::task::spawn_blocking(keychain::get_db_key)
        .await
        .map_err(|e| AppError::Other(format!("keychain read task failed: {e}")))?
        .map_err(|e| AppError::Other(format!("Keychain access denied: {e}. Sharing requires keychain access — quit and reopen FerriScribe, then approve the keychain prompt.")))?
        .ok_or_else(|| {
            AppError::Other("FerriScribe's database hasn't been initialized yet. Restart the app and try again.".into())
        })?;

    let app_data = state.data_dir.clone();
    let (cohere_server_binary, model_path) = prepare_sharing_stt(&app_data, settings).await?;
    let secondary_engine = detect_secondary_engine(&app_data, settings).await;
    let has_cohere = cohere_server_binary.is_some()
        || matches!(
            secondary_engine,
            Some(medical_sharing::SecondaryEngine::Cohere { .. })
        );
    let mut whisper_api = [0u8; 16];
    rand::rng().fill_bytes(&mut whisper_api);
    // LM Studio and oMLX are always candidates in office mode. The start()
    // gate probes each once; the ReadinessWatcher brings them online later
    // if they boot after the gate (the login-launch race we're fixing). No
    // Stop+Start needed.
    Ok(SharingConfig {
        friendly_name,
        ollama_proxy_port: 11435,
        whisper_proxy_port: 8081,
        pairing_port: 11436,
        whisper_internal_port: 8080,
        lmstudio_internal_port: Some(1234),
        lmstudio_proxy_port: Some(1235),
        omlx_internal_port: Some(8000),
        omlx_proxy_port: Some(8001),
        vocab_port: 11437,
        token_store_path: app_data.join("sharing.db"),
        token_store_key: key,
        binary_dir: app_data.join("bin"),
        // Compiled-in verification runs before EVERY Cohere spawn — the
        // host's own engine's and the lazily served secondary's alike.
        cohere_runtime_verifier: has_cohere.then(|| {
            let data = state.data_dir.clone();
            Arc::new(move || medical_stt_providers::models::verified_cohere_server(&data).is_ok())
                as medical_sharing::whisper_supervisor::RuntimeVerifier
        }),
        cohere_server_binary,
        whisper_model_path: model_path,
        whisper_internal_api_key: hex::encode(whisper_api),
        version: env!("CARGO_PKG_VERSION").to_string(),
        defaults: advertised_defaults(settings),
        secondary_engine,
        secondary_internal_port: 8082,
        tls_dir: resolve_office_tls_dir(&app_data, std::env::var(OFFICE_TLS_ENV).ok().as_deref()),
    })
}

/// Environment variable controlling pinned self-signed TLS on live Office
/// Server listeners. Pinned TLS is enabled by default (`app_data/tls`); set
/// `FERRISCRIBE_OFFICE_TLS=0` or `false` (case-insensitive) only as an
/// emergency plaintext opt-out for legacy clients.
const OFFICE_TLS_ENV: &str = "FERRISCRIBE_OFFICE_TLS";

fn resolve_office_tls_dir(
    app_data: &std::path::Path,
    env_val: Option<&str>,
) -> Option<std::path::PathBuf> {
    let disabled = env_val
        .map(str::trim)
        .is_some_and(|v| v == "0" || v.eq_ignore_ascii_case("false"));
    (!disabled).then(|| app_data.join("tls"))
}

/// The engine the host has installed BESIDES its own, when both are set up.
/// Nothing is started and the host's settings are never touched. Any missing
/// or unverified piece leaves the host single-engine.
///
/// Upgrade invariant for legacy pre-integrity Whisper secondary installs:
/// - If `bin/whisper-server` already has a valid integrity receipt, returns
///   immediately from disk (no network).
/// - If `bin/whisper-server` + a matching `.whisper-manifest-version` are
///   present (regular non-symlink files in a non-symlink `bin/` dir) but
///   `.whisper-binary-integrity.json` is absent:
///   - When `binary_sha256` is pinned in `whisper-manifest.json`, the binary
///     is verified and receipt-stamped offline.
///   - Otherwise, Office Server startup runs staged `ensure_binary()` once
///     (never on a client request path) to verify via the pinned release
///     archive and stamp the receipt. Because `ensure_binary()` stages before
///     replacing, an offline host never loses its binary and fails closed to
///     single-engine mode until verified.
/// - Tampered binaries, corrupt receipts, stale markers, and symlinks always
///   fail closed (`None`).
async fn detect_secondary_engine(
    data_dir: &std::path::Path,
    settings: &medical_core::types::settings::AppConfig,
) -> Option<medical_sharing::SecondaryEngine> {
    let mut other = settings.clone();
    other.local_stt_engine = settings.local_stt_engine.other();
    match prepare_sharing_stt(data_dir, &other).await {
        Ok((Some(server), model_path)) => {
            Some(medical_sharing::SecondaryEngine::Cohere { server, model_path })
        }
        Ok((None, model_path)) => whisper_secondary_ready(data_dir, &model_path)
            .await
            .then_some(medical_sharing::SecondaryEngine::Whisper { model_path }),
        Err(e) => {
            tracing::info!(
                engine = other.local_stt_engine.as_str(),
                error = %e,
                "sharing: second STT engine not installed; serving one engine"
            );
            None
        }
    }
}

/// Whether a lazy Whisper secondary has everything it needs on disk,
/// handling legacy pre-integrity upgrades safely at Office Server startup.
///
/// Unlike a client transcription request (which only checks
/// `cached_binary_ready`), Office Server startup can migrate a legacy
/// pre-integrity binary offline (when `binary_sha256` is pinned) or run a
/// single staged `ensure_binary()` re-verification so existing Cohere-primary
/// + Whisper-secondary hosts do not silently lose Whisper on upgrade.
async fn whisper_secondary_ready(data_dir: &std::path::Path, model_path: &std::path::Path) -> bool {
    let bin_dir = data_dir.join("bin");
    let model_owned = model_path.to_path_buf();
    whisper_secondary_ready_with_reverify(data_dir, model_path, move || {
        let bin_dir = bin_dir.clone();
        let model_owned = model_owned.clone();
        async move {
            let sup = medical_sharing::whisper_supervisor::WhisperSupervisor::new(
                bin_dir,
                model_owned,
                0,
            );
            sup.ensure_binary().await.map(|_| ())
        }
    })
    .await
}

async fn whisper_secondary_ready_with_reverify<F, Fut>(
    data_dir: &std::path::Path,
    model_path: &std::path::Path,
    reverify_online: F,
) -> bool
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = medical_sharing::whisper_supervisor::Result<()>>,
{
    use medical_sharing::whisper_supervisor::{LegacyCacheStatus, WhisperSupervisor};

    let model = model_path.to_path_buf();
    let bin_dir = data_dir.join("bin");
    let status = tokio::task::spawn_blocking(move || {
        if !model.is_file() {
            return LegacyCacheStatus::NotReady;
        }
        WhisperSupervisor::inspect_or_migrate_cached_binary(&bin_dir)
    })
    .await
    .unwrap_or(LegacyCacheStatus::NotReady);

    match status {
        LegacyCacheStatus::Ready(_) | LegacyCacheStatus::MigratedOffline(_) => true,
        LegacyCacheStatus::NeedsOnlineReverify => match reverify_online().await {
            Ok(()) => {
                let bin_dir = data_dir.join("bin");
                tokio::task::spawn_blocking(move || {
                    WhisperSupervisor::cached_binary_ready(&bin_dir)
                })
                .await
                .unwrap_or(false)
            }
            Err(e) => {
                tracing::warn!(
                    error = %e,
                    "sharing: legacy cached whisper-server could not be re-verified; serving single engine"
                );
                false
            }
        },
        LegacyCacheStatus::NotReady => false,
    }
}

/// The clinical LLM this office server advertises on `/pair/enroll`: its own
/// configured provider and model. An empty value is omitted rather than
/// advertised as an empty id.
pub(crate) fn advertised_defaults(
    settings: &medical_core::types::settings::AppConfig,
) -> medical_sharing::orchestrator::ServerDefaults {
    let non_empty = |value: &str| {
        let trimmed = value.trim();
        (!trimmed.is_empty()).then(|| trimmed.to_string())
    };
    medical_sharing::orchestrator::ServerDefaults {
        default_ai_provider: non_empty(&settings.ai_provider),
        default_ai_model: non_empty(&settings.ai_model),
        default_ocr_model: settings.ocr_model.as_deref().and_then(non_empty),
        default_translation_model: settings.translation_model.as_deref().and_then(non_empty),
    }
}

/// Keep a running office server's `/pair/enroll` advertisement in step with
/// the settings that were just saved: a server that stays up while its
/// operator changes provider or model must advertise the new choice to the
/// next client that pairs (no Stop + Start). No-op while sharing is off.
pub(crate) async fn refresh_sharing_defaults(
    state: &AppState,
    settings: &medical_core::types::settings::AppConfig,
) {
    let running = state.sharing.read().await.clone();
    if let Some(service) = running {
        service.set_default_ai(advertised_defaults(settings)).await;
    }
}

async fn prepare_sharing_stt(
    data_dir: &std::path::Path,
    settings: &medical_core::types::settings::AppConfig,
) -> AppResult<(
    Option<(std::path::PathBuf, u64, String)>,
    std::path::PathBuf,
)> {
    if settings.local_stt_engine == medical_core::types::settings::LocalSttEngine::Cohere {
        use medical_stt_providers::models;
        // Reject unsupported platforms before any model selection can be saved.
        let _ = models::cohere_runtime_path(data_dir).map_err(|_| {
            AppError::Config("Cohere Office Sharing is unsupported on this platform".into())
        })?;
        let data = data_dir.to_owned();
        let model = settings.cohere_model.clone();
        let ready = models::available_cohere_models(&data)
            .iter()
            .any(|m| m.id == model && m.downloaded);
        if !ready {
            return Err(AppError::Other(
                "Download the selected Cohere model before starting Office Sharing".into(),
            ));
        }
        let verified = tokio::task::spawn_blocking(move || models::verified_cohere_server(&data))
            .await
            .map_err(crate::commands::join_err)?
            .map_err(|_| AppError::Other("Cohere server verification failed".into()))?;
        Ok((
            Some(verified),
            models::cohere_model_path(data_dir, &model)
                .map_err(|_| AppError::Other("Invalid Cohere model".into()))?,
        ))
    } else {
        Ok((
            None,
            medical_stt_providers::models::whisper_model_path(
                data_dir,
                medical_stt_providers::models::whisper_model_filename(&settings.whisper_model)
                    .ok_or_else(|| AppError::Other("Unknown Whisper model".into()))?,
            ),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::super::{server_config_path, test_app_data_guard};
    use super::{ServerConfig, stop_sharing_inner, write_server_config};
    use crate::commands::generation::test_helpers::build_test_state_with_recording;
    use medical_core::types::settings::AppConfig;

    /// Exercises the production service starter and transaction with native children,
    /// including readiness later than the advertisement gate and rollback/reaping.
    #[cfg(unix)]
    #[tokio::test]
    async fn native_model_start_wait_commits_late_ready_and_rolls_back_exit_or_timeout() {
        let _serial = test_app_data_guard().await;
        use medical_core::types::settings::LocalSttEngine;
        use medical_db::settings::SettingsRepo;
        use medical_sharing::SharingConfig;
        use sha2::{Digest, Sha256};
        use std::{sync::Arc, time::Duration};
        let Some(compiler) = ["cc", "clang", "gcc"].into_iter().find(|cc| {
            std::process::Command::new(cc)
                .arg("--version")
                .output()
                .is_ok_and(|o| o.status.success())
        }) else {
            eprintln!("SKIP native lifecycle readiness test: no C compiler installed");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("server.c");
        std::fs::write(&source, r#"
#include <arpa/inet.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <unistd.h>
int main(int argc, char **argv) {
 int port=0; const char *mode="ready";
 for(int i=1;i+1<argc;i++) {
  if(!strcmp(argv[i],"--port")) port=atoi(argv[i+1]);
  if(!strcmp(argv[i],"--model-dir") || !strcmp(argv[i],"-m")) mode=argv[i+1];
 }
 char log[4096]; snprintf(log,sizeof log,"%s",argv[0]);
 char *slash=strrchr(log,'/'); if(!slash) return 2; strcpy(slash+1,"pids");
 FILE *f=fopen(log,"a"); if(f) {fprintf(f,"%d %s\n",getpid(),mode);fclose(f);}
 if(!strcmp(mode,"exit")) return 3;
 if(!strcmp(mode,"never")) {for(;;) pause();}
 if(!strcmp(mode,"delay")) usleep(250000);
 int s=socket(AF_INET,SOCK_STREAM,0), one=1;
 setsockopt(s,SOL_SOCKET,SO_REUSEADDR,&one,sizeof one);
 struct sockaddr_in a={0};a.sin_family=AF_INET;a.sin_port=htons(port);a.sin_addr.s_addr=htonl(INADDR_LOOPBACK);
 if(bind(s,(struct sockaddr*)&a,sizeof a)||listen(s,16)) return 4;
 for(;;) {int c=accept(s,0,0); if(c<0)continue;char b[4096];read(c,b,sizeof b);
 const char *r="HTTP/1.1 200 OK\r\nContent-Length: 15\r\nConnection: close\r\n\r\n{\"status\":\"ok\"}";
 write(c,r,strlen(r));close(c);}
}
"#).unwrap();
        let whisper = dir.path().join("whisper-server");
        assert!(
            std::process::Command::new(compiler)
                .arg(&source)
                .arg("-o")
                .arg(&whisper)
                .status()
                .unwrap()
                .success()
        );
        let cohere = dir.path().join("transcribe-server");
        std::fs::copy(&whisper, &cohere).unwrap();
        match medical_sharing::whisper_supervisor::WhisperSupervisor::stamp_cached_binary_for_test(
            dir.path(),
        ) {
            Ok(()) => {}
            Err(medical_sharing::whisper_supervisor::WhisperError::UnsupportedPlatform) => {
                eprintln!(
                    "SKIP native lifecycle readiness test: unsupported whisper-server platform"
                );
                return;
            }
            Err(e) => panic!("stamp_cached_binary_for_test failed: {e}"),
        }
        let bytes = std::fs::read(&cohere).unwrap();
        let identity = (
            cohere,
            bytes.len() as u64,
            format!("{:x}", Sha256::digest(bytes)),
        );
        // Hold all allocations together so none of the selected ports alias.
        let listeners: Vec<_> = (0..5)
            .map(|_| std::net::TcpListener::bind("127.0.0.1:0").unwrap())
            .collect();
        let ports: Vec<_> = listeners
            .iter()
            .map(|l| l.local_addr().unwrap().port())
            .collect();
        drop(listeners);
        let old = SharingConfig {
            friendly_name: "native-readiness-test".into(),
            binary_dir: dir.path().into(),
            whisper_model_path: "ready".into(),
            whisper_internal_port: ports[0],
            whisper_proxy_port: ports[1],
            ollama_proxy_port: ports[2],
            pairing_port: ports[3],
            vocab_port: ports[4],
            token_store_path: dir.path().join("tokens.db"),
            ..Default::default()
        };
        let db = Arc::new(medical_db::Database::open_in_memory().unwrap());
        for mode in ["delay", "exit", "never"] {
            SettingsRepo::save_config(&db.conn().unwrap(), &AppConfig::default()).unwrap();
            let initial = super::start_prepared_sharing_service(
                old.clone(),
                Duration::from_millis(20),
                Some(Duration::from_secs(2)),
            )
            .await
            .unwrap();
            let live = Arc::new(tokio::sync::Mutex::new(Some(initial)));
            let mut next = old.clone();
            next.cohere_server_binary = Some(identity.clone());
            next.cohere_runtime_verifier = Some(Arc::new(|| true));
            next.whisper_model_path = mode.into();
            let start_live = live.clone();
            let stop_live = live.clone();
            let commit_db = db.clone();
            let result = super::apply_prepared_sharing_change(
                old.clone(),
                next,
                move |config| {
                    let live = start_live.clone();
                    Box::pin(async move {
                        let service = super::start_prepared_sharing_service(
                            config,
                            Duration::from_millis(20),
                            Some(Duration::from_secs(3)),
                        )
                        .await?;
                        *live.lock().await = Some(service);
                        Ok(())
                    })
                },
                move || {
                    let live = stop_live.clone();
                    Box::pin(async move {
                        if let Some(service) = live.lock().await.take() {
                            service.stop().await.map_err(|_| {
                                medical_core::error::AppError::Config("stop failed".into())
                            })?;
                        }
                        Ok(())
                    })
                },
                move || {
                    Box::pin(async move {
                        let conn = commit_db.conn()?;
                        SettingsRepo::save_config(
                            &conn,
                            &AppConfig {
                                local_stt_engine: LocalSttEngine::Cohere,
                                ..Default::default()
                            },
                        )?;
                        Ok(())
                    })
                },
            )
            .await;
            assert_eq!(result.is_ok(), mode == "delay", "{mode}: {result:?}");
            let service = live.lock().await.take().unwrap();
            let expected = if mode == "delay" { "cohere" } else { "whisper" };
            assert_eq!(
                SettingsRepo::load_config(&db.conn().unwrap())
                    .unwrap()
                    .local_stt_engine,
                if mode == "delay" {
                    LocalSttEngine::Cohere
                } else {
                    LocalSttEngine::Whisper
                }
            );
            assert_eq!(
                service.config().whisper_model_path,
                std::path::PathBuf::from(if mode == "delay" { "delay" } else { "ready" })
            );
            let token = service.token_store().issue("synthetic").unwrap();
            let response = reqwest::Client::new()
                .get(format!("http://127.0.0.1:{}/v1/models", ports[1]))
                .bearer_auth(token.token)
                .send()
                .await
                .unwrap();
            assert_eq!(response.headers()["x-ferriscribe-stt-engine"], expected);
            service.stop().await.unwrap();
            for line in std::fs::read_to_string(dir.path().join("pids"))
                .unwrap()
                .lines()
            {
                let pid = line.split_whitespace().next().unwrap();
                assert!(
                    !std::process::Command::new("kill")
                        .args(["-0", pid])
                        .output()
                        .unwrap()
                        .status
                        .success(),
                    "child {pid} was not reaped"
                );
            }
        }
    }

    #[tokio::test]
    async fn prepared_switch_commits_only_after_start_and_restores_old_config_on_failure() {
        use medical_db::settings::SettingsRepo;
        use medical_sharing::SharingConfig;
        for failure in ["occupied", "startup", "readiness", "save", "none"] {
            let db = std::sync::Arc::new(medical_db::Database::open_in_memory().unwrap());
            let previous = AppConfig::default();
            SettingsRepo::save_config(&db.conn().unwrap(), &previous).unwrap();
            let mut proposed = previous.clone();
            proposed.whisper_model = "small".into();
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let busy = listener.local_addr().unwrap().port();
            let old = SharingConfig {
                friendly_name: "old".into(),
                whisper_model_path: "old".into(),
                ..Default::default()
            };
            let new = SharingConfig {
                friendly_name: "new".into(),
                whisper_model_path: "new".into(),
                whisper_internal_port: busy,
                ..Default::default()
            };
            let live = std::sync::Arc::new(std::sync::Mutex::new(Some(old.clone())));
            let start_live = live.clone();
            let stop_live = live.clone();
            let commit_db = db.clone();
            let proposed_for_commit = proposed.clone();
            let result = super::apply_prepared_sharing_change(
                old,
                new,
                move |config| {
                    let live = start_live.clone();
                    Box::pin(async move {
                        if config.friendly_name == "new" {
                            if failure == "startup" {
                                return Err(medical_core::error::AppError::Config(
                                    "synthetic startup failure".into(),
                                ));
                            }
                            if failure == "occupied" {
                                tokio::net::TcpListener::bind((
                                    "127.0.0.1",
                                    config.whisper_internal_port,
                                ))
                                .await
                                .map_err(|_| {
                                    medical_core::error::AppError::Config(
                                        "occupied internal port".into(),
                                    )
                                })?;
                            }
                        }
                        let new_identity = config.friendly_name == "new";
                        *live.lock().unwrap() = Some(config);
                        if new_identity && failure == "readiness" {
                            return Err(medical_core::error::AppError::Config(
                                "synthetic readiness failure after start".into(),
                            ));
                        }
                        Ok(())
                    })
                },
                move || {
                    let live = stop_live.clone();
                    Box::pin(async move {
                        *live.lock().unwrap() = None;
                        Ok(())
                    })
                },
                move || {
                    Box::pin(async move {
                        if failure == "save" {
                            return Err(medical_core::error::AppError::Config(
                                "synthetic save failure".into(),
                            ));
                        }
                        let conn = commit_db.conn()?;
                        SettingsRepo::save_config(&conn, &proposed_for_commit)?;
                        Ok(())
                    })
                },
            )
            .await;
            let saved = SettingsRepo::load_config(&db.conn().unwrap()).unwrap();
            let active = live.lock().unwrap().clone().unwrap();
            if failure == "none" {
                assert!(result.is_ok());
                assert_eq!(saved.whisper_model, proposed.whisper_model);
                assert_eq!(active.whisper_model_path, std::path::PathBuf::from("new"));
            } else {
                assert!(result.is_err());
                assert_eq!(saved.whisper_model, previous.whisper_model);
                assert_eq!(active.whisper_model_path, std::path::PathBuf::from("old"));
            }
        }
    }

    #[tokio::test]
    async fn missing_cohere_resources_are_rejected_during_prepare_without_saving() {
        use medical_core::types::settings::LocalSttEngine;
        let dir = tempfile::tempdir().unwrap();
        let (state, _) = build_test_state_with_recording(AppConfig::default(), "synthetic").await;
        let proposed = AppConfig {
            local_stt_engine: LocalSttEngine::Cohere,
            ..Default::default()
        };
        assert!(
            super::prepare_sharing_stt(dir.path(), &proposed)
                .await
                .is_err()
        );
        assert!(medical_stt_providers::models::verified_cohere_server(dir.path()).is_err());
        if medical_stt_providers::models::cohere_runtime_path(dir.path()).is_ok() {
            let model = dir.path().join("models/cohere/cohere-transcribe-2.0");
            std::fs::create_dir_all(&model).unwrap();
            let mut receipts = Vec::new();
            for (name, size, hash) in [
                (
                    "config.json",
                    1938_u64,
                    "ef82fbeab78cb16d616784ca68a0b718c1fefde75bb22de1703fb7a9fa006a68",
                ),
                (
                    "processor_config.json",
                    1187,
                    "c6b8badb39b4621af0348edf9c2fca088ff178d8b6e664933c5023ced493b773",
                ),
                (
                    "tokenizer.json",
                    1_816_684,
                    "e1d0e811976d86979b8d4320d26b52c626b45588b1d9bb39846613bdb054fee5",
                ),
                (
                    "model.safetensors",
                    4_294_823_566,
                    "fa297096a0ca09110b7d21c89a8987ed5e8bfbd377809221dd45f0da11319e30",
                ),
            ] {
                let file = std::fs::File::create(model.join(name)).unwrap();
                file.set_len(size).unwrap();
                let stamp = file
                    .metadata()
                    .unwrap()
                    .modified()
                    .unwrap()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap();
                receipts.push(serde_json::json!({"name":name,"size":size,"sha256":hash,"mtime_secs":stamp.as_secs(),"mtime_nanos":stamp.subsec_nanos()}));
            }
            let receipt = model.join("verified-bundle.json");
            std::fs::write(&receipt,serde_json::to_vec(&serde_json::json!({"revision":"48365bd792a8542f8a833ee468c261106a9dc80d","files":receipts})).unwrap()).unwrap();
            std::fs::write(
                receipt.with_extension("json.sha256"),
                medical_core::net::file_sha256(&receipt).unwrap(),
            )
            .unwrap();
            assert!(
                medical_stt_providers::models::available_cohere_models(dir.path())[0].downloaded
            );
            assert!(
                super::prepare_sharing_stt(dir.path(), &proposed)
                    .await
                    .unwrap_err()
                    .to_string()
                    .contains("verification"),
                "a ready model cannot bypass missing runtime verification"
            );
        }

        let saved = crate::commands::load_app_config(&state.db, "test")
            .await
            .unwrap();
        assert_eq!(saved.local_stt_engine, LocalSttEngine::Whisper);
    }

    /// The `/pair/enroll` advertisement is the host's OWN clinical LLM —
    /// the operator's informed choice, which a freshly paired client adopts
    /// instead of the alphabetically-first model id.
    #[test]
    fn advertised_defaults_are_the_hosts_own_provider_and_model() {
        use medical_sharing::orchestrator::ServerDefaults;
        let mut settings = AppConfig::default();
        settings.ai_provider = "omlx".into();
        settings.ai_model = "Qwen4-35B-A3B-oQ4e-mtp".into();
        assert_eq!(
            super::advertised_defaults(&settings),
            ServerDefaults {
                default_ai_provider: Some("omlx".into()),
                default_ai_model: Some("Qwen4-35B-A3B-oQ4e-mtp".into()),
                ..Default::default()
            }
        );
        // An unset value is omitted, never advertised as an empty id.
        settings.ai_provider.clear();
        settings.ai_model.clear();
        assert_eq!(
            super::advertised_defaults(&settings),
            ServerDefaults::default()
        );
    }

    /// SC-2: a second installed engine is detected from DISK only — nothing
    /// is started — and the host stays single-engine whenever a piece is
    /// missing. The lazy engine never downloads on demand the way the
    /// host's own does.
    #[tokio::test]
    async fn a_second_installed_engine_is_detected_from_disk_only() {
        use medical_core::types::settings::LocalSttEngine;
        use medical_sharing::SecondaryEngine;
        let dir = tempfile::tempdir().unwrap();
        let mut settings = AppConfig::default();
        // A Whisper host with no Cohere runtime on this machine.
        assert_eq!(
            super::detect_secondary_engine(dir.path(), &settings).await,
            None
        );

        settings.local_stt_engine = LocalSttEngine::Cohere;
        let model = medical_stt_providers::models::whisper_model_path(
            dir.path(),
            medical_stt_providers::models::whisper_model_filename("large-v3-turbo").unwrap(),
        );
        assert_eq!(
            super::detect_secondary_engine(dir.path(), &settings).await,
            None,
            "a Cohere host without Whisper's model is single-engine"
        );
        std::fs::create_dir_all(model.parent().unwrap()).unwrap();
        std::fs::write(&model, b"synthetic").unwrap();
        assert_eq!(
            super::detect_secondary_engine(dir.path(), &settings).await,
            None,
            "the model alone is not enough — the binary must already be there"
        );
        std::fs::create_dir_all(dir.path().join("bin")).unwrap();
        let binary = if cfg!(windows) {
            "whisper-server.exe"
        } else {
            "whisper-server"
        };
        std::fs::write(dir.path().join("bin").join(binary), b"synthetic").unwrap();
        assert_eq!(
            super::detect_secondary_engine(dir.path(), &settings).await,
            None,
            "a binary not recorded against the current manifest would make the \
             lazy start replace or download it — on a client's request"
        );
        let bin_dir = dir.path().join("bin");
        let marker = bin_dir.join(".whisper-manifest-version");
        match medical_sharing::whisper_supervisor::WhisperSupervisor::stamp_cached_binary_for_test(
            &bin_dir,
        ) {
            Ok(()) => {}
            Err(medical_sharing::whisper_supervisor::WhisperError::UnsupportedPlatform) => {
                eprintln!(
                    "SKIP secondary engine disk detection test: unsupported whisper-server platform"
                );
                return;
            }
            Err(e) => panic!("stamp_cached_binary_for_test failed: {e}"),
        }
        assert_eq!(
            super::detect_secondary_engine(dir.path(), &settings).await,
            Some(SecondaryEngine::Whisper {
                model_path: model.clone()
            })
        );
        std::fs::write(&marker, "an-older-manifest").unwrap();
        assert_eq!(
            super::detect_secondary_engine(dir.path(), &settings).await,
            None,
            "a stale manifest marker means start() would re-download"
        );
        // The host's OWN setting is never touched by detection.
        assert_eq!(settings.local_stt_engine, LocalSttEngine::Cohere);
        assert!(
            !dir.path().join("tokens.db").exists(),
            "nothing was started"
        );
    }

    /// Source pin (the marker-test idiom, for a builder a unit test cannot
    /// call — it needs the real keychain DB key): every sharing config
    /// carries the disk-detected secondary engine on its own loopback port,
    /// and a Cohere runtime verifier whenever Cohere is served — as the
    /// host's engine OR as the lazy secondary.
    #[test]
    fn build_sharing_config_carries_the_secondary_engine_and_its_verifier() {
        let code: String = include_str!("lifecycle.rs")
            .lines()
            .filter(|l| {
                let t = l.trim_start();
                !(t.starts_with("///") || t.starts_with("//!") || t.starts_with("//"))
            })
            .collect::<Vec<_>>()
            .join("\n");
        let builder = code
            .split("async fn build_sharing_config(")
            .nth(1)
            .and_then(|rest| rest.split("\n}").next())
            .expect("build_sharing_config must exist");
        assert!(
            builder.contains("detect_secondary_engine(&app_data, settings).await"),
            "the config must carry the disk-detected secondary engine"
        );
        assert!(
            builder.contains("secondary_internal_port: 8082"),
            "the lazy engine gets its own loopback port, never the primary's"
        );
        assert!(
            builder.contains("cohere_runtime_verifier: has_cohere.then("),
            "every Cohere spawn — the secondary's included — runs the compiled-in verifier"
        );
        let detect = code
            .split("async fn detect_secondary_engine(")
            .nth(1)
            .and_then(|rest| rest.split("\n}").next())
            .expect("detect_secondary_engine must exist");
        assert!(
            detect.contains("settings.local_stt_engine.other()"),
            "detection looks at the engine the host does NOT run"
        );
        assert!(
            !detect.contains("save_config"),
            "detection must never write the host's settings"
        );
    }

    /// Source pin (same idiom as the marker test below, for a builder a unit
    /// test can't call — it needs the real keychain DB key): the sharing
    /// config built at Start, and at every transactional restart, carries
    /// the host's advertised defaults.
    #[test]
    fn build_sharing_config_seeds_the_hosts_advertised_defaults() {
        let code: String = include_str!("lifecycle.rs")
            .lines()
            .filter(|l| {
                let t = l.trim_start();
                !(t.starts_with("///") || t.starts_with("//!") || t.starts_with("//"))
            })
            .collect::<Vec<_>>()
            .join("\n");
        let builder = code
            .split("async fn build_sharing_config(")
            .nth(1)
            .and_then(|rest| rest.split("\n}").next())
            .expect("build_sharing_config must exist");
        assert!(
            builder.contains("defaults: advertised_defaults(settings)"),
            "the sharing config must advertise the host's own provider/model"
        );
    }

    /// A server that keeps running while its operator changes provider or
    /// model must advertise the new choice to the next client that pairs —
    /// no Stop + Start. Rides the settings save every save path commits
    /// through.
    #[tokio::test]
    async fn saving_settings_refreshes_the_running_servers_advertised_defaults() {
        use medical_sharing::orchestrator::ServerDefaults;
        use medical_sharing::{SharingConfig, SharingService};
        let (state, _) = build_test_state_with_recording(AppConfig::default(), "synthetic").await;
        let dir = tempfile::tempdir().unwrap();
        let service = std::sync::Arc::new(
            SharingService::new(SharingConfig {
                token_store_path: dir.path().join("tokens.db"),
                token_store_key: [7; 32],
                defaults: ServerDefaults {
                    default_ai_provider: Some("omlx".into()),
                    default_ai_model: Some("GLM-OCR-bf16".into()),
                    ..Default::default()
                },
                ..Default::default()
            })
            .unwrap(),
        );
        *state.sharing.write().await = Some(service.clone());

        let mut proposed = AppConfig::default();
        proposed.ai_provider = "omlx".into();
        proposed.ai_model = "Qwen4-35B-A3B-oQ4e-mtp".into();
        crate::commands::settings::save_settings_config(&state, &proposed, None)
            .await
            .unwrap();

        assert_eq!(
            service.default_ai().await,
            super::advertised_defaults(&proposed),
            "the next client must be offered the model the operator just saved"
        );
        assert_eq!(
            service.config().defaults.default_ai_model.as_deref(),
            Some("GLM-OCR-bf16"),
            "the immutable start-time config is untouched; only the live advertisement moves"
        );
    }

    /// A failed transactional STT switch rolls the office server back to the
    /// config it was STARTED with — which must not resurrect the clinical
    /// LLM it advertised back then. The advertised defaults move with every
    /// settings save while sharing runs, so after a live `chat-A` →
    /// `chat-B` change the rolled-back service has to keep advertising
    /// `chat-B`, whichever step failed: the proposed service's start, its
    /// readiness probe, or the settings commit.
    #[tokio::test]
    async fn failed_stt_switch_rolls_back_to_the_live_advertised_model() {
        use medical_core::error::AppError;
        use medical_sharing::orchestrator::ServerDefaults;
        use medical_sharing::{SharingConfig, SharingService};
        use std::sync::Arc;
        let advertised = |model: &str| ServerDefaults {
            default_ai_provider: Some("omlx".into()),
            default_ai_model: Some(model.into()),
            ..Default::default()
        };
        for failure in ["start", "readiness", "save"] {
            let (state, _) =
                build_test_state_with_recording(AppConfig::default(), "synthetic").await;
            let dir = tempfile::tempdir().unwrap();
            let running = Arc::new(
                SharingService::new(SharingConfig {
                    token_store_path: dir.path().join("tokens.db"),
                    token_store_key: [7; 32],
                    defaults: advertised("chat-A"),
                    ..Default::default()
                })
                .unwrap(),
            );
            // The host moved to chat-B while sharing was running.
            running.set_default_ai(advertised("chat-B")).await;
            *state.sharing.write().await = Some(running);

            // The snapshot `save_settings_with_sharing` takes for the
            // rollback, and the transaction it drives. The proposed STT
            // change advertises the proposed settings.
            let rollback = super::rollback_sharing_config(&state)
                .await
                .expect("a running service has a rollback config");
            let mut prepared = rollback.clone();
            prepared.defaults = advertised("chat-C");

            let live = Arc::new(tokio::sync::Mutex::new(None::<Arc<SharingService>>));
            let start_live = Arc::clone(&live);
            let stop_live = Arc::clone(&live);
            let result = super::apply_prepared_sharing_change(
                rollback,
                prepared,
                move |config| {
                    let live = Arc::clone(&start_live);
                    Box::pin(async move {
                        let proposed = config.defaults == advertised("chat-C");
                        if proposed && failure == "start" {
                            return Err(AppError::Config("synthetic start failure".into()));
                        }
                        let service = Arc::new(SharingService::new(config).unwrap());
                        *live.lock().await = Some(service);
                        if proposed && failure == "readiness" {
                            return Err(AppError::Config(
                                "synthetic readiness failure after start".into(),
                            ));
                        }
                        Ok(())
                    })
                },
                move || {
                    let live = Arc::clone(&stop_live);
                    Box::pin(async move {
                        *live.lock().await = None;
                        Ok(())
                    })
                },
                move || {
                    Box::pin(async move {
                        if failure == "save" {
                            return Err(AppError::Config("synthetic save failure".into()));
                        }
                        Ok(())
                    })
                },
            )
            .await;
            assert!(result.is_err(), "{failure}: the transaction must fail");

            let restored = live
                .lock()
                .await
                .clone()
                .expect("rolled back to a running service");
            assert_eq!(
                restored.default_ai().await,
                advertised("chat-B"),
                "{failure}: the rolled-back server must keep advertising the host's latest model"
            );
        }
    }

    /// Source pin (the marker-test idiom): `save_settings_with_sharing`
    /// can't run in a unit test — it builds the config from the real
    /// keychain DB key — so pin that its rollback snapshot is the
    /// live-defaults one, never a bare clone of the start-time config.
    #[test]
    fn transactional_settings_save_rolls_back_to_the_live_defaults_snapshot() {
        let code: String = include_str!("lifecycle.rs")
            .lines()
            .filter(|l| {
                let t = l.trim_start();
                !(t.starts_with("///") || t.starts_with("//!") || t.starts_with("//"))
            })
            .collect::<Vec<_>>()
            .join("\n");
        let save = code
            .split("pub(crate) async fn save_settings_with_sharing(")
            .nth(1)
            .and_then(|rest| rest.split("\n}").next())
            .expect("save_settings_with_sharing must exist");
        assert!(
            save.contains("rollback_sharing_config(state).await"),
            "the rollback snapshot must come from rollback_sharing_config"
        );
        assert!(
            !save.contains("service.config().clone()"),
            "a bare config clone carries the stale start-time defaults"
        );
    }

    /// The 2026-10-13 field bug: the window-close handler and the
    /// coordinated quit both ride `stop_sharing_inner` for whisper-child
    /// hygiene, and its unconditional marker deletion wiped
    /// `sharing-server.json` on every clean app quit — so office-server
    /// mode never survived a restart even though boot auto-resume works
    /// (field-verified: boots after a coordinated quit never resumed).
    /// The quit-path stop must keep the marker byte-for-byte.
    #[tokio::test]
    async fn quit_path_stop_preserves_the_auto_resume_marker() {
        let _guard = test_app_data_guard().await;
        write_server_config(&ServerConfig {
            version: 1,
            friendly_name: "Clinic Server".into(),
        })
        .expect("write marker");
        // Minimal state with no running sharing service: the stop takes the
        // fast path (empty slots, providers absent) but still exercises the
        // endpoint-restoration tail that reads config + paired state.
        let (state, _recording_id) =
            build_test_state_with_recording(AppConfig::default(), "transcript").await;
        stop_sharing_inner(&state)
            .await
            .expect("stop with no running service succeeds");
        let path = server_config_path().expect("marker path");
        assert!(
            path.exists(),
            "quit-time stop must keep sharing-server.json so boot auto-resume fires"
        );
        let back: ServerConfig =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(back.version, 1);
        assert_eq!(back.friendly_name, "Clinic Server");
        // Cleanup via remove_file (not the helper) so this line's source
        // doesn't add a second needle match for the source-pin test below.
        let _ = std::fs::remove_file(server_config_path().expect("marker path"));
    }

    /// Source pin (same idiom as `restart.rs`'s exit-ordering pins, for a
    /// wrapper decision a unit test can't reach through Tauri's `State`):
    /// the ONLY marker deletion in this file is the explicit `stop_sharing`
    /// command — never `stop_sharing_inner`, which the quit paths ride.
    /// The needle is assembled at runtime so this test's own source (it
    /// lives in the file under assertion) cannot match itself.
    #[test]
    fn only_the_explicit_stop_command_clears_the_marker() {
        let code: String = include_str!("lifecycle.rs")
            .lines()
            .filter(|l| {
                let t = l.trim_start();
                !(t.starts_with("///") || t.starts_with("//!") || t.starts_with("//"))
            })
            .collect::<Vec<_>>()
            .join("\n");
        let needle = ["delete_server", "_config();"].concat();
        assert_eq!(
            code.matches(needle.as_str()).count(),
            1,
            "exactly one marker-deletion site must exist in this file"
        );
        let command = code
            .split("pub async fn stop_sharing(")
            .nth(1)
            .and_then(|rest| rest.split("pub async fn ").next())
            .expect("stop_sharing command must exist");
        assert!(
            command.contains(needle.as_str()),
            "the explicit Stop command must clear the auto-resume marker"
        );
        let inner = code
            .split("pub async fn stop_sharing_inner(")
            .nth(1)
            .and_then(|rest| rest.split("pub async fn ").next())
            .expect("stop_sharing_inner must exist");
        assert!(
            !inner.contains(needle.as_str()),
            "stop_sharing_inner is the quit-path stop — it must NOT clear the marker"
        );
    }

    /// R4-W1: a transactional STT switch (`save_settings_with_sharing`) starts
    /// and wires the prepared service BEFORE committing the proposed settings
    /// to the database. When a remote STT handle is present, the first
    /// dispatch after the switch — in BOTH directions (Cohere→Whisper and
    /// Whisper→Cohere) — must guard and upload with the prepared child's
    /// actual engine, never the still-old DB engine; and a failed commit must
    /// roll the bound identity back to the previous child's actual engine.
    #[cfg(unix)]
    #[tokio::test]
    async fn transactional_engine_switch_binds_prepared_engine_and_rolls_back_on_failure() {
        use medical_core::{
            traits::SttProvider,
            types::{
                settings::{LocalSttEngine, SttMode},
                stt::{AudioData, SttConfig},
            },
        };
        use medical_sharing::SharingConfig;
        use medical_stt_providers::remote_provider::RemoteSttProvider;
        use sha2::{Digest, Sha256};
        use std::sync::Arc;
        use tokio_util::sync::CancellationToken;

        let _serial = test_app_data_guard().await;
        let _strings = crate::testutil::StringSecretMockGuard::empty();
        let paired_path = super::super::test_app_data_dir()
            .unwrap()
            .join("sharing-paired.json");
        if paired_path.exists() {
            std::fs::remove_file(&paired_path).unwrap();
        }

        let Some(compiler) = ["cc", "clang", "gcc"].into_iter().find(|cc| {
            std::process::Command::new(cc)
                .arg("--version")
                .output()
                .is_ok_and(|o| o.status.success())
        }) else {
            eprintln!("SKIP transactional engine-switch test: no C compiler installed");
            return;
        };

        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("stt_child.c");
        std::fs::write(
            &source,
            r#"
#include <arpa/inet.h>
#include <ctype.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <strings.h>
#include <sys/socket.h>
#include <unistd.h>

static void log_upload(const char *argv0, const char *mode, const char *engine) {
    char path[4096];
    snprintf(path, sizeof path, "%s", argv0);
    char *slash = strrchr(path, '/');
    if (!slash) return;
    strcpy(slash + 1, "uploads.log");
    FILE *f = fopen(path, "a");
    if (f) {
        fprintf(f, "%s %s\n", mode, engine);
        fclose(f);
    }
}

int main(int argc, char **argv) {
    int port = 0;
    const char *mode = "unknown";
    for (int i = 1; i + 1 < argc; i++) {
        if (!strcmp(argv[i], "--port")) port = atoi(argv[i + 1]);
        if (!strcmp(argv[i], "--model-dir") || !strcmp(argv[i], "-m")) mode = argv[i + 1];
    }
    char pidpath[4096];
    snprintf(pidpath, sizeof pidpath, "%s", argv[0]);
    char *slash = strrchr(pidpath, '/');
    if (!slash) return 2;
    strcpy(slash + 1, "pids");
    FILE *pf = fopen(pidpath, "a");
    if (pf) { fprintf(pf, "%d %s\n", getpid(), mode); fclose(pf); }

    int s = socket(AF_INET, SOCK_STREAM, 0), one = 1;
    setsockopt(s, SOL_SOCKET, SO_REUSEADDR, &one, sizeof one);
    struct sockaddr_in a = {0};
    a.sin_family = AF_INET;
    a.sin_port = htons(port);
    a.sin_addr.s_addr = htonl(INADDR_LOOPBACK);
    if (bind(s, (struct sockaddr *)&a, sizeof a) || listen(s, 16)) return 4;

    for (;;) {
        int c = accept(s, 0, 0);
        if (c < 0) continue;
        char buf[16384];
        size_t used = 0;
        char *hdr_end = NULL;
        while (used + 1 < sizeof buf) {
            ssize_t n = read(c, buf + used, sizeof buf - 1 - used);
            if (n <= 0) break;
            used += (size_t)n;
            buf[used] = '\0';
            hdr_end = strstr(buf, "\r\n\r\n");
            if (hdr_end) break;
        }
        if (hdr_end) {
            size_t hdr_len = (size_t)(hdr_end - buf) + 4;
            size_t body_have = used - hdr_len;
            size_t content_len = 0;
            char engine[128] = "none";
            char *line = buf;
            while (line < hdr_end) {
                char *eol = strstr(line, "\r\n");
                if (!eol) break;
                size_t len = (size_t)(eol - line);
                if (len > 15 && !strncasecmp(line, "Content-Length:", 15)) {
                    content_len = (size_t)strtoul(line + 15, NULL, 10);
                } else if (len > 24 && !strncasecmp(line, "x-ferriscribe-stt-engine:", 25)) {
                    const char *v = line + 25;
                    while (v < eol && (*v == ' ' || *v == '\t')) v++;
                    size_t vlen = (size_t)(eol - v);
                    if (vlen >= sizeof engine) vlen = sizeof engine - 1;
                    memcpy(engine, v, vlen);
                    engine[vlen] = '\0';
                }
                line = eol + 2;
            }
            char sink[4096];
            while (body_have < content_len) {
                size_t want = content_len - body_have;
                if (want > sizeof sink) want = sizeof sink;
                ssize_t n = read(c, sink, want);
                if (n <= 0) break;
                body_have += (size_t)n;
            }
            if (!strncmp(buf, "POST /v1/audio/transcriptions ", 30)) {
                log_upload(argv[0], mode, engine);
                const char *body = "{\"text\":\"ok\",\"segments\":[]}";
                char resp[512];
                int rlen = snprintf(
                    resp, sizeof resp,
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: %zu\r\nConnection: close\r\n\r\n%s",
                    strlen(body), body
                );
                (void)write(c, resp, (size_t)rlen);
            } else {
                const char *body = "{\"status\":\"ok\"}";
                char resp[512];
                int rlen = snprintf(
                    resp, sizeof resp,
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: %zu\r\nConnection: close\r\n\r\n%s",
                    strlen(body), body
                );
                (void)write(c, resp, (size_t)rlen);
            }
        }
        close(c);
    }
}
"#,
        )
        .unwrap();

        let whisper = dir.path().join("whisper-server");
        assert!(
            std::process::Command::new(compiler)
                .arg(&source)
                .arg("-o")
                .arg(&whisper)
                .status()
                .unwrap()
                .success()
        );
        let cohere = dir.path().join("transcribe-server");
        std::fs::copy(&whisper, &cohere).unwrap();
        match medical_sharing::whisper_supervisor::WhisperSupervisor::stamp_cached_binary_for_test(
            dir.path(),
        ) {
            Ok(()) => {}
            Err(medical_sharing::whisper_supervisor::WhisperError::UnsupportedPlatform) => {
                eprintln!(
                    "SKIP transactional engine-switch test: unsupported whisper-server platform"
                );
                return;
            }
            Err(e) => panic!("stamp_cached_binary_for_test failed: {e}"),
        }
        let bytes = std::fs::read(&cohere).unwrap();
        let cohere_identity = (
            cohere,
            bytes.len() as u64,
            format!("{:x}", Sha256::digest(bytes)),
        );

        let listeners: Vec<_> = (0..5)
            .map(|_| std::net::TcpListener::bind("127.0.0.1:0").unwrap())
            .collect();
        let ports: Vec<_> = listeners
            .iter()
            .map(|l| l.local_addr().unwrap().port())
            .collect();
        drop(listeners);

        let make_sharing_cfg = |engine: LocalSttEngine, tag: &str| SharingConfig {
            friendly_name: format!("tx-{tag}"),
            binary_dir: dir.path().into(),
            cohere_server_binary: (engine == LocalSttEngine::Cohere)
                .then(|| cohere_identity.clone()),
            cohere_runtime_verifier: (engine == LocalSttEngine::Cohere)
                .then(|| Arc::new(|| true) as medical_sharing::whisper_supervisor::RuntimeVerifier),
            whisper_model_path: tag.into(),
            whisper_internal_port: ports[0],
            whisper_proxy_port: ports[1],
            ollama_proxy_port: ports[2],
            pairing_port: ports[3],
            vocab_port: ports[4],
            token_store_path: dir.path().join(format!("tokens-{tag}.db")),
            ..Default::default()
        };

        let silence = || {
            (
                AudioData {
                    samples: vec![0.0; 16_000],
                    sample_rate: 16_000,
                    channels: 1,
                },
                SttConfig {
                    language: Some("en".into()),
                    ..Default::default()
                },
            )
        };
        let uploads_path = dir.path().join("uploads.log");
        let read_uploads = || -> Vec<String> {
            std::fs::read_to_string(&uploads_path)
                .unwrap_or_default()
                .lines()
                .map(str::to_owned)
                .collect()
        };

        for (from, to, fail_commit) in [
            (LocalSttEngine::Cohere, LocalSttEngine::Whisper, false),
            (LocalSttEngine::Whisper, LocalSttEngine::Cohere, false),
            (LocalSttEngine::Cohere, LocalSttEngine::Whisper, true),
            (LocalSttEngine::Whisper, LocalSttEngine::Cohere, true),
        ] {
            let _ = std::fs::remove_file(&uploads_path);
            let initial_cfg = AppConfig {
                stt_mode: SttMode::Remote,
                local_stt_engine: from,
                stt_remote_host: "127.0.0.1".into(),
                stt_remote_port: ports[0],
                ..AppConfig::default()
            };
            let (state, _) = build_test_state_with_recording(initial_cfg, "synthetic").await;

            // Supported state: a live RemoteSttProvider handle exists across the
            // transactional switch.
            let remote = Arc::new(
                RemoteSttProvider::new_with_endpoint(
                    "127.0.0.1",
                    ports[0],
                    "whisper-1",
                    false,
                    None,
                    std::path::PathBuf::new(),
                    std::path::PathBuf::new(),
                    None,
                )
                .unwrap()
                .with_engine(Some(from)),
            );
            *state.remote_stt_provider.write().await = Some(Arc::clone(&remote));
            *state.stt_providers.lock().await =
                Some(Arc::clone(&remote) as Arc<dyn SttProvider + Send + Sync>);

            let from_tag = format!("from-{}-{}", from.as_str(), fail_commit);
            let to_tag = format!("to-{}-{}", to.as_str(), fail_commit);
            let current_cfg = make_sharing_cfg(from, &from_tag);
            let prepared_cfg = make_sharing_cfg(to, &to_tag);

            // Boot the initial running service through the real start helper.
            super::start_sharing_locked(&state, current_cfg.clone(), None, None)
                .await
                .unwrap();

            let mut proposed = AppConfig {
                stt_mode: SttMode::Remote,
                local_stt_engine: to,
                stt_remote_host: "127.0.0.1".into(),
                stt_remote_port: ports[0],
                ..AppConfig::default()
            };
            if fail_commit {
                // Passes prepared start, then fails inside save_settings_config_locked
                // to exercise rollback re-wiring after the new child already started.
                proposed.ollama_host = "api.openai.com".into();
                proposed.allow_public_endpoint = false;
            }

            let mutation = Arc::new(medical_stt_providers::models::cohere_settings_lock().await);
            let tx_result = super::run_prepared_sharing_transaction(
                &state,
                current_cfg,
                prepared_cfg,
                &proposed,
                None,
                mutation,
                None,
            )
            .await;

            assert_eq!(
                tx_result.is_ok(),
                !fail_commit,
                "from={from:?} to={to:?} fail_commit={fail_commit}: {tx_result:?}"
            );

            let expected_engine = if fail_commit { from } else { to };
            let expected_tag = if fail_commit { &from_tag } else { &to_tag };
            let saved = crate::commands::load_app_config(&state.db, "tx assert")
                .await
                .unwrap();
            assert_eq!(saved.local_stt_engine, expected_engine);

            // IMMEDIATELY after the transaction (no post-switch reinit): the
            // bound dispatch identity, language guard, and first upload header
            // must all match the child that is actually running.
            let mut dispatch = crate::commands::providers::capture_dispatch(&state).await;
            assert_eq!(
                dispatch.remote.as_ref().unwrap().target().engine,
                Some(expected_engine),
                "bound route engine must match the started child, not the pre-commit DB"
            );

            let hindi_guard =
                crate::commands::providers::language_guard(&mut dispatch, &saved, Some("hi")).await;
            match expected_engine {
                LocalSttEngine::Whisper => {
                    hindi_guard.expect("Whisper child must allow Hindi immediately after switch");
                    let (audio, mut stt_cfg) = silence();
                    stt_cfg.language = Some("hi".into());
                    dispatch
                        .stt
                        .unwrap()
                        .transcribe(audio, stt_cfg, CancellationToken::new())
                        .await
                        .expect("first upload to Whisper child must succeed");
                    assert_eq!(
                        read_uploads(),
                        vec![format!("{expected_tag} whisper")],
                        "first upload must reach the Whisper child with x-ferriscribe-stt-engine: whisper"
                    );
                }
                LocalSttEngine::Cohere => {
                    assert!(
                        hindi_guard.is_err(),
                        "Cohere child must refuse Hindi immediately after switch"
                    );
                    assert!(
                        read_uploads().is_empty(),
                        "refused Hindi request must never upload to the Cohere child"
                    );
                    let mut en_dispatch =
                        crate::commands::providers::capture_dispatch(&state).await;
                    crate::commands::providers::language_guard(
                        &mut en_dispatch,
                        &saved,
                        Some("en"),
                    )
                    .await
                    .expect("Cohere child must allow English");
                    let (audio, stt_cfg) = silence();
                    en_dispatch
                        .stt
                        .unwrap()
                        .transcribe(audio, stt_cfg, CancellationToken::new())
                        .await
                        .expect("first English upload to Cohere child must succeed");
                    assert_eq!(
                        read_uploads(),
                        vec![format!("{expected_tag} cohere")],
                        "first upload must reach the Cohere child with x-ferriscribe-stt-engine: cohere"
                    );
                }
            }

            super::stop_sharing_locked(&state).await.unwrap();
        }

        // Confirm every spawned child process was reaped.
        for line in std::fs::read_to_string(dir.path().join("pids"))
            .unwrap()
            .lines()
        {
            let pid = line.split_whitespace().next().unwrap();
            assert!(
                !std::process::Command::new("kill")
                    .args(["-0", pid])
                    .output()
                    .unwrap()
                    .status
                    .success(),
                "child {pid} was not reaped"
            );
        }
    }

    #[test]
    fn advertised_defaults_includes_ocr_and_translation_models() {
        let mut cfg = AppConfig::default();
        cfg.ai_provider = "omlx".into();
        cfg.ai_model = "Qwen3-32B".into();
        cfg.ocr_model = Some("GLM-OCR-bf16".into());
        cfg.translation_model = Some("Qwen3-4B".into());
        let defaults = super::advertised_defaults(&cfg);
        assert_eq!(defaults.default_ai_provider.as_deref(), Some("omlx"));
        assert_eq!(defaults.default_ai_model.as_deref(), Some("Qwen3-32B"));
        assert_eq!(defaults.default_ocr_model.as_deref(), Some("GLM-OCR-bf16"));
        assert_eq!(
            defaults.default_translation_model.as_deref(),
            Some("Qwen3-4B")
        );

        // Blank / whitespace values are omitted rather than advertised as empty strings.
        cfg.ocr_model = Some("   ".into());
        cfg.translation_model = None;
        let defaults = super::advertised_defaults(&cfg);
        assert_eq!(defaults.default_ocr_model, None);
        assert_eq!(defaults.default_translation_model, None);
    }

    #[test]
    fn build_sharing_config_gates_office_tls_opt_in_and_wires_vocab_api_acceptor() {
        let base = std::path::Path::new("/tmp/ferriscribe-test-data");
        assert_eq!(
            super::resolve_office_tls_dir(base, None),
            Some(base.join("tls"))
        );
        assert_eq!(
            super::resolve_office_tls_dir(base, Some("")),
            Some(base.join("tls"))
        );
        assert_eq!(
            super::resolve_office_tls_dir(base, Some("1")),
            Some(base.join("tls"))
        );
        assert_eq!(
            super::resolve_office_tls_dir(base, Some("true")),
            Some(base.join("tls"))
        );
        assert_eq!(
            super::resolve_office_tls_dir(base, Some("TRUE")),
            Some(base.join("tls"))
        );
        assert_eq!(super::resolve_office_tls_dir(base, Some("0")), None);
        assert_eq!(super::resolve_office_tls_dir(base, Some("false")), None);
        assert_eq!(super::resolve_office_tls_dir(base, Some("FALSE")), None);
        assert_eq!(super::resolve_office_tls_dir(base, Some("  0  ")), None);

        let code: String = include_str!("lifecycle.rs")
            .lines()
            .filter(|l| {
                let t = l.trim_start();
                !(t.starts_with("///") || t.starts_with("//!") || t.starts_with("//"))
            })
            .collect::<Vec<_>>()
            .join("\n");
        let build = code
            .split("async fn build_sharing_config(")
            .nth(1)
            .and_then(|rest| rest.split("\n}").next())
            .expect("build_sharing_config must exist");
        assert!(
            build.contains("resolve_office_tls_dir(&app_data")
                && build.contains("OFFICE_TLS_ENV")
                && !build.contains("tls_dir: None"),
            "live Office Server TLS must resolve via resolve_office_tls_dir + OFFICE_TLS_ENV"
        );
        let start = code
            .split("async fn start_sharing_locked(")
            .nth(1)
            .and_then(|rest| rest.split("\n}").next())
            .expect("start_sharing_locked must exist");
        assert!(
            start.contains("spawn_with_tls(") && start.contains("service.tls_acceptor()"),
            "vocab API must inherit the Office Server's TLS acceptor"
        );
    }

    #[tokio::test]
    async fn resolve_office_tls_dir_drives_real_sharing_service_default_on_https_and_opt_out_http()
    {
        use axum::routing::get;
        use medical_core::types::RemoteEndpoint;
        use std::time::Duration;

        // Fake upstream LM Studio backend answering /v1/models so
        // SharingService's readiness gate binds the LM Studio auth proxy.
        let upstream_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let upstream_port = upstream_listener.local_addr().unwrap().port();
        let upstream_task = tokio::spawn(async move {
            let app = axum::Router::new().route(
                "/v1/models",
                get(|| async {
                    axum::Json(serde_json::json!({
                        "data": [{ "id": "clinical-llm-8b" }]
                    }))
                }),
            );
            let _ = axum::serve(upstream_listener, app).await;
        });

        let alloc_free_port = || async {
            let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            l.local_addr().unwrap().port()
        };

        // 1. Default-on production config (`FERRISCRIBE_OFFICE_TLS` unset -> None).
        {
            let dir = tempfile::tempdir().unwrap();
            let pairing_port = alloc_free_port().await;
            let ollama_proxy_port = alloc_free_port().await;
            let whisper_proxy_port = alloc_free_port().await;
            let lm_proxy_port = alloc_free_port().await;
            let vocab_port = alloc_free_port().await;
            let whisper_internal_port = alloc_free_port().await;

            let cfg = medical_sharing::SharingConfig {
                friendly_name: "Default-On TLS Server".into(),
                ollama_proxy_port,
                whisper_proxy_port,
                pairing_port,
                whisper_internal_port,
                lmstudio_internal_port: Some(upstream_port),
                lmstudio_proxy_port: Some(lm_proxy_port),
                omlx_internal_port: None,
                omlx_proxy_port: None,
                vocab_port,
                token_store_path: dir.path().join("tokens.db"),
                token_store_key: [0x42u8; 32],
                binary_dir: dir.path().join("bin"),
                whisper_model_path: std::path::PathBuf::from("never"),
                whisper_internal_api_key: "k".into(),
                tls_dir: super::resolve_office_tls_dir(dir.path(), None),
                ..Default::default()
            };
            assert!(
                cfg.tls_dir.is_some(),
                "default-on resolve_office_tls_dir(None) must yield Some(tls_dir)"
            );
            let svc = medical_sharing::SharingService::new(cfg).expect("init default-on TLS svc");
            let fp = svc
                .tls_fingerprint()
                .expect("default-on TLS service must expose fingerprint")
                .to_string();
            svc.start_with_gate(Duration::from_secs(2))
                .await
                .expect("start default-on TLS service");

            // Probe /info over HTTPS with leaf-cert verification.
            let info_url = format!(
                "{}/info",
                medical_core::types::https_url("127.0.0.1", pairing_port)
            );
            let (leaf_fp, resp) = medical_core::tls_pin::probe_tls_leaf_fingerprint_and_get(
                &info_url,
                Duration::from_secs(3),
                Duration::from_secs(5),
            )
            .await
            .expect("default-on HTTPS /info probe must succeed");
            assert_eq!(leaf_fp, fp);
            let info_json: serde_json::Value = resp.json().await.unwrap();
            assert_eq!(info_json["tls_fingerprint"].as_str(), Some(fp.as_str()));
            assert_eq!(
                info_json["ports"]["lmstudio"].as_u64(),
                Some(lm_proxy_port as u64)
            );

            // Enroll via pinned RemoteEndpoint over HTTPS.
            let code = svc.pairing_state().issue_code().await;
            let pairing_ep = RemoteEndpoint {
                lan: Some("127.0.0.1".into()),
                tailscale: None,
                port: pairing_port,
                bearer: None,
                tls_fingerprint: Some(fp.clone()),
            };
            let pairing_base = pairing_ep.resolve_base_url().await.unwrap();
            assert!(pairing_base.starts_with("https://"));
            let enroll_json: serde_json::Value = pairing_ep
                .build_http_client(Some(Duration::from_secs(5)))
                .unwrap()
                .post(format!("{pairing_base}/pair/enroll"))
                .json(&serde_json::json!({ "code": code, "label": "u8-tls-client" }))
                .send()
                .await
                .expect("HTTPS enroll must succeed")
                .error_for_status()
                .unwrap()
                .json()
                .await
                .unwrap();
            let token = enroll_json["token"].as_str().unwrap().to_string();

            // Matching pin succeeds against the live TLS auth proxy.
            let proxy_ep = RemoteEndpoint {
                lan: Some("127.0.0.1".into()),
                tailscale: None,
                port: lm_proxy_port,
                bearer: Some(token.clone()),
                tls_fingerprint: Some(fp),
            };
            let proxy_base = proxy_ep.resolve_base_url().await.unwrap();
            let models: serde_json::Value = proxy_ep
                .build_http_client(Some(Duration::from_secs(5)))
                .unwrap()
                .get(format!("{proxy_base}/v1/models"))
                .bearer_auth(&token)
                .send()
                .await
                .expect("pinned HTTPS proxy request must succeed")
                .error_for_status()
                .unwrap()
                .json()
                .await
                .unwrap();
            assert_eq!(models["data"][0]["id"].as_str(), Some("clinical-llm-8b"));

            // Mismatched pin fails closed.
            let bad_ep = RemoteEndpoint {
                lan: Some("127.0.0.1".into()),
                tailscale: None,
                port: lm_proxy_port,
                bearer: Some(token),
                tls_fingerprint: Some(format!("sha256:{}", "00".repeat(32))),
            };
            let err = bad_ep
                .build_http_client(Some(Duration::from_secs(5)))
                .unwrap()
                .get(format!("{proxy_base}/v1/models"))
                .send()
                .await
                .expect_err("wrong TLS pin must fail closed");
            assert!(err.is_connect() || err.is_request());

            svc.stop().await.expect("stop sharing service");
        }

        // 2. Explicit opt-out (`FERRISCRIBE_OFFICE_TLS=0` -> plaintext HTTP).
        {
            let dir = tempfile::tempdir().unwrap();
            let pairing_port = alloc_free_port().await;
            let ollama_proxy_port = alloc_free_port().await;
            let whisper_proxy_port = alloc_free_port().await;
            let lm_proxy_port = alloc_free_port().await;
            let vocab_port = alloc_free_port().await;
            let whisper_internal_port = alloc_free_port().await;

            let cfg = medical_sharing::SharingConfig {
                friendly_name: "Opt-Out HTTP Server".into(),
                ollama_proxy_port,
                whisper_proxy_port,
                pairing_port,
                whisper_internal_port,
                lmstudio_internal_port: Some(upstream_port),
                lmstudio_proxy_port: Some(lm_proxy_port),
                omlx_internal_port: None,
                omlx_proxy_port: None,
                vocab_port,
                token_store_path: dir.path().join("tokens.db"),
                token_store_key: [0x43u8; 32],
                binary_dir: dir.path().join("bin"),
                whisper_model_path: std::path::PathBuf::from("never"),
                whisper_internal_api_key: "k".into(),
                tls_dir: super::resolve_office_tls_dir(dir.path(), Some("0")),
                ..Default::default()
            };
            assert!(
                cfg.tls_dir.is_none(),
                "FERRISCRIBE_OFFICE_TLS=0 must yield None"
            );
            let svc = medical_sharing::SharingService::new(cfg).expect("init opt-out HTTP svc");
            assert_eq!(svc.tls_fingerprint(), None);
            assert!(svc.tls_acceptor().is_none());
            svc.start_with_gate(Duration::from_secs(2))
                .await
                .expect("start opt-out HTTP service");

            let pairing_ep = RemoteEndpoint {
                lan: Some("127.0.0.1".into()),
                tailscale: None,
                port: pairing_port,
                bearer: None,
                tls_fingerprint: None,
            };
            let pairing_base = pairing_ep.resolve_base_url().await.unwrap();
            assert!(pairing_base.starts_with("http://"));
            let client = pairing_ep
                .build_http_client(Some(Duration::from_secs(5)))
                .unwrap();
            let info_json: serde_json::Value = client
                .get(format!("{pairing_base}/info"))
                .send()
                .await
                .expect("opt-out plaintext HTTP /info must succeed")
                .error_for_status()
                .unwrap()
                .json()
                .await
                .unwrap();
            assert!(info_json["tls_fingerprint"].is_null());

            let code = svc.pairing_state().issue_code().await;
            let enroll_json: serde_json::Value = client
                .post(format!("{pairing_base}/pair/enroll"))
                .json(&serde_json::json!({ "code": code, "label": "u8-http-client" }))
                .send()
                .await
                .expect("plaintext HTTP enroll must succeed")
                .error_for_status()
                .unwrap()
                .json()
                .await
                .unwrap();
            let token = enroll_json["token"].as_str().unwrap().to_string();

            let models: serde_json::Value = client
                .get(format!("http://127.0.0.1:{lm_proxy_port}/v1/models"))
                .bearer_auth(&token)
                .send()
                .await
                .expect("plaintext HTTP proxy request must succeed")
                .error_for_status()
                .unwrap()
                .json()
                .await
                .unwrap();
            assert_eq!(models["data"][0]["id"].as_str(), Some("clinical-llm-8b"));

            svc.stop().await.expect("stop sharing service");
        }

        upstream_task.abort();
    }

    #[tokio::test]
    async fn sharing_service_with_tls_dir_exposes_persistent_identity_and_acceptor() {
        let dir = tempfile::tempdir().expect("tempdir");
        let tls_dir = dir.path().join("tls");
        let cfg = medical_sharing::SharingConfig {
            friendly_name: "Lifecycle TLS Server".into(),
            token_store_path: dir.path().join("tokens.db"),
            token_store_key: [7u8; 32],
            tls_dir: Some(tls_dir.clone()),
            ..Default::default()
        };
        let svc = medical_sharing::SharingService::new(cfg.clone()).expect("init TLS service");
        let fp = svc
            .tls_fingerprint()
            .expect("fingerprint must be present")
            .to_string();
        assert!(fp.starts_with(medical_sharing::tls::FINGERPRINT_PREFIX));
        assert!(svc.tls_acceptor().is_some());

        // Second start against the same data dir reloads the identical fingerprint.
        let svc2 = medical_sharing::SharingService::new(cfg).expect("reload TLS service");
        assert_eq!(svc2.tls_fingerprint(), Some(fp.as_str()));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let key_mode = std::fs::metadata(tls_dir.join(medical_sharing::tls::KEY_FILENAME))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(key_mode, 0o600);
        }
    }

    /// Regression test (#85.2): legacy pre-integrity Whisper secondary installs
    /// (`whisper-server` + matching `.whisper-manifest-version`, no receipt)
    /// trigger staged re-verification at Office Server startup so Cohere-primary
    /// + Whisper-secondary upgrades don't silently lose Whisper, while tampered
    /// receipts, tampered binaries, and symlinks ALWAYS fail closed without
    /// calling re-verification.
    #[tokio::test]
    async fn whisper_secondary_upgrade_reverify_and_fail_closed_invariants() {
        use medical_sharing::whisper_supervisor::{WhisperError, WhisperSupervisor};
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let dir = tempfile::tempdir().unwrap();
        let bin_dir = dir.path().join("bin");
        std::fs::create_dir_all(&bin_dir).unwrap();
        let model = dir.path().join("ggml-large-v3-turbo.bin");
        std::fs::write(&model, b"synthetic-model").unwrap();
        let binary_name = if cfg!(windows) {
            "whisper-server.exe"
        } else {
            "whisper-server"
        };
        let bin_path = bin_dir.join(binary_name);
        std::fs::write(&bin_path, b"synthetic-whisper-binary").unwrap();

        // Check platform support via stamp_cached_binary_for_test first so
        // unsupported platforms (macos-x86_64 / linux-aarch64) skip cleanly.
        match WhisperSupervisor::stamp_cached_binary_for_test(&bin_dir) {
            Ok(()) => {}
            Err(WhisperError::UnsupportedPlatform) => {
                eprintln!(
                    "SKIP whisper secondary upgrade test: unsupported whisper-server platform"
                );
                return;
            }
            Err(e) => panic!("stamp_cached_binary_for_test failed: {e}"),
        }

        // Remove ONLY the receipt to simulate a legacy pre-integrity install
        // (binary + current `.whisper-manifest-version` remain).
        std::fs::remove_file(bin_dir.join(".whisper-binary-integrity.json")).unwrap();

        // 1. Offline failure during re-verify fails closed AND preserves binary.
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_ref = Arc::clone(&calls);
        let ready_offline =
            super::whisper_secondary_ready_with_reverify(dir.path(), &model, move || {
                calls_ref.fetch_add(1, Ordering::SeqCst);
                async { Err(WhisperError::Download("offline".into())) }
            })
            .await;
        assert!(!ready_offline, "offline legacy upgrade must fail closed");
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(bin_path.is_file(), "prior binary must remain intact");

        // 2. Online re-verify that stamps a valid receipt restores secondary Whisper!
        let bin_dir_for_stamp = bin_dir.clone();
        let ready_online =
            super::whisper_secondary_ready_with_reverify(dir.path(), &model, move || async move {
                WhisperSupervisor::stamp_cached_binary_for_test(&bin_dir_for_stamp)
            })
            .await;
        assert!(
            ready_online,
            "verified legacy upgrade must restore Whisper secondary engine"
        );

        // 3. Corrupt receipt MUST fail closed without ever invoking re-verify.
        std::fs::write(bin_dir.join(".whisper-binary-integrity.json"), b"{bad").unwrap();
        let corrupt_calls = Arc::new(AtomicUsize::new(0));
        let corrupt_ref = Arc::clone(&corrupt_calls);
        let ready_corrupt =
            super::whisper_secondary_ready_with_reverify(dir.path(), &model, move || {
                corrupt_ref.fetch_add(1, Ordering::SeqCst);
                async { Ok(()) }
            })
            .await;
        assert!(!ready_corrupt, "corrupt receipt must fail closed");
        assert_eq!(
            corrupt_calls.load(Ordering::SeqCst),
            0,
            "corrupt receipt must not be treated as a legacy upgrade"
        );

        // 4. Symlinked binary without receipt MUST fail closed without re-verify.
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            std::fs::remove_file(bin_dir.join(".whisper-binary-integrity.json")).unwrap();
            let decoy = dir.path().join("decoy-bin");
            std::fs::write(&decoy, b"decoy").unwrap();
            std::fs::remove_file(&bin_path).unwrap();
            symlink(&decoy, &bin_path).unwrap();

            let sym_calls = Arc::new(AtomicUsize::new(0));
            let sym_ref = Arc::clone(&sym_calls);
            let ready_sym =
                super::whisper_secondary_ready_with_reverify(dir.path(), &model, move || {
                    sym_ref.fetch_add(1, Ordering::SeqCst);
                    async { Ok(()) }
                })
                .await;
            assert!(!ready_sym, "symlinked binary must fail closed");
            assert_eq!(sym_calls.load(Ordering::SeqCst), 0);
        }
    }
}
