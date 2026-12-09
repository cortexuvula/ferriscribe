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
    start_sharing_locked(state, config, app_handle, None).await
}

async fn start_sharing_locked(
    state: &AppState,
    cfg: SharingConfig,
    app_handle: tauri::AppHandle,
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
    let watcher_client = reqwest::Client::builder()
        .connect_timeout(std::time::Duration::from_secs(3))
        .timeout(std::time::Duration::from_secs(3))
        .build()
        .map_err(|e| AppError::Other(e.to_string()))?;
    let service =
        start_prepared_sharing_service(cfg, std::time::Duration::from_secs(5), model_start_timeout)
            .await?;
    // Spawn the vocab CRUD API on the configured port. Failures here are
    // logged but don't abort sharing — clients on older versions don't
    // expect a vocab API anyway, so they degrade gracefully. The app handle
    // lets the vocab API emit Tauri events to this server's own frontend
    // when a remote client pushes recordings (so the Recordings view
    // refreshes).
    let vocab_handle = match crate::sharing_vocab_api::spawn(
        std::sync::Arc::clone(&state.db),
        service.token_store(),
        service.config().vocab_port,
        state.data_dir.clone(),
        app_handle.clone(),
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
    service.spawn_readiness_watcher(watcher_client);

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

    // All fallible wiring runs BEFORE the state slots are assigned: a failure
    // here unwinds (stop service, abort the vocab API) instead of leaving a
    // dead service wedged in `state.sharing` — which would make every later
    // start fail with "sharing already running" while an orphaned vocab API
    // keeps serving PHI over HTTP until restart.
    if let Err(e) = wire_upstream_endpoints(state).await {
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

/// Post-start wiring for the office server's own AI/STT providers: installs
/// the persistent Ollama service (best-effort), then points the providers at
/// the local upstream ports. Runs before `state.sharing` is assigned so a
/// failure unwinds the whole start (see `start_sharing_inner`).
async fn wire_upstream_endpoints(state: &AppState) -> AppResult<()> {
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

    // Heavy-box routing: this machine IS the office server, so route AI/STT
    // calls to the upstream services on localhost directly — no proxy hop, no
    // bearer needed. Ports are the upstream ports (Ollama 11434, LM Studio
    // 1234, oMLX 8000, whisper.cpp 8080), NOT the proxy ports
    // (11435 / 1235 / 8001 / 8081).
    let allow_public = crate::commands::load_app_config(&state.db, "sharing start")
        .await?
        .allow_public_endpoint;
    use medical_core::types::RemoteEndpoint;
    let endpoint = |port: u16| {
        Some(RemoteEndpoint {
            lan: Some("127.0.0.1".to_string()),
            tailscale: None,
            port,
            bearer: None,
        })
    };
    let local_ollama = endpoint(11434);
    let local_lmstudio = endpoint(1234);
    let local_omlx = endpoint(8000);
    let local_whisper = endpoint(8080);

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
    {
        let provider = { state.remote_stt_provider.read().await.clone() };
        if let Some(p) = provider
            && let Err(e) = p.set_endpoint(local_whisper, allow_public).await
        {
            return Err(e);
        }
    }
    Ok(())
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

    // Restore provider endpoints to pre-sharing configuration.
    // If this machine is also paired as a client to another server, restore the
    // paired endpoint; otherwise revert to None (local-only mode).
    let allow_public = crate::commands::load_app_config(&state.db, "sharing stop")
        .await?
        .allow_public_endpoint;
    let paired = crate::state::load_paired_connection_offload().await;
    let bearer = if paired.is_some() {
        crate::state::load_sharing_bearer_offload().await
    } else {
        None
    };

    let eps = if let Some(ref p) = paired {
        super::paired_endpoints(p, bearer)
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
            p.set_endpoint(eps.whisper, allow_public).await?;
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
        cohere_runtime_verifier: cohere_server_binary.as_ref().map(|_| {
            let data = state.data_dir.clone();
            Arc::new(move || medical_stt_providers::models::verified_cohere_server(&data).is_ok())
                as medical_sharing::whisper_supervisor::RuntimeVerifier
        }),
        cohere_server_binary,
        whisper_model_path: model_path,
        whisper_internal_api_key: hex::encode(whisper_api),
        version: env!("CARGO_PKG_VERSION").to_string(),
        defaults: advertised_defaults(settings),
    })
}

/// The clinical LLM this office server advertises on `/pair/enroll`: its own
/// configured provider and model. An empty value is omitted rather than
/// advertised as an empty id.
pub(crate) fn advertised_defaults(
    settings: &medical_core::types::settings::AppConfig,
) -> medical_sharing::orchestrator::ServerDefaults {
    let non_empty = |value: &str| (!value.is_empty()).then(|| value.to_string());
    medical_sharing::orchestrator::ServerDefaults {
        default_ai_provider: non_empty(&settings.ai_provider),
        default_ai_model: non_empty(&settings.ai_model),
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
        let manifest: serde_json::Value = serde_json::from_str(include_str!(
            "../../../../crates/sharing/whisper-manifest.json"
        ))
        .unwrap();
        std::fs::write(
            dir.path().join(".whisper-manifest-version"),
            manifest["version"].as_str().unwrap(),
        )
        .unwrap();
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
}
