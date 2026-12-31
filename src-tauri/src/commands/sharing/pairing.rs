//! Pairing flow: QR generation + client list/revoke (server side), plus the
//! client-side `pair_with_server` / `paired_endpoint` / `unpair` commands.

use medical_core::error::{AppError, AppResult};
use medical_core::types::is_specialized_model;
use medical_sharing::orchestrator::ServerDefaults;
use medical_sharing::qr::{PairPayload, PairPorts, encode_with_tls};
use tauri::State;

use crate::state::AppState;

use super::{ClientDto, PairedConnection, paired_connection_path};

fn format_pairing_qr_parts(
    cfg: &medical_sharing::SharingConfig,
    tls_fingerprint: Option<&str>,
    lan: Option<String>,
    tailscale: Option<String>,
    code: String,
) -> String {
    let payload = PairPayload {
        host: cfg.friendly_name.clone(),
        lan,
        tailscale,
        ports: PairPorts {
            ollama: cfg.ollama_proxy_port,
            whisper: cfg.whisper_proxy_port,
            pairing: cfg.pairing_port,
            lmstudio: cfg.lmstudio_proxy_port,
            omlx: cfg.omlx_proxy_port,
            vocab: Some(cfg.vocab_port),
        },
        code,
    };
    encode_with_tls(&payload, tls_fingerprint)
}

#[cfg(test)]
fn format_pairing_qr(
    svc: &medical_sharing::SharingService,
    lan: Option<String>,
    tailscale: Option<String>,
    code: String,
) -> String {
    format_pairing_qr_parts(svc.config(), svc.tls_fingerprint(), lan, tailscale, code)
}

#[tauri::command]
pub async fn pairing_qr(state: State<'_, AppState>) -> AppResult<String> {
    let (cfg, tls_fingerprint, code) = {
        let svc = state.sharing.read().await;
        let svc = svc
            .as_ref()
            .ok_or_else(|| AppError::Other("sharing not running".into()))?;
        let code = svc.pairing_state().issue_code().await;
        (
            svc.config().clone(),
            svc.tls_fingerprint().map(str::to_string),
            code,
        )
    };
    // `state.sharing` read lock is dropped before probing network/Tailscale so
    // `stop_sharing` and lifecycle transitions never wait on the Tailscale CLI.
    let lan = local_lan_address();
    let tailscale = tailscale_address().await;
    Ok(format_pairing_qr_parts(
        &cfg,
        tls_fingerprint.as_deref(),
        lan,
        tailscale,
        code,
    ))
}

#[tauri::command]
pub async fn list_paired_clients(state: State<'_, AppState>) -> AppResult<Vec<ClientDto>> {
    let svc = state.sharing.read().await;
    let svc = svc
        .as_ref()
        .ok_or_else(|| AppError::Other("sharing not running".into()))?;
    let rows = svc
        .token_store()
        .list()
        .map_err(|e| AppError::Other(e.to_string()))?;
    Ok(rows
        .into_iter()
        .map(|r| ClientDto {
            id: r.id,
            label: r.label,
        })
        .collect())
}

#[tauri::command]
pub async fn revoke_client(state: State<'_, AppState>, id: i64) -> AppResult<()> {
    let svc = state.sharing.read().await;
    let svc = svc
        .as_ref()
        .ok_or_else(|| AppError::Other("sharing not running".into()))?;
    svc.token_store()
        .revoke(id)
        .map_err(|e| AppError::Other(e.to_string()))?;
    Ok(())
}

#[tauri::command]
pub async fn rename_client(state: State<'_, AppState>, id: i64, label: String) -> AppResult<()> {
    if label.trim().is_empty() {
        return Err(AppError::Other("label cannot be empty".into()));
    }
    let svc = state.sharing.read().await;
    let svc = svc
        .as_ref()
        .ok_or_else(|| AppError::Other("sharing not running".into()))?;
    svc.token_store()
        .update_label(id, &label)
        .map_err(|e| AppError::Other(e.to_string()))?;
    Ok(())
}

#[tauri::command]
pub fn suggested_client_label() -> String {
    medical_sharing::suggested_label::suggested_client_label()
}

/// Outcome of a single pair-enroll attempt against one base URL.
///
/// `Connect` signals a transport-level failure (TCP refused, DNS unresolved,
/// timeout) — the caller may choose to retry against a different address.
/// `Final` signals a definitive outcome (HTTP rejection, malformed body,
/// missing token field) that should bubble up without retry.
enum PairAttemptError {
    Connect(reqwest::Error),
    Final(AppError),
}

/// Perform a single pair-enroll POST against `base` and return the parsed
/// JSON body on success. Discriminates connect-level failures (retryable)
/// from server-level rejections (not retryable). Private to this module.
async fn try_pair_at_base(
    http: &reqwest::Client,
    base: &str,
    body: &serde_json::Value,
) -> Result<serde_json::Value, PairAttemptError> {
    let resp = http
        .post(format!("{base}/pair/enroll"))
        .timeout(std::time::Duration::from_secs(10))
        .json(body)
        .send()
        .await
        .map_err(|e| {
            if e.is_connect() || e.is_timeout() {
                PairAttemptError::Connect(e)
            } else {
                PairAttemptError::Final(AppError::Other(e.to_string()))
            }
        })?;

    if !resp.status().is_success() {
        let status = resp.status();
        let body_text = medical_core::http_error_body::read_error_body(resp, 200).await;
        return Err(PairAttemptError::Final(AppError::Other(format!(
            "server rejected pair: {status} {body_text}"
        ))));
    }

    resp.json()
        .await
        .map_err(|e| PairAttemptError::Final(AppError::Other(e.to_string())))
}

/// Pair with an office server: POST the enroll code, receive a bearer token,
/// persist the token in the OS keychain, and persist the non-secret endpoint
/// metadata to disk. Returns nothing to the frontend — no raw token is ever
/// sent to JS.
///
/// After persisting, the in-memory Ollama, LM Studio, oMLX, and remote-STT
/// providers are updated immediately so the "models visible" success message
/// in the UI is truthful without requiring an app restart.
///
/// If the client's current `ai_provider` doesn't answer through the office
/// server's proxies (e.g. a fresh install defaults to `"lmstudio"` but the
/// office runs Ollama only), the pair flow probes each advertised provider
/// proxy — the server's own advertised provider first — and switches to the
/// first one that answers: pairing succeeds as long as ANY of Ollama, LM
/// Studio, or oMLX is available. The generation model is then validated
/// against what that provider offers and must be a general-chat model,
/// preferring the clinical LLM the server advertises.
#[tauri::command]
pub async fn pair_with_server(
    state: State<'_, AppState>,
    lan: Option<String>,
    tailscale: Option<String>,
    ports: PairPorts,
    code: String,
    label: String,
    tls_fingerprint: Option<String>,
) -> AppResult<()> {
    pair_with_server_inner_with_tls(&state, lan, tailscale, ports, code, label, tls_fingerprint)
        .await
}

/// Testable core of [`pair_with_server`] for legacy plaintext pairings.
#[cfg(test)]
pub(super) async fn pair_with_server_inner(
    state: &AppState,
    lan: Option<String>,
    tailscale: Option<String>,
    ports: PairPorts,
    code: String,
    label: String,
) -> AppResult<()> {
    pair_with_server_inner_with_tls(state, lan, tailscale, ports, code, label, None).await
}

/// Build an HTTP client matching the pair flow's TLS policy (pinned HTTPS when
/// `tls_fingerprint` is `Some`, shared `state.http_client` when `None`).
fn build_pair_http_client(
    state: &AppState,
    tls_fingerprint: Option<&str>,
    timeout: std::time::Duration,
) -> AppResult<reqwest::Client> {
    if let Some(fp) = tls_fingerprint {
        medical_core::tls_pin::build_pinned_reqwest_client(fp, Some(timeout))
            .map_err(|e| AppError::Other(format!("invalid Office Server TLS fingerprint: {e}")))
    } else {
        Ok(state.http_client.as_ref().clone())
    }
}

/// Testable core of [`pair_with_server`] supporting optional pinned self-signed
/// HTTPS (`tls_fingerprint = Some("sha256:...")`).
#[allow(clippy::too_many_arguments)]
pub(super) async fn pair_with_server_inner_with_tls(
    state: &AppState,
    lan: Option<String>,
    tailscale: Option<String>,
    ports: PairPorts,
    code: String,
    label: String,
    tls_fingerprint: Option<String>,
) -> AppResult<()> {
    let tls_fingerprint = match tls_fingerprint
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(raw) => Some(
            medical_core::tls_pin::normalize_fingerprint(raw)
                .map_err(|e| AppError::InvalidInput(format!("invalid TLS fingerprint: {e}")))?,
        ),
        None => None,
    };
    let use_tls = tls_fingerprint.is_some();
    let pair_http = build_pair_http_client(
        state,
        tls_fingerprint.as_deref(),
        std::time::Duration::from_secs(10),
    )?;

    // ── Pre-Phase 1: enforce local-only endpoint policy BEFORE handshake ──
    // Never transmit pairing codes or hostnames to a public/unknown endpoint
    // unless the user has explicitly enabled `allow_public_endpoint`.
    let initial_cfg = crate::commands::load_app_config(&state.db, "pairing").await?;
    let lan_check = lan.clone();
    let ts_check = tailscale.clone();
    let allow_public = initial_cfg.allow_public_endpoint;
    tokio::task::spawn_blocking(move || {
        medical_core::endpoint_policy::validate_endpoint_pair(
            lan_check.as_deref(),
            ts_check.as_deref(),
            allow_public,
        )
        .map_err(|e| AppError::invalid_endpoint_for(e, "sharing host"))
    })
    .await
    .map_err(crate::commands::join_err)??;

    // ── Phase 1: handshake ──
    let body = serde_json::json!({ "code": code, "label": label });
    let (winning_host, v) = pair_handshake(
        &pair_http,
        lan.as_deref(),
        tailscale.as_deref(),
        ports.pairing,
        use_tls,
        &body,
    )
    .await?;
    let token = bearer_from_enroll_response(&v)?;
    let server_defaults = server_defaults_from_enroll_response(&v);

    // Serialize metadata/bearer changes, config writes and live publication
    // as one pairing operation, starting before either snapshot source changes.
    let mutation = std::sync::Arc::new(medical_stt_providers::models::cohere_settings_lock().await);
    // Snapshot prior Phase 2/3/4/6 state so a failure in Phase 2b/3/4/6 can
    // roll back `sharing-paired.json`, keychain slots, `stt_mode`, and live
    // AI/STT providers without leaving orphaned pairing credentials or live
    // endpoints pointing at the failed server.
    let prior_conn = state.pairing_cache.load_paired_connection().await;
    let prior_bearer = state.pairing_cache.load_sharing_bearer().await;
    let prior_cfg = crate::commands::load_app_config(&state.db, "pairing")
        .await
        .ok()
        .unwrap_or(initial_cfg);
    let prior_service_keys: [(&'static str, Result<Option<String>, String>); 4] = {
        let keys = std::sync::Arc::clone(&state.keys);
        tokio::task::spawn_blocking(move || {
            [
                "stt_remote_api_key",
                "ollama_api_key",
                "lmstudio_api_key",
                "omlx_api_key",
            ]
            .map(|slot| (slot, keys.get_key(slot).map_err(|e| e.to_string())))
        })
        .await
        .map_err(crate::commands::join_err)?
    };

    state
        .stt_generation
        .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    state
        .ai_generation
        .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    // ── Phase 2: persist credentials + connection metadata (offloaded) ──
    let conn = PairedConnection {
        lan,
        tailscale,
        ports: ports.clone(),
        label,
        tls_fingerprint: tls_fingerprint.clone(),
    };
    {
        let worker_mutation = std::sync::Arc::clone(&mutation);
        let token_for_worker = token.clone();
        let conn_for_worker = conn.clone();
        let prior_conn_for_worker = prior_conn.clone();
        let prior_bearer_for_worker = prior_bearer.clone();
        let pairing_cache = std::sync::Arc::clone(&state.pairing_cache);
        let phase2_result = tokio::task::spawn_blocking(move || -> AppResult<()> {
            let _mutation = worker_mutation;
            store_sharing_bearer(&token_for_worker)?;
            if let Err(err) = persist_connection_metadata(&conn_for_worker) {
                rollback_phase2(
                    prior_conn_for_worker.as_ref(),
                    prior_bearer_for_worker.as_deref(),
                );
                pairing_cache.invalidate();
                return Err(err);
            }
            pairing_cache.invalidate();
            Ok(())
        })
        .await
        .map_err(crate::commands::join_err)?;
        phase2_result?;
    }

    // ── Phase 3: re-point the live AI providers through the office proxies ──
    let (pair_cfg, eps) = match wire_ai_provider_endpoints(state, &conn, &token).await {
        Ok(res) => res,
        Err(err) => {
            rollback_pair_mutation(
                state,
                &mutation,
                prior_conn.as_ref(),
                prior_bearer.as_deref(),
                &prior_cfg,
                &prior_service_keys,
                false,
                false,
            )
            .await;
            return Err(err);
        }
    };

    // ── Phase 4: route STT through the office whisper proxy ──
    if let Err(err) = switch_stt_to_remote_locked(state, eps.whisper.clone(), &mutation).await {
        rollback_pair_mutation(
            state,
            &mutation,
            prior_conn.as_ref(),
            prior_bearer.as_deref(),
            &prior_cfg,
            &prior_service_keys,
            true,
            false,
        )
        .await;
        return Err(err);
    }

    // ── Phase 5: availability-aware provider + model selection ──
    let (current_answers, chosen_provider) = select_served_provider(
        &pair_http,
        &pair_cfg.ai_provider,
        &ports,
        &winning_host,
        &token,
        use_tls,
        server_defaults.default_ai_provider.as_deref(),
    )
    .await;
    let effective_provider = chosen_provider
        .clone()
        .or_else(|| current_answers.then(|| pair_cfg.ai_provider.clone()));
    let (chosen_model, chosen_ocr_model, chosen_translation_model) = refresh_model_choice(
        state,
        effective_provider.as_deref(),
        &pair_cfg.ai_model,
        pair_cfg.ocr_model.as_deref(),
        pair_cfg.translation_model.as_deref(),
        server_defaults.default_ai_model.as_deref(),
        server_defaults.default_ocr_model.as_deref(),
        server_defaults.default_translation_model.as_deref(),
    )
    .await;

    // ── Phase 6: mirror the bearer into per-service slots + persist AppConfig ──
    if let Err(err) = persist_pair_settings(
        state,
        &mutation,
        &winning_host,
        &ports,
        &token,
        chosen_provider.as_deref(),
        chosen_model.as_deref(),
        chosen_ocr_model.as_deref(),
        chosen_translation_model,
    )
    .await
    {
        rollback_pair_mutation(
            state,
            &mutation,
            prior_conn.as_ref(),
            prior_bearer.as_deref(),
            &prior_cfg,
            &prior_service_keys,
            true,
            true,
        )
        .await;
        return Err(err);
    }
    Ok(())
}

/// Full rollback for Phase 3/4/6 failures: restores Phase 2 credentials,
/// per-service keychain slots (ONLY when Phase 6 began mutating them and ONLY
/// for slots whose pre-pair snapshot read cleanly), `stt_mode`/`stt_remote_engine`
/// in AppConfig (when Phase 4 ran), and re-initializes the live AI and STT
/// providers respecting per-service ownership (`owned_paired_endpoints`) so
/// custom provider overrides are never clobbered.
#[allow(clippy::too_many_arguments)]
async fn rollback_pair_mutation(
    state: &AppState,
    mutation: &std::sync::Arc<tokio::sync::MutexGuard<'static, ()>>,
    prior_conn: Option<&PairedConnection>,
    prior_bearer: Option<&str>,
    prior_cfg: &medical_core::types::settings::AppConfig,
    prior_service_keys: &[(&'static str, Result<Option<String>, String>); 4],
    revert_stt: bool,
    revert_service_keys: bool,
) {
    let db = std::sync::Arc::clone(&state.db);
    let keys = std::sync::Arc::clone(&state.keys);
    let pairing_cache = std::sync::Arc::clone(&state.pairing_cache);
    let data_dir = state.data_dir.clone();
    let worker_mutation = std::sync::Arc::clone(mutation);
    let prior_conn_owned = prior_conn.cloned();
    let prior_bearer_owned = prior_bearer.map(str::to_string);
    let prior_cfg_owned = prior_cfg.clone();
    let prior_keys_owned = prior_service_keys.clone();

    let handles = tokio::task::spawn_blocking(move || {
        let _mutation = worker_mutation;
        rollback_phase2(prior_conn_owned.as_ref(), prior_bearer_owned.as_deref());
        pairing_cache.invalidate();

        if revert_service_keys {
            for (slot, prev_res) in &prior_keys_owned {
                match prev_res {
                    Ok(Some(v)) => {
                        if let Err(e) = keys.store_key(slot, v) {
                            tracing::warn!(slot, error = %e, "pair rollback: failed to restore prior service key");
                        }
                    }
                    Ok(None) => {
                        let _ = keys.remove_key(slot);
                    }
                    Err(_) => {
                        // Never delete or overwrite a key slot whose prior
                        // value could not be read cleanly before pairing.
                        tracing::warn!(
                            slot,
                            "pair rollback: skipping service key restore because prior snapshot failed"
                        );
                    }
                }
            }
        }

        let restored_cfg = if revert_stt {
            let prev_mode = prior_cfg_owned.stt_mode;
            let prev_engine = prior_cfg_owned.stt_remote_engine;
            let db_res = (|| -> AppResult<medical_core::types::settings::AppConfig> {
                let conn = db.conn().map_err(|e| AppError::Other(e.to_string()))?;
                let mut cfg = medical_db::settings::SettingsRepo::load_config(&conn)
                    .map_err(|e| AppError::Other(e.to_string()))?;
                cfg.migrate();
                if cfg.stt_mode != prev_mode || cfg.stt_remote_engine != prev_engine {
                    cfg.stt_mode = prev_mode;
                    cfg.stt_remote_engine = prev_engine;
                    medical_db::settings::SettingsRepo::save_config(&conn, &cfg)
                        .map_err(|e| AppError::Other(e.to_string()))?;
                }
                Ok(cfg)
            })();
            match db_res {
                Ok(cfg) => cfg,
                Err(e) => {
                    tracing::warn!(error = %e, "pair rollback: failed to restore prior stt_mode");
                    prior_cfg_owned
                }
            }
        } else {
            prior_cfg_owned
        };

        let prior_eps = prior_conn_owned.map(|c| {
            super::owned_paired_endpoints(
                &c,
                prior_bearer_owned.clone(),
                &restored_cfg,
                keys.as_ref(),
            )
        });
        let (ollama_ep, lmstudio_ep, omlx_ep, whisper_ep) = match prior_eps {
            Some(eps) => (eps.ollama, eps.lmstudio, eps.omlx, eps.whisper),
            None => (None, None, None, None),
        };
        let mut ai_handles = crate::state::init_ai_providers(
            &restored_cfg,
            Some(keys.as_ref()),
            ollama_ep,
            lmstudio_ep,
            omlx_ep,
        );
        ai_handles.registry.set_active(&restored_cfg.ai_provider);

        let stt_handles = if revert_stt {
            Some(crate::state::init_stt_providers_with_keys(
                &data_dir,
                &restored_cfg,
                Some(keys.as_ref()),
                whisper_ep,
            ))
        } else {
            None
        };
        (ai_handles, stt_handles)
    })
    .await;

    match handles {
        Ok((ai_handles, stt_handles)) => {
            crate::commands::providers::publish_ai_locked(state, ai_handles, mutation).await;
            if let Some(stt_handles) = stt_handles {
                crate::commands::providers::publish_stt_locked(state, stt_handles, mutation).await;
            }
        }
        Err(e) => {
            tracing::warn!(error = %e, "pair rollback: blocking worker task failed");
        }
    }
}

/// Restore Phase 2 (`sharing-paired.json` + keychain bearer) to its prior
/// state after a failure in Phase 2b/3/4/6 so orphaned pairing credentials
/// never survive to the next app boot.
fn rollback_phase2(prior_conn: Option<&PairedConnection>, prior_bearer: Option<&str>) {
    match prior_bearer {
        Some(prev) => {
            if let Err(e) = store_sharing_bearer(prev) {
                tracing::warn!(error = %e, "pair rollback: failed to restore prior bearer");
            }
        }
        None => {
            let _ = medical_security::keychain::delete_string_secret(
                medical_security::keychain::KEYCHAIN_SHARING_BEARER_ACCOUNT,
            );
        }
    }
    match prior_conn {
        Some(prev) => {
            if let Err(e) = persist_connection_metadata(prev) {
                tracing::warn!(error = %e, "pair rollback: failed to restore prior pairing metadata");
            }
        }
        None => {
            if let Ok(path) = paired_connection_path()
                && path.exists()
                && let Err(e) = std::fs::remove_file(&path)
            {
                tracing::warn!(error = %e, "pair rollback: failed to remove pairing metadata");
            }
        }
    }
    crate::state::invalidate_pairing_cache();
}

/// Phase 1: POST the enroll code, trying LAN first and falling back to
/// Tailscale exactly once on a connect-level failure (TCP refused, DNS
/// unresolved, timeout). HTTP-level rejections (4xx/5xx) are NOT retried —
/// those are real server-side responses, not connectivity.
///
/// Returns the host that actually answered (downstream AppConfig autofill
/// must use the reachable address) plus the raw enroll JSON. `http_url`
/// brackets IPv6 literals — without it, an mDNS-discovered IPv6 address
/// makes reqwest emit a generic "Builder error" with no URL context.
async fn pair_handshake(
    http: &reqwest::Client,
    lan: Option<&str>,
    tailscale: Option<&str>,
    pairing_port: u16,
    use_tls: bool,
    body: &serde_json::Value,
) -> AppResult<(String, serde_json::Value)> {
    match (lan, tailscale) {
        (Some(l), ts_opt) => {
            let lan_base = medical_core::types::endpoint_url(l, pairing_port, use_tls);
            tracing::info!(host = %l, port = pairing_port, tls = use_tls, "pair: trying LAN");
            match try_pair_at_base(http, &lan_base, body).await {
                Ok(v) => Ok((l.to_string(), v)),
                Err(PairAttemptError::Connect(_)) => {
                    if let Some(ts) = ts_opt {
                        tracing::info!(
                            host = %ts,
                            port = pairing_port,
                            tls = use_tls,
                            "pair: LAN unreachable, falling back to Tailscale"
                        );
                        let ts_base = medical_core::types::endpoint_url(ts, pairing_port, use_tls);
                        match try_pair_at_base(http, &ts_base, body).await {
                            Ok(v) => Ok((ts.to_string(), v)),
                            Err(PairAttemptError::Connect(e)) => {
                                Err(AppError::Other(e.to_string()))
                            }
                            Err(PairAttemptError::Final(e)) => Err(e),
                        }
                    } else {
                        // No Tailscale fallback available — surface the
                        // LAN connect failure as a normal AppError.
                        Err(AppError::Other(
                            "could not connect to server (LAN unreachable, no Tailscale address)"
                                .into(),
                        ))
                    }
                }
                Err(PairAttemptError::Final(e)) => Err(e),
            }
        }
        (None, Some(ts)) => {
            let ts_base = medical_core::types::endpoint_url(ts, pairing_port, use_tls);
            tracing::info!(host = %ts, port = pairing_port, tls = use_tls, "pair: trying Tailscale");
            match try_pair_at_base(http, &ts_base, body).await {
                Ok(v) => Ok((ts.to_string(), v)),
                Err(PairAttemptError::Connect(e)) => Err(AppError::Other(e.to_string())),
                Err(PairAttemptError::Final(e)) => Err(e),
            }
        }
        (None, None) => Err(AppError::Other("no reachable address provided".into())),
    }
}

/// Extract the bearer token from the enroll response.
fn bearer_from_enroll_response(v: &serde_json::Value) -> AppResult<String> {
    v.get("token")
        .and_then(|t| t.as_str())
        .filter(|t| !t.is_empty())
        .map(str::to_string)
        .ok_or_else(|| AppError::Other("server did not return a token".into()))
}

/// Read the clinical LLM the office server advertised on `/pair/enroll`.
///
/// Uses the server's own wire type, so the two sides cannot drift. An older
/// server's token-only response — or one whose fields don't parse — reads
/// as "nothing advertised" (`serde(default)`), never as a failed pair.
fn server_defaults_from_enroll_response(v: &serde_json::Value) -> ServerDefaults {
    serde_json::from_value(v.clone()).unwrap_or_default()
}

/// Phase 2b: persist the non-secret connection metadata next to the config.
pub(super) fn persist_connection_metadata(conn: &PairedConnection) -> AppResult<()> {
    use std::io::Write;
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let json = serde_json::to_vec(conn)?;
    let path = paired_connection_path()?;
    let temporary = path.with_extension(format!(
        "json.{}.{}.tmp",
        std::process::id(),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    let result = (|| -> AppResult<()> {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&temporary)?;
        file.write_all(&json)?;
        file.sync_all()?;
        // Rename is the commit point: no fallible operation follows it.
        std::fs::rename(&temporary, &path)?;
        Ok(())
    })();
    let _ = std::fs::remove_file(&temporary);
    if result.is_ok() {
        crate::state::invalidate_pairing_cache();
    }
    result
}

/// Phase 3: load the pair-time config, build the office endpoints, and
/// re-point the live Ollama / LM Studio / oMLX providers through the
/// proxies immediately — so the "models visible" success message in
/// ClientPair.svelte is truthful without an app restart. Returns the
/// config (caller needs the current provider/model) and the endpoints
/// (the whisper one feeds the STT switch).
async fn wire_ai_provider_endpoints(
    state: &AppState,
    conn: &PairedConnection,
    token: &str,
) -> AppResult<(
    medical_core::types::settings::AppConfig,
    super::PairedEndpoints,
)> {
    let pair_cfg = crate::commands::load_app_config(&state.db, "pairing").await?;
    let allow_public = pair_cfg.allow_public_endpoint;
    let eps = super::paired_endpoints(conn, Some(token.to_string()));

    {
        let guard = state.ollama_provider.read().await;
        if let Some(ref p) = *guard {
            p.set_endpoint(eps.ollama.clone(), allow_public).await?;
        }
    }
    {
        let guard = state.lmstudio_provider.read().await;
        if let Some(ref p) = *guard {
            p.set_endpoint(eps.lmstudio.clone(), allow_public).await?;
        }
    }
    {
        let guard = state.omlx_provider.read().await;
        if let Some(ref p) = *guard {
            p.set_endpoint(eps.omlx.clone(), allow_public).await?;
        }
    }

    Ok((pair_cfg, eps))
}

/// Phase 4: STT requires more than set_endpoint — if the user was in Local
/// mode at app startup, `state.remote_stt_provider` is None and
/// set_endpoint would be a no-op. Persist `stt_mode = Remote` and rebuild
/// the STT providers so transcription routes through the office server's
/// whisper proxy — otherwise the user hits "Whisper model not found"
/// because the local provider is still the active one.
#[cfg(test)]
async fn switch_stt_to_remote(
    state: &AppState,
    whisper_ep: Option<medical_core::types::RemoteEndpoint>,
) -> AppResult<()> {
    let mutation = std::sync::Arc::new(medical_stt_providers::models::cohere_settings_lock().await);
    state
        .stt_generation
        .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    switch_stt_to_remote_locked(state, whisper_ep, &mutation).await
}

async fn switch_stt_to_remote_locked(
    state: &AppState,
    whisper_ep: Option<medical_core::types::RemoteEndpoint>,
    mutation: &std::sync::Arc<tokio::sync::MutexGuard<'static, ()>>,
) -> AppResult<()> {
    use medical_core::types::settings::SttMode;
    let worker_mutation = std::sync::Arc::clone(mutation);
    let db = std::sync::Arc::clone(&state.db);
    let keys = std::sync::Arc::clone(&state.keys);
    let data_dir = state.data_dir.clone();
    let stt_handles =
        tokio::task::spawn_blocking(move || -> AppResult<crate::state::SttProviderHandles> {
            let _mutation = worker_mutation;
            let conn = db.conn().map_err(|e| AppError::Other(e.to_string()))?;
            let mut cfg = medical_db::settings::SettingsRepo::load_config(&conn)
                .map_err(|e| AppError::Other(e.to_string()))?;
            cfg.migrate();
            let mut changed = false;
            if cfg.stt_mode != SttMode::Remote {
                cfg.stt_mode = SttMode::Remote;
                changed = true;
                tracing::info!("pair: switched stt_mode to Remote");
            }
            if cfg.stt_remote_engine.is_some() {
                // The engine choice belonged to the previously paired server.
                // It is cleared HERE, before the provider is built from this
                // config — the provider pins the engine at build time, so a
                // later reset would leave it requesting a stale engine.
                cfg.stt_remote_engine = None;
                changed = true;
                tracing::info!("pair: cleared the previous server's remote engine choice");
            }
            if changed {
                let tx = medical_db::unchecked_transaction_immediate(&conn)
                    .map_err(|e| AppError::Other(e.to_string()))?;
                medical_db::settings::SettingsRepo::save_config(&tx, &cfg)
                    .map_err(|e| AppError::Other(e.to_string()))?;
                if !cfg.onboarding_completed {
                    medical_db::settings::SettingsRepo::set(&tx, "onboarding_started", "1")
                        .map_err(|e| AppError::Other(e.to_string()))?;
                }
                tx.commit().map_err(|e| AppError::Other(e.to_string()))?;
            }
            Ok(crate::state::init_stt_providers_with_keys(
                &data_dir,
                &cfg,
                Some(keys.as_ref()),
                whisper_ep,
            ))
        })
        .await
        .map_err(crate::commands::join_err)??;

    crate::commands::providers::publish_stt_locked(state, stt_handles, mutation).await;
    Ok(())
}

/// Phase 5a: availability-aware provider selection.
///
/// A fresh client defaults to ai_provider = "lmstudio". If the server
/// doesn't serve that provider, generation would point at a dead endpoint
/// even though the server happily serves Ollama or oMLX — looking exactly
/// like "the client won't connect".
///
/// Advertisement alone is not trusted: the QR encodes the server's static
/// config ports (LM Studio / oMLX may be listed without their proxies
/// bound), and Ollama's proxy port is advertised unconditionally. So the
/// CURRENT provider is always probed through the just-established proxies
/// — if it answers, it is kept (respects an explicit user choice). Only
/// when it doesn't answer (or isn't advertised at all) are the other
/// providers probed, switching to the first that answers — the office
/// server's own provider (`server_default_provider`, advertised on
/// `/pair/enroll`) first, then the static preference. If nothing answers,
/// the current setting stands and pairing still succeeds.
///
/// Returns `(current_answers, chosen_switch)`.
async fn select_served_provider(
    http: &reqwest::Client,
    current: &str,
    ports: &PairPorts,
    winning_host: &str,
    token: &str,
    use_tls: bool,
    server_default_provider: Option<&str>,
) -> (bool, Option<String>) {
    let current_answers = match provider_proxy_port(ports, current) {
        Some(port) => {
            probe_provider_proxy_with_tls(http, winning_host, port, current, token, use_tls).await
        }
        None => false,
    };

    if current_answers {
        tracing::info!(
            provider = %current,
            "pair: current provider answered through the office proxy; keeping it"
        );
        return (true, None);
    }

    for cand in switch_candidates(ports, current, server_default_provider) {
        let Some(proxy_port) = provider_proxy_port(ports, cand) else {
            continue;
        };
        if !probe_provider_proxy_with_tls(http, winning_host, proxy_port, cand, token, use_tls)
            .await
        {
            tracing::info!(
                provider = cand,
                "pair: provider proxy not answering; skipping"
            );
            continue;
        }
        return (false, Some(cand.to_string()));
    }
    tracing::info!("pair: no advertised provider proxy answered; keeping current provider setting");
    (false, None)
}

/// Phase 5b: best-effort model validation for whichever provider
/// generation will use after this pair — switched OR kept. A kept provider
/// can carry a stale model name (e.g. a placeholder saved by an older
/// build whose model fetch failed, or another server's model); sending it
/// to the server 404s every generation. A saved OCR / speech model is
/// offered but cannot generate notes. Returns the replacement model when
/// the saved one isn't an offered general-chat model (see
/// [`refreshed_model`]), preferring the clinical LLM the office server
/// advertised on `/pair/enroll` (`server_default_model`).
#[allow(clippy::too_many_arguments)]
async fn refresh_model_choice(
    state: &AppState,
    effective_provider: Option<&str>,
    saved_model: &str,
    saved_ocr_model: Option<&str>,
    saved_translation_model: Option<&str>,
    server_default_model: Option<&str>,
    server_default_ocr_model: Option<&str>,
    server_default_translation_model: Option<&str>,
) -> (Option<String>, Option<String>, Option<Option<String>>) {
    let Some(provider_id) = effective_provider else {
        return (None, None, None);
    };
    let arc = {
        let registry = state.ai_providers.lock().await;
        registry.get_arc(provider_id)
    };
    let Some(provider) = arc else {
        return (None, None, None);
    };
    match provider.available_models().await {
        Ok(models) => {
            let ids: Vec<String> = models.into_iter().map(|m| m.id).collect();
            let chosen_model = refreshed_model(saved_model, &ids, server_default_model);
            let chosen_ocr = refreshed_ocr_model(saved_ocr_model, &ids, server_default_ocr_model);
            let chosen_translation = refreshed_translation_model(
                saved_translation_model,
                &ids,
                server_default_translation_model,
            );
            (chosen_model, chosen_ocr, chosen_translation)
        }
        // The error carries the provider name and endpoint URL (no model
        // content) — worth a trace, since it means the model refresh was
        // skipped and a stale name survives.
        Err(e) => {
            tracing::warn!(
                provider = %provider_id,
                error = %e,
                "pair: model list unavailable; kept the saved model"
            );
            (None, None, None)
        }
    }
}

/// Phase 6: mirror the bearer into the per-service keychain slots and
/// persist the AppConfig host/port fields (plus the availability-selected
/// provider/model). The rest of the app — Settings UI, pre-flight,
/// endpointHealth polling — reads from those slots and fields, so paired
/// clients don't need to manually fill in Settings → Audio / Models.
/// Finally flips the live registry's active provider so generation uses
/// the served provider immediately (no reinit needed).
#[allow(clippy::too_many_arguments)]
async fn persist_pair_settings(
    state: &AppState,
    mutation: &std::sync::Arc<tokio::sync::MutexGuard<'static, ()>>,
    winning_host: &str,
    ports: &PairPorts,
    token: &str,
    chosen_provider: Option<&str>,
    chosen_model: Option<&str>,
    chosen_ocr_model: Option<&str>,
    chosen_translation_model: Option<Option<String>>,
) -> AppResult<()> {
    use super::settings_helpers::apply_paired_settings;

    // The in-memory RemoteEndpoint still carries BOTH LAN and Tailscale and
    // probes both at call time; but the static AppConfig field has to be a
    // single address the client can actually reach. Using `winning_host`
    // ensures a remote-paired client doesn't get the server's unreachable
    // LAN IP written into Settings (which would poison pre-flight checks
    // and health polling that read AppConfig host fields directly).
    // Wrapped in spawn_blocking so both the per-service KeyStorage writes and
    // the SQLite read-modify-write never block the async runtime worker.
    let db = std::sync::Arc::clone(&state.db);
    let keys = std::sync::Arc::clone(&state.keys);
    let token_for_keys = token.to_string();
    let host_for_db = winning_host.to_string();
    let ports_for_db = ports.clone();
    let provider_for_db = chosen_provider.map(str::to_string);
    let model_for_db = chosen_model.map(str::to_string);
    let ocr_model_for_db = chosen_ocr_model.map(str::to_string);
    let translation_model_for_db = chosen_translation_model;
    let worker_mutation = std::sync::Arc::clone(mutation);
    tokio::task::spawn_blocking(move || -> AppResult<()> {
        let _mutation = worker_mutation;
        for slot in &[
            "stt_remote_api_key",
            "ollama_api_key",
            "lmstudio_api_key",
            "omlx_api_key",
        ] {
            keys.store_key(slot, &token_for_keys)
                .map_err(|e| AppError::Other(format!("autofill: store {slot}: {e}")))?;
        }
        let conn = db.conn().map_err(|e| AppError::Other(e.to_string()))?;
        let mut cfg = medical_db::settings::SettingsRepo::load_config(&conn)
            .map_err(|e| AppError::Other(e.to_string()))?;
        cfg.migrate();
        apply_paired_settings(&mut cfg, &host_for_db, &ports_for_db);
        if let Some(p) = provider_for_db {
            tracing::info!(
                from = %cfg.ai_provider, to = %p,
                "pair: current provider not served by server; switching"
            );
            cfg.ai_provider = p;
        }
        // Written independently of a provider switch: a kept provider can
        // still need its stale/placeholder/specialized model corrected.
        if let Some(m) = model_for_db {
            tracing::info!(
                from = %cfg.ai_model, to = %m,
                "pair: saved model is not an offered general-chat model; replacing"
            );
            cfg.ai_model = m;
        }
        if let Some(ocr) = ocr_model_for_db {
            tracing::info!(
                model = %ocr,
                "pair: adopting office server's configured OCR model"
            );
            cfg.ocr_model = Some(ocr);
        }
        if let Some(tr_patch) = translation_model_for_db {
            match tr_patch {
                Some(tr) => {
                    tracing::info!(
                        model = %tr,
                        "pair: adopting office server's configured translation model"
                    );
                    cfg.translation_model = Some(tr);
                }
                None => {
                    tracing::info!(
                        "pair: clearing stale translation model override not offered by server"
                    );
                    cfg.translation_model = None;
                }
            }
        }
        let tx = medical_db::unchecked_transaction_immediate(&conn)
            .map_err(|e| AppError::Other(e.to_string()))?;
        medical_db::settings::SettingsRepo::save_config(&tx, &cfg)
            .map_err(|e| AppError::Other(e.to_string()))?;
        if !cfg.onboarding_completed {
            medical_db::settings::SettingsRepo::set(&tx, "onboarding_started", "1")
                .map_err(|e| AppError::Other(e.to_string()))?;
        }
        tx.commit().map_err(|e| AppError::Other(e.to_string()))?;
        Ok(())
    })
    .await
    .map_err(crate::commands::join_err)??;

    if let Some(p) = chosen_provider {
        let mut registry = state.ai_providers.lock().await;
        if registry.set_active(p) {
            tracing::info!(provider = %p, "pair: active provider switched to served provider");
        }
    }

    tracing::info!(
        host = %winning_host,
        whisper_port = ports.whisper,
        ollama_port = ports.ollama,
        lmstudio_port = ?ports.lmstudio,
        omlx_port = ?ports.omlx,
        "pair: populated per-service api_keys and AppConfig host/ports"
    );
    Ok(())
}

/// Provider ids the office server can serve, derived from the pairing
/// ports. Ollama's proxy port is a required field (always advertised); the
/// LM Studio / oMLX ports appear only when those upstreams are actually
/// ready (readiness-gated advertisement), so their presence is a real
/// availability signal. Order is the switch preference when the client's
/// current provider isn't served: Ollama first (the office wizard installs
/// it persistently), then LM Studio, then oMLX.
fn served_providers(ports: &PairPorts) -> Vec<&'static str> {
    let mut v = vec!["ollama"];
    if ports.lmstudio.is_some() {
        v.push("lmstudio");
    }
    if ports.omlx.is_some() {
        v.push("omlx");
    }
    v
}

/// Write the sharing bearer to the OS keychain slot that
/// `state::load_sharing_bearer` reads at startup and re-init.
///
/// Routed through the security crate's string-secret provider seam: in
/// tests the write lands in the installed mock (or fails fast via the
/// sentinel if a test forgot one), never in the developer's real keychain.
fn store_sharing_bearer(token: &str) -> AppResult<()> {
    medical_security::keychain::set_string_secret(
        medical_security::keychain::KEYCHAIN_SHARING_BEARER_ACCOUNT,
        token,
    )
    .map_err(|e| AppError::Other(format!("keychain write: {e}")))?;
    crate::state::invalidate_pairing_cache();
    Ok(())
}

/// The advertised proxy port for a provider id, or `None` when the server
/// doesn't serve it.
fn provider_proxy_port(ports: &PairPorts, provider: &str) -> Option<u16> {
    match provider {
        "ollama" => Some(ports.ollama),
        "lmstudio" => ports.lmstudio,
        "omlx" => ports.omlx,
        _ => None,
    }
}

/// Build the probe URL for one of the server's provider auth-proxies.
/// Goes through [`medical_core::types::http_url`] so IPv6 literals get
/// bracketed — a raw `http://{host}:{port}` format makes reqwest fail URL
/// parsing with an opaque "Builder error" (the same trap the pair handshake
/// above documents).
fn provider_probe_url_with_tls(host: &str, port: u16, provider: &str, use_tls: bool) -> String {
    let path = if provider == "ollama" {
        "/api/tags"
    } else {
        "/v1/models"
    };
    format!(
        "{}{path}",
        medical_core::types::endpoint_url(host, port, use_tls)
    )
}

#[cfg(test)]
fn provider_probe_url(host: &str, port: u16, provider: &str) -> String {
    provider_probe_url_with_tls(host, port, provider, false)
}

/// Probe one of the server's provider auth-proxies with the freshly issued
/// token. `true` iff it answered 2xx — i.e. the provider is actually served
/// and reachable through the exact path generation will use. Probes hit the
/// user-configured office server only (the host that just answered the pair
/// handshake) and carry no PHI.
#[cfg(test)]
async fn probe_provider_proxy(
    http: &reqwest::Client,
    host: &str,
    port: u16,
    provider: &str,
    token: &str,
) -> bool {
    probe_provider_proxy_with_tls(http, host, port, provider, token, false).await
}

async fn probe_provider_proxy_with_tls(
    http: &reqwest::Client,
    host: &str,
    port: u16,
    provider: &str,
    token: &str,
    use_tls: bool,
) -> bool {
    let url = provider_probe_url_with_tls(host, port, provider, use_tls);
    match http
        .get(&url)
        .timeout(std::time::Duration::from_secs(3))
        .bearer_auth(token)
        .send()
        .await
    {
        Ok(resp) => resp.status().is_success(),
        Err(_) => false,
    }
}

/// Decide whether the pair flow must replace the saved `ai_model` for the
/// provider generation will use after pairing (switched OR kept). The saved
/// model is kept only when the provider offers it AND it is a general-chat
/// model; otherwise a replacement is returned, in this order of preference:
///
/// 1. the office server's advertised clinical LLM (`server_default`), when
///    this provider offers it and it is a general-chat model;
/// 2. the first offered general-chat model — never the alphabetically-first
///    id, which on a server hosting an OCR model is the OCR model;
/// 3. the first offered id, when EVERY offered model is specialized (the
///    client must not keep a name the server doesn't have; Settings warns).
///
/// `None` means "keep the saved model".
///
/// The list comes straight from the server (`available_models` errors rather
/// than synthesizing ids and already drops models the server types as
/// non-chat), so any name it contains is real — including a model that
/// happens to be called "llama3" or "default". Only
/// [`is_specialized_model`] narrows it: a specialized id cannot be an
/// explicit choice for note generation.
fn refreshed_model(
    saved: &str,
    offered: &[String],
    server_default: Option<&str>,
) -> Option<String> {
    let is_offered_chat_model =
        |id: &str| offered.iter().any(|o| o == id) && !is_specialized_model(id);
    if is_offered_chat_model(saved) {
        return None; // an explicitly chosen, offered general-chat model — respect it
    }
    server_default
        .filter(|d| is_offered_chat_model(d))
        .or_else(|| {
            offered
                .iter()
                .find(|id| !is_specialized_model(id))
                .map(String::as_str)
        })
        .or_else(|| offered.first().map(String::as_str))
        .map(str::to_string)
}

/// Auto-adopt `server_default_ocr` during pairing when:
/// 1. the office server explicitly configured `default_ocr_model` (non-empty),
/// 2. the chosen provider actually offers that model, and
/// 3. the client's current `ocr_model` is unset or stale (not offered by this provider).
///
/// Returns `None` when the client's current `ocr_model` should be left untouched.
fn refreshed_ocr_model(
    saved_ocr_model: Option<&str>,
    offered: &[String],
    server_default_ocr: Option<&str>,
) -> Option<String> {
    let server_ocr = server_default_ocr
        .map(str::trim)
        .filter(|s| !s.is_empty())?;
    if !offered.iter().any(|id| id == server_ocr) {
        return None;
    }
    let saved_is_offered = saved_ocr_model
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .is_some_and(|saved| offered.iter().any(|id| id == saved));
    if saved_is_offered {
        return None;
    }
    Some(server_ocr.to_string())
}

/// Auto-adopt `server_default_translation` (or clear a stale override) during
/// pairing:
/// - If the client's current `translation_model` is non-empty, offered by the
///   chosen provider, and not a specialized (OCR/embedding/speech) model, keep
///   it (`None`).
/// - Otherwise, if the office server configured a `default_translation_model`
///   that is offered and non-specialized, adopt it (`Some(Some(model))`).
/// - Otherwise, if the client had a stale/unoffered override set, clear it
///   (`Some(None)`) so Translate falls back cleanly to `ai_model`.
fn refreshed_translation_model(
    saved_translation_model: Option<&str>,
    offered: &[String],
    server_default_translation: Option<&str>,
) -> Option<Option<String>> {
    use medical_core::types::ai::is_specialized_model;

    let is_offered_chat = |id: &str| offered.iter().any(|o| o == id) && !is_specialized_model(id);
    let saved_trimmed = saved_translation_model
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if saved_trimmed.is_some_and(is_offered_chat) {
        return None;
    }
    if let Some(server_tr) = server_default_translation
        .map(str::trim)
        .filter(|s| !s.is_empty())
        && is_offered_chat(server_tr)
    {
        return Some(Some(server_tr.to_string()));
    }
    if saved_trimmed.is_some() {
        return Some(None);
    }
    None
}

/// Providers to probe when the client's current one doesn't answer, in probe
/// order. The office server's own provider — the operator's informed
/// choice — goes first; the rest keep the static [`served_providers`]
/// preference (Ollama → LM Studio → oMLX). A `preferred` value that is the
/// current provider (already probed) or that the server doesn't serve is
/// ignored. Stable sort: non-preferred candidates keep their order.
fn switch_candidates(
    ports: &PairPorts,
    current: &str,
    preferred: Option<&str>,
) -> Vec<&'static str> {
    let mut candidates: Vec<&'static str> = served_providers(ports)
        .into_iter()
        .filter(|c| *c != current)
        .collect();
    candidates.sort_by_key(|c| Some(*c) != preferred);
    candidates
}

/// Returns the saved paired-connection metadata, or `None` if not paired.
#[tauri::command]
pub async fn paired_endpoint(state: State<'_, AppState>) -> AppResult<Option<PairedConnection>> {
    Ok(state.pairing_cache.load_paired_connection().await)
}

/// Poll the paired server's authenticated live ports. A transient outage or an
/// older server leaves the saved pairing unchanged. Network work never holds
/// the pair/unpair mutation lock; the snapshot is rechecked before publication.
#[tauri::command]
pub async fn refresh_paired_ports(app: tauri::AppHandle) -> AppResult<bool> {
    // Complete publication independently of IPC cancellation; blocking writers
    // additionally own the mutation guard so inner/test cancellation is safe.
    tokio::spawn(async move {
        use tauri::Manager;
        let state = app.state::<AppState>();
        refresh_paired_ports_inner(&state).await
    })
    .await
    .map_err(crate::commands::join_err)?
}

pub(crate) async fn refresh_paired_ports_inner(state: &AppState) -> AppResult<bool> {
    refresh_paired_ports_impl(
        state,
        #[cfg(test)]
        None,
        #[cfg(test)]
        None,
    )
    .await
}

// Only endpoint ownership is retained; no credentials are cached here. The weak
// database identity prevents a dropped/replaced AppState inheriting recovery.
// Access and publication are serialized by cohere_settings_lock.
#[derive(Clone)]
struct PendingPortRefresh {
    database: std::sync::Weak<medical_db::Database>,
    original: PairedConnection,
    // The actual prior save and the proposed save are both possible until
    // metadata and live publication complete (including failed compensation).
    targets: [Vec<(String, u16)>; 4],
    bindings: [(String, u16); 4],
    owned: [bool; 4],
}

static PENDING_PORT_REFRESHES: std::sync::Mutex<Vec<PendingPortRefresh>> =
    std::sync::Mutex::new(Vec::new());

fn pending_port_refreshes() -> AppResult<std::sync::MutexGuard<'static, Vec<PendingPortRefresh>>> {
    PENDING_PORT_REFRESHES
        .lock()
        .map_err(|_| AppError::Config("Cannot access paired port recovery".into()))
}

fn clear_pending_port_refresh(database: &std::sync::Arc<medical_db::Database>) -> AppResult<()> {
    pending_port_refreshes()?.retain(|pending| {
        pending
            .database
            .upgrade()
            .is_some_and(|db| !std::sync::Arc::ptr_eq(&db, database))
    });
    Ok(())
}

const SERVICE_KEYS: [&str; 4] = [
    "stt_remote_api_key",
    "ollama_api_key",
    "lmstudio_api_key",
    "omlx_api_key",
];

fn service_mask(changed: &super::settings_helpers::RefreshedServices) -> [bool; 4] {
    [changed.stt, changed.ollama, changed.lmstudio, changed.omlx]
}

fn service_bindings(config: &medical_core::types::settings::AppConfig) -> [(String, u16); 4] {
    [
        (config.stt_remote_host.clone(), config.stt_remote_port),
        (config.ollama_host.clone(), config.ollama_port),
        (config.lmstudio_host.clone(), config.lmstudio_port),
        (config.omlx_host.clone(), config.omlx_port),
    ]
}

fn recovering_services(
    config: &medical_core::types::settings::AppConfig,
    pending: Option<&PendingPortRefresh>,
) -> [bool; 4] {
    let bindings = service_bindings(config);
    std::array::from_fn(|index| {
        pending.is_some_and(|pending| {
            pending.owned[index]
                && (index != 0 || config.stt_mode == medical_core::types::settings::SttMode::Remote)
                && (bindings[index] == pending.bindings[index]
                    || pending.targets[index].contains(&bindings[index]))
        })
    })
}

/// Project every recognized saved state to the prior paired baseline. Credential
/// ownership is checked separately before this projection can be committed.
fn recovery_baseline(
    config: &medical_core::types::settings::AppConfig,
    pending: Option<&PendingPortRefresh>,
    owns_key: impl Fn(&str) -> bool,
) -> medical_core::types::settings::AppConfig {
    let mut baseline = config.clone();
    let recovering = recovering_services(config, pending);
    if let Some(pending) = pending {
        for (index, (host, port)) in [
            (&mut baseline.stt_remote_host, &mut baseline.stt_remote_port),
            (&mut baseline.ollama_host, &mut baseline.ollama_port),
            (&mut baseline.lmstudio_host, &mut baseline.lmstudio_port),
            (&mut baseline.omlx_host, &mut baseline.omlx_port),
        ]
        .into_iter()
        .enumerate()
        {
            if recovering[index] && owns_key(SERVICE_KEYS[index]) {
                *host = pending.bindings[index].0.clone();
                *port = pending.bindings[index].1;
            }
        }
    }
    baseline
}

#[cfg(test)]
type MetadataWriter = std::sync::Arc<
    dyn Fn(&PairedConnection, &medical_db::Connection) -> AppResult<()> + Send + Sync,
>;

async fn refresh_paired_ports_impl(
    state: &AppState,
    #[cfg(test)] before_write: Option<std::sync::Arc<dyn Fn() + Send + Sync>>,
    #[cfg(test)] metadata_writer: Option<MetadataWriter>,
) -> AppResult<bool> {
    let (original, token, config) = {
        // Pair metadata and the dedicated bearer form one identity snapshot.
        // Pair/unpair cannot rotate just one half while it is being read.
        let _snapshot = medical_stt_providers::models::cohere_settings_lock().await;
        if state.sharing.read().await.is_some() {
            return Ok(false);
        }
        let Some(original) = state.pairing_cache.load_paired_connection().await else {
            return Ok(false);
        };
        let Some(token) = state.pairing_cache.load_sharing_bearer().await else {
            return Ok(false);
        };
        let config = crate::commands::load_app_config(&state.db, "refresh paired ports").await?;
        (original, token, config)
    };
    let use_tls = original.tls_fingerprint.is_some();
    let client = if let Some(fp) = original.tls_fingerprint.as_deref() {
        medical_core::tls_pin::build_pinned_reqwest_client(
            fp,
            Some(std::time::Duration::from_secs(3)),
        )
        .map_err(|_| AppError::Other("Cannot build pinned sharing client".into()))?
    } else {
        reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(std::time::Duration::from_secs(3))
            .build()
            .map_err(|_| AppError::Other("Cannot build sharing client".into()))?
    };
    let mut discovered = None;
    for host in [original.lan.as_deref(), original.tailscale.as_deref()]
        .into_iter()
        .flatten()
    {
        medical_core::endpoint_policy::validate_local_endpoint(host, config.allow_public_endpoint)
            .map_err(|e| AppError::invalid_endpoint_for(e, "sharing host"))?;
        let url = format!(
            "{}/ports",
            medical_core::types::endpoint_url(host, original.ports.pairing, use_tls)
        );
        if let Ok(response) = client.get(url).bearer_auth(&token).send().await
            && response.status().is_success()
            && let Ok(ports) = response.json::<medical_sharing::mdns::ServerPorts>().await
        {
            discovered = Some((host.to_owned(), ports));
            break;
        }
    }
    let Some((host, ports)) = discovered else {
        return Ok(false);
    };
    if [
        ports.ollama,
        ports.whisper,
        ports.pairing,
        ports.lmstudio,
        ports.omlx,
        ports.vocab,
    ]
    .contains(&Some(0))
    {
        return Ok(false);
    }
    let mut next = original.clone();
    // Missing ports mean temporarily unready, never reset a paired endpoint to localhost.
    if let Some(p) = ports.ollama {
        next.ports.ollama = p;
    }
    if let Some(p) = ports.whisper {
        next.ports.whisper = p;
    }
    if let Some(p) = ports.pairing {
        next.ports.pairing = p;
    }
    next.ports.lmstudio = ports.lmstudio.or(next.ports.lmstudio);
    next.ports.omlx = ports.omlx.or(next.ports.omlx);
    next.ports.vocab = ports.vocab.or(next.ports.vocab);
    let mutation = std::sync::Arc::new(medical_stt_providers::models::cohere_settings_lock().await);
    if state.sharing.read().await.is_some() {
        return Ok(false);
    }
    let current = state.pairing_cache.load_paired_connection().await;
    if current.as_ref() != Some(&original)
        || state.pairing_cache.load_sharing_bearer().await.as_deref() != Some(token.as_str())
    {
        return Ok(false);
    }
    let pending = pending_port_refreshes()?
        .iter()
        .find(|pending| {
            pending.original == original
                && pending
                    .database
                    .upgrade()
                    .is_some_and(|owner| std::sync::Arc::ptr_eq(&owner, &state.db))
        })
        .cloned();
    if next.ports == original.ports && pending.is_none() {
        return Ok(false);
    }
    let db = state.db.clone();
    let keys = state.keys.clone();
    let generation = state.stt_generation.clone();
    let ai_generation = state.ai_generation.clone();
    let worker_mutation = mutation.clone();
    let worker_next = next.clone();
    let worker_token = token.clone();
    let data_dir = state.data_dir.clone();
    let (changed, mut ai, stt) = tokio::task::spawn_blocking(move || -> AppResult<_> {
        // The worker owns the boundary even if the IPC/refresh future is aborted.
        let _mutation = worker_mutation;
        #[cfg(test)]
        if let Some(hook) = before_write {
            hook();
        }
        let conn = db.conn()?;
        let mut config = medical_db::settings::SettingsRepo::load_config(&conn)?;
        config.migrate();
        medical_core::endpoint_policy::validate_local_endpoint(&host, config.allow_public_endpoint)
            .map_err(|_| AppError::Config("Paired destination no longer permitted".into()))?;
        let prior = config.clone();
        let recovering = recovering_services(&config, pending.as_ref());
        // First identify candidate services without changing the saved config.
        // A failed credential read is not a confirmed custom override: abort
        // before fencing generations or committing either store, so polling retries.
        let mut candidates = recovery_baseline(&config, pending.as_ref(), |_| true);
        let eligible = super::settings_helpers::refresh_paired_settings(
            &mut candidates,
            &original,
            &worker_next.ports,
            &host,
            |_| true,
        );
        let mut owned_keys = [false; 4];
        let mut service_credentials: [Option<String>; 4] = Default::default();
        for (index, eligible) in service_mask(&eligible).into_iter().enumerate() {
            if eligible || recovering[index] {
                let value = keys.get_key(SERVICE_KEYS[index]).map_err(|_| {
                    AppError::Config("Cannot establish paired credential ownership".into())
                })?;
                owned_keys[index] = value.as_deref().is_none_or(|value| value == worker_token);
                service_credentials[index] = value;
            }
        }
        let owns_key = |slot: &str| {
            SERVICE_KEYS
                .iter()
                .position(|key| *key == slot)
                .is_some_and(|index| owned_keys[index])
        };
        config = recovery_baseline(&config, pending.as_ref(), owns_key);
        let baseline = config.clone();
        let mut changed = super::settings_helpers::refresh_paired_settings(
            &mut config,
            &original,
            &worker_next.ports,
            &host,
            owns_key,
        );
        // Recovery is independent of port-change eligibility: even a return
        // to P needs a fenced save and live publication for still-owned services.
        for (index, (changed, endpoint_host, port, advertised)) in [
            (
                &mut changed.stt,
                &mut config.stt_remote_host,
                &mut config.stt_remote_port,
                Some(worker_next.ports.whisper),
            ),
            (
                &mut changed.ollama,
                &mut config.ollama_host,
                &mut config.ollama_port,
                Some(worker_next.ports.ollama),
            ),
            (
                &mut changed.lmstudio,
                &mut config.lmstudio_host,
                &mut config.lmstudio_port,
                worker_next.ports.lmstudio,
            ),
            (
                &mut changed.omlx,
                &mut config.omlx_host,
                &mut config.omlx_port,
                worker_next.ports.omlx,
            ),
        ]
        .into_iter()
        .enumerate()
        {
            if recovering[index] && owned_keys[index] {
                let advertised = advertised.ok_or_else(|| {
                    AppError::Config("Paired service recovery awaits an advertised port".into())
                })?;
                *changed = true;
                *endpoint_host = host.clone();
                *port = advertised;
            }
        }
        let eps = super::paired_endpoints(&worker_next, Some(worker_token.clone()));
        for (owned, endpoint) in [
            (changed.stt, &eps.whisper),
            (changed.ollama, &eps.ollama),
            (changed.lmstudio, &eps.lmstudio),
            (changed.omlx, &eps.omlx),
        ] {
            if owned && let Some(endpoint) = endpoint {
                medical_core::endpoint_policy::validate_endpoint_pair(
                    endpoint.lan.as_deref(),
                    endpoint.tailscale.as_deref(),
                    config.allow_public_endpoint,
                )
                .map_err(|_| AppError::Config("Paired endpoint preparation failed".into()))?;
            }
        }
        // Build complete replacement bindings before metadata is consumed.
        // Publication below only swaps prepared Arcs and cannot fail validation.
        let ai = if changed.ollama || changed.lmstudio || changed.omlx {
            let prepared = crate::state::init_ai_providers(
                &config,
                Some(&keys),
                eps.ollama,
                eps.lmstudio,
                eps.omlx,
            );
            if (changed.ollama && prepared.ollama.is_none())
                || (changed.lmstudio && prepared.lmstudio.is_none())
                || (changed.omlx && prepared.omlx.is_none())
            {
                return Err(AppError::Config(
                    "Paired AI binding preparation failed".into(),
                ));
            }
            Some(prepared)
        } else {
            None
        };
        let stt = if changed.stt {
            let prepared = crate::state::init_stt_providers_with_keys(
                &data_dir,
                &config,
                Some(keys.as_ref()),
                eps.whisper,
            );
            if prepared.remote.is_none() {
                return Err(AppError::Config(
                    "Paired STT binding preparation failed".into(),
                ));
            }
            Some(prepared)
        } else {
            None
        };
        // Readback established the actual saved prior state. Retain it AND
        // the proposed state before any write, so failed R saves or successful
        // compensation to Q cannot erase Q ownership. At most two targets per
        // service are necessary: compensation can only restore this actual prior.
        let prior_bindings = service_bindings(&prior);
        let proposed_bindings = service_bindings(&config);
        let record = PendingPortRefresh {
            database: std::sync::Arc::downgrade(&db),
            original: original.clone(),
            targets: std::array::from_fn(|index| {
                vec![
                    prior_bindings[index].clone(),
                    proposed_bindings[index].clone(),
                ]
            }),
            bindings: service_bindings(&baseline),
            owned: service_mask(&changed),
        };
        {
            let mut records = pending_port_refreshes()?;
            if let Some(existing) = records.iter_mut().find(|record| {
                record
                    .database
                    .upgrade()
                    .is_some_and(|owner| std::sync::Arc::ptr_eq(&owner, &db))
            }) {
                *existing = record;
            } else {
                records.retain(|record| record.database.strong_count() > 0);
                records.push(record);
            }
        }
        // Fence snapshots before ANY externally visible STT-input write,
        // including credentials; failures must not make an old snapshot valid.
        if changed.stt {
            generation.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
        if changed.ollama || changed.lmstudio || changed.omlx {
            ai_generation.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
        let mut prior_keys = Vec::new();
        let restore_keys = |prior_keys: &Vec<(&str, Option<String>)>| -> bool {
            prior_keys.iter().fold(true, |success, (slot, value)| {
                let restored = match value {
                    Some(value) => keys.store_key(slot, value).is_ok(),
                    None => keys.remove_key(slot).is_ok(),
                };
                restored && success
            })
        };
        for (index, owned) in service_mask(&changed).into_iter().enumerate() {
            if owned {
                let slot = SERVICE_KEYS[index];
                let value = service_credentials[index].clone();
                if value.as_deref() != Some(worker_token.as_str()) {
                    prior_keys.push((slot, value));
                    if keys.store_key(slot, &worker_token).is_err() {
                        if !restore_keys(&prior_keys) {
                            tracing::error!("Paired credential rollback failed");
                            return Err(AppError::Config(
                                "Paired credential rollback failed".into(),
                            ));
                        }
                        return Err(AppError::Config(
                            "Cannot update paired service credential".into(),
                        ));
                    }
                }
            }
        }
        if medical_db::settings::SettingsRepo::save_config(&conn, &config).is_err() {
            if !restore_keys(&prior_keys) {
                tracing::error!("Paired credential rollback failed");
                return Err(AppError::Config("Paired credential rollback failed".into()));
            }
            return Err(AppError::Config(
                "Cannot save refreshed paired settings".into(),
            ));
        }
        #[cfg(test)]
        let persisted = match metadata_writer {
            Some(writer) => writer(&worker_next, &conn),
            None => persist_connection_metadata(&worker_next),
        };
        #[cfg(not(test))]
        let persisted = persist_connection_metadata(&worker_next);
        if persisted.is_err() {
            let restored = medical_db::settings::SettingsRepo::save_config(&conn, &prior).is_ok();
            let keys_restored = restore_keys(&prior_keys);
            if !restored || !keys_restored {
                tracing::error!("Paired port refresh rollback failed");
                return Err(AppError::Config(
                    "Paired port refresh rollback failed; settings and pairing need recovery"
                        .into(),
                ));
            }
            return Err(AppError::Config(
                "Pairing metadata update failed; previous settings restored".into(),
            ));
        }
        Ok((changed, ai, stt))
    })
    .await
    .map_err(crate::commands::join_err)??;
    state.pairing_cache.invalidate();
    if let Some(prepared) = ai.as_mut() {
        let mut registry = state.ai_providers.lock().await;
        let mut ollama = state.ollama_provider.write().await;
        let mut lmstudio = state.lmstudio_provider.write().await;
        let mut omlx = state.omlx_provider.write().await;
        if changed.ollama
            && let Some(provider) = prepared.ollama.take()
        {
            registry.register(provider.clone());
            *ollama = Some(provider);
        }
        if changed.lmstudio
            && let Some(provider) = prepared.lmstudio.take()
        {
            registry.register(provider.clone());
            *lmstudio = Some(provider);
        }
        if changed.omlx
            && let Some(provider) = prepared.omlx.take()
        {
            registry.register(provider.clone());
            *omlx = Some(provider);
        }
    }
    if let Some(prepared) = stt {
        crate::commands::providers::publish_stt_locked(state, prepared, &mutation).await;
    }
    clear_pending_port_refresh(&state.db)?;
    drop(mutation);
    Ok(true)
}

/// Remove the keychain entry and the on-disk metadata. Idempotent.
/// Also clears the per-service keychain slots and resets AppConfig fields
/// the pair flow populated (Phase 3).
#[tauri::command]
pub async fn unpair(state: State<'_, AppState>) -> AppResult<()> {
    unpair_inner(&state).await
}

/// Testable core of [`unpair`]: takes `&AppState` directly (same shape as
/// `pair_with_server_inner`) so command tests can drive the full unpair
/// flow — including the keychain delete, which routes through the
/// string-secret provider seam and lands in the installed mock, never
/// the real OS keychain.
pub(crate) async fn unpair_inner(state: &AppState) -> AppResult<()> {
    let mutation = std::sync::Arc::new(medical_stt_providers::models::cohere_settings_lock().await);
    clear_pending_port_refresh(&state.db)?;
    // Immediately cancel all live office-server SSE subscribers so none stay
    // parked on server keep-alives after unpair.
    let _ = crate::commands::swap_sse_cancel_token(&state.content_sse_cancel, "content SSE", None);
    let _ =
        crate::commands::swap_sse_cancel_token(&state.condition_sse_cancel, "condition SSE", None);
    let _ = crate::commands::swap_sse_cancel_token(&state.dict_sse_cancel, "dict SSE", None);
    state
        .stt_generation
        .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    state
        .ai_generation
        .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    // Fail closed BEFORE any keychain, metadata or database work. On cleanup
    // failure, later transcriptions or AI calls must find no provider rather
    // than an old paired endpoint/bearer.
    *state.stt_providers.lock().await = None;
    *state.remote_stt_provider.write().await = None;
    *state.local_stt_provider.write().await = None;
    {
        let mut registry = state.ai_providers.lock().await;
        let mut ollama = state.ollama_provider.write().await;
        let mut lmstudio = state.lmstudio_provider.write().await;
        let mut omlx = state.omlx_provider.write().await;
        *registry = medical_ai_providers::ProviderRegistry::new();
        *ollama = None;
        *lmstudio = None;
        *omlx = None;
    }
    // Offload keychain delete, metadata file removal, per-service KeyStorage
    // cleanup, AppConfig reset, and replacement provider construction onto the
    // blocking pool under the held mutation guard so no Tokio async worker
    // blocks on OS Keychain or disk I/O.
    let (stt_handles, ai_handles) = {
        use super::settings_helpers::reset_paired_settings;

        let db = std::sync::Arc::clone(&state.db);
        let keys = std::sync::Arc::clone(&state.keys);
        let pairing_cache = std::sync::Arc::clone(&state.pairing_cache);
        let data_dir = state.data_dir.clone();
        let worker_mutation = std::sync::Arc::clone(&mutation);

        tokio::task::spawn_blocking(
            move || -> AppResult<(crate::state::SttProviderHandles, crate::state::AiProviderHandles)> {
                let _mutation = worker_mutation;
                // Remove the sharing-bearer keychain entry. Error semantics are
                // unchanged from the previous implementation: every keychain error
                // (including NoEntry) is ignored — unpair stays best-effort and
                // idempotent at this step. Routed through the string-secret provider
                // seam so a test can never mutate the real OS keychain: without an
                // installed mock the sentinel PANICS before any OS call (a panic is
                // not an Err, so ignoring errors does not weaken the isolation).
                let _ = medical_security::keychain::delete_string_secret(
                    medical_security::keychain::KEYCHAIN_SHARING_BEARER_ACCOUNT,
                );
                // Immediately scrub any cached pairing metadata and zeroize the
                // cached bearer token in RAM — even if removing the file fails.
                pairing_cache.invalidate();

                // Remove the metadata file (ignore not-found).
                let path = paired_connection_path()?;
                if path.exists() {
                    std::fs::remove_file(&path)?;
                }
                pairing_cache.invalidate();

                // ── Phase 3: clear per-service keychain slots and reset AppConfig ──
                for slot in &[
                    "stt_remote_api_key",
                    "ollama_api_key",
                    "lmstudio_api_key",
                    "omlx_api_key",
                ] {
                    // Idempotent — ignore "not found" errors per the existing pattern.
                    let _ = keys.remove_key(slot);
                }

                let conn = db.conn().map_err(|e| AppError::Other(e.to_string()))?;
                let mut cfg = medical_db::settings::SettingsRepo::load_config(&conn)
                    .map_err(|e| AppError::Other(e.to_string()))?;
                cfg.migrate();
                reset_paired_settings(&mut cfg);
                // No paired server: send no engine header to whatever the
                // client points at next.
                cfg.stt_remote_engine = None;
                medical_db::settings::SettingsRepo::save_config(&conn, &cfg)
                    .map_err(|e| AppError::Other(e.to_string()))?;

                // Build replacement handles after resetting persisted settings. No
                // paired endpoint or bearer may survive unpair on either STT or AI.
                let stt_handles = crate::state::init_stt_providers_with_keys(
                    &data_dir,
                    &cfg,
                    Some(keys.as_ref()),
                    None,
                );
                let mut ai_handles =
                    crate::state::init_ai_providers(&cfg, Some(keys.as_ref()), None, None, None);
                ai_handles.registry.set_active(&cfg.ai_provider);
                Ok((stt_handles, ai_handles))
            },
        )
        .await
        .map_err(crate::commands::join_err)??
    };

    crate::commands::providers::publish_stt_locked(state, stt_handles, &mutation).await;
    crate::commands::providers::publish_ai_locked(state, ai_handles, &mutation).await;
    tracing::info!("unpair: cleared per-service api_keys and reset AppConfig");

    Ok(())
}

fn local_lan_address() -> Option<String> {
    use std::net::UdpSocket;
    // Standard "connect to a public IP, read our outbound IP" trick. Doesn't actually transmit.
    let s = UdpSocket::bind("0.0.0.0:0").ok()?;
    s.connect("8.8.8.8:80").ok()?;
    s.local_addr().ok().map(|a| a.ip().to_string())
}

async fn tailscale_address() -> Option<String> {
    // Delegate to the library helper so the shell-out lives in one place
    // (the orchestrator uses the same function to populate InfoSnapshot).
    medical_sharing::tailscale::self_dns_name().await
}

/// Self-heal: backfill a missing `tailscale` field on an existing paired
/// connection by probing the server's `/info` endpoint over LAN.
///
/// Clients that paired over mDNS before v0.30.5 have `tailscale: null` in
/// their `sharing-paired.json`, which silently blocks content sync (the
/// Tailscale-only transport gate fails). Instead of requiring a manual
/// unpair + re-pair, this function probes the server's pairing-port `/info`
/// endpoint (which now reports the server's Tailscale DNS name) and
/// persists it.
///
/// Trigger condition: paired, `tailscale` is `None`, `lan` is present, and
/// `ports.vocab` is present (so the server is new enough to have a vocab /
/// content-sync port). Skips silently otherwise.
///
/// All failure paths return `Ok(())` — this is best-effort and must never
/// block app startup or the downstream sync attempt. The manual re-pair
/// path remains the fallback if the probe can't reach the server.
pub async fn backfill_tailscale() -> AppResult<()> {
    let Some(conn) = crate::state::load_paired_connection_offload().await else {
        return Ok(()); // Not paired — nothing to backfill.
    };
    // Already have a Tailscale address → no-op.
    if conn.tailscale.is_some() {
        return Ok(());
    }
    // Need a LAN host to probe, a vocab port (new enough server), and a paired
    // bearer token to authenticate the probe.
    let Some(lan) = &conn.lan else {
        return Ok(());
    };
    let Some(vocab_port) = conn.ports.vocab else {
        return Ok(());
    };
    let Some(bearer) = crate::state::load_sharing_bearer_offload().await else {
        tracing::warn!("backfill: missing sharing bearer token; skipping tailscale backfill");
        return Ok(());
    };

    tracing::info!(
        lan = %lan,
        vocab_port,
        "backfill: probing authenticated server /v1/info to fetch its Tailscale DNS name"
    );

    // Short-timeout probe with redirects disabled: a LAN attacker or DHCP
    // reassignment must never redirect our bearer token or spoof the response.
    // When paired with a pinned TLS certificate, enforce pinned HTTPS so the
    // bearer token never travels in cleartext on clinic LAN.
    let use_tls = conn.tls_fingerprint.is_some();
    let client = if let Some(fp) = conn.tls_fingerprint.as_deref() {
        match medical_core::tls_pin::build_pinned_client_config(fp).and_then(|tls_cfg| {
            reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .connect_timeout(std::time::Duration::from_secs(3))
                .timeout(std::time::Duration::from_secs(5))
                .tls_backend_preconfigured(tls_cfg)
                .build()
                .map_err(|e| medical_core::tls_pin::TlsPinError::ClientBuilder(e.to_string()))
        }) {
            Ok(c) => c,
            Err(e) => {
                tracing::warn!(error = %e, "backfill: failed to build pinned HTTPS client");
                return Ok(());
            }
        }
    } else {
        match reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(std::time::Duration::from_secs(3))
            .timeout(std::time::Duration::from_secs(5))
            .build()
        {
            Ok(c) => c,
            Err(e) => {
                tracing::warn!(error = %e, "backfill: failed to build HTTP client");
                return Ok(());
            }
        }
    };

    let pairing_port = conn.ports.pairing; // 11436 (required field, not Option)
    let base = medical_core::types::endpoint_url(lan, pairing_port, use_tls);
    let url = format!("{base}/v1/info");

    let resp = match client.get(&url).bearer_auth(&bearer).send().await {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!(error = %e, "backfill: /v1/info probe failed (non-fatal)");
            return Ok(());
        }
    };
    if !resp.status().is_success() {
        tracing::warn!(status = %resp.status(), "backfill: /v1/info returned non-200");
        return Ok(());
    }

    // Minimal deserialization — we only need the tailscale field. Older
    // servers omit it entirely (serde default → None).
    #[derive(serde::Deserialize)]
    struct InfoTailscale {
        #[serde(default)]
        tailscale: Option<String>,
    }
    let info: InfoTailscale = match resp.json().await {
        Ok(i) => i,
        Err(e) => {
            tracing::warn!(error = %e, "backfill: failed to parse /v1/info JSON");
            return Ok(());
        }
    };

    let Some(ts_name) = info.tailscale else {
        tracing::info!(
            "backfill: server /v1/info did not report a Tailscale name (pre-0.30.5 server?)"
        );
        return Ok(());
    };

    // Security gate: only persist values that pass strict Tailscale
    // classification (`*.ts.net` or `100.64.0.0/10`, no URL delimiters).
    if !crate::content_remote::is_valid_tailscale_host(&ts_name) {
        tracing::warn!("backfill: rejecting non-Tailscale host returned by /v1/info");
        return Ok(());
    }

    // Serialize with pairing/unpair mutations, re-verify the paired connection
    // was not unpaired or replaced during the network probe, and persist
    // atomically with 0600 permissions via `persist_connection_metadata`.
    let mutation = std::sync::Arc::new(medical_stt_providers::models::cohere_settings_lock().await);
    let current = crate::state::load_paired_connection_offload().await;
    if current.as_ref() != Some(&conn) {
        tracing::info!(
            "backfill: paired connection changed or unpaired during probe; skipping write"
        );
        return Ok(());
    }

    let mut updated = conn.clone();
    updated.tailscale = Some(ts_name.clone());
    let worker_mutation = std::sync::Arc::clone(&mutation);
    tokio::task::spawn_blocking(move || {
        let _mutation = worker_mutation;
        persist_connection_metadata(&updated)
    })
    .await
    .map_err(crate::commands::join_err)??;
    tracing::info!(
        tailscale = %ts_name,
        "backfill: successfully saved Tailscale address to paired connection"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    //! Tests for `try_pair_at_base` and the pure pair-flow helpers. The
    //! full command flow has its own coverage in `command_tests` below
    //! (wiremock office server + mocked keychain + redirected app-data
    //! dir); this module keeps the unit tests for the pieces.
    use super::*;

    /// Bind a TCP listener to grab an ephemeral port, then drop the listener so
    /// the port is free again. The OS will return ECONNREFUSED for the next
    /// connect against that port — exactly the "LAN unreachable" condition we
    /// need to exercise.
    fn closed_port_url() -> String {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
        let port = listener.local_addr().expect("addr").port();
        drop(listener);
        format!("http://127.0.0.1:{port}")
    }

    #[tokio::test]
    async fn try_pair_at_base_returns_connect_error_for_closed_port() {
        // A closed port surfaces as a connect-level reqwest error — the kind
        // that should trigger Tailscale fallback. If this discrimination
        // breaks, the user-facing bug returns (LAN failure becomes a fatal
        // error instead of a fallback).
        let http = reqwest::Client::new();
        let base = closed_port_url();
        let body = serde_json::json!({ "code": "x", "label": "y" });

        let result = try_pair_at_base(&http, &base, &body).await;
        match result {
            Err(PairAttemptError::Connect(_)) => {} // expected — retryable
            Err(PairAttemptError::Final(e)) => {
                panic!("expected Connect (retryable), got Final: {e:?}");
            }
            Ok(_) => panic!("expected error from closed port"),
        }
    }

    fn ports(lmstudio: Option<u16>, omlx: Option<u16>) -> PairPorts {
        PairPorts {
            ollama: 11435,
            whisper: 8081,
            pairing: 11436,
            lmstudio,
            omlx,
            vocab: Some(11437),
        }
    }

    #[tokio::test]
    async fn paired_client_refreshes_ports_without_repairing_or_changing_stt_mode() {
        use crate::commands::generation::test_helpers::build_test_state_with_recording;
        use wiremock::matchers::{header, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let _serial = super::super::test_app_data_guard().await;
        let _strings = crate::testutil::StringSecretMockGuard::with_secrets(
            std::collections::HashMap::from([(
                medical_security::keychain::KEYCHAIN_SHARING_BEARER_ACCOUNT.into(),
                "pairing-token".into(),
            )]),
        );
        let server = MockServer::start().await;
        let config = medical_core::types::settings::AppConfig::default();
        let (state, _) = build_test_state_with_recording(config.clone(), "synthetic").await;
        let original = super::PairedConnection {
            lan: Some("127.0.0.1".into()),
            tailscale: None,
            label: "synthetic".into(),
            ports: medical_sharing::qr::PairPorts {
                pairing: server.address().port(),
                ollama: 11435,
                whisper: 8081,
                ..Default::default()
            },
            tls_fingerprint: None,
        };
        super::persist_connection_metadata(&original).unwrap();
        state
            .keys
            .store_key("stt_remote_api_key", "custom-stt-token")
            .unwrap();
        Mock::given(method("GET"))
            .and(path("/ports"))
            .and(header("authorization", "Bearer pairing-token"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"omlx":8001})),
            )
            .expect(2)
            .mount(&server)
            .await;
        assert!(super::refresh_paired_ports_inner(&state).await.unwrap());
        assert_eq!(
            state.keys.get_key("stt_remote_api_key").unwrap().as_deref(),
            Some("custom-stt-token")
        );
        let paired = crate::state::load_paired_connection().unwrap();
        assert_eq!(paired.ports.omlx, Some(8001));
        assert_eq!(paired.ports.pairing, original.ports.pairing);
        let updated = crate::commands::load_app_config(&state.db, "test")
            .await
            .unwrap();
        assert_eq!(updated.omlx_port, 8001);
        assert_eq!(updated.omlx_host, "127.0.0.1");
        assert_eq!(
            updated.stt_mode, config.stt_mode,
            "refresh respects local recognition choice"
        );
        assert!(!super::refresh_paired_ports_inner(&state).await.unwrap());
        std::fs::remove_file(super::paired_connection_path().unwrap()).unwrap();
    }

    #[tokio::test]
    async fn refreshed_stt_invalidates_a_paused_snapshot_and_requests_the_new_port() {
        use medical_core::{
            traits::SttProvider,
            types::settings::{AppConfig, SttMode},
        };
        use wiremock::matchers::{header, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let _serial = super::super::test_app_data_guard().await;
        let _strings = crate::testutil::StringSecretMockGuard::with_secrets(
            std::collections::HashMap::from([(
                medical_security::keychain::KEYCHAIN_SHARING_BEARER_ACCOUNT.into(),
                "dedicated".into(),
            )]),
        );
        let control = MockServer::start().await;
        let target = MockServer::start().await;
        let config = AppConfig {
            stt_mode: SttMode::Remote,
            stt_remote_host: "127.0.0.1".into(),
            stt_remote_port: 8081,
            ..Default::default()
        };
        let (state, _) =
            crate::commands::generation::test_helpers::build_test_state_with_recording(
                config,
                "synthetic",
            )
            .await;
        let state = std::sync::Arc::new(state);
        let paired = super::PairedConnection {
            lan: Some("127.0.0.1".into()),
            tailscale: None,
            label: "synthetic".into(),
            ports: medical_sharing::qr::PairPorts {
                pairing: control.address().port(),
                whisper: 8081,
                ollama: 11435,
                ..Default::default()
            },
            tls_fingerprint: None,
        };
        super::persist_connection_metadata(&paired).unwrap();
        state
            .keys
            .store_key("stt_remote_api_key", "dedicated")
            .unwrap();
        Mock::given(method("GET"))
            .and(path("/ports"))
            .and(header("authorization", "Bearer dedicated"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"whisper":target.address().port()})),
            )
            .mount(&control)
            .await;
        Mock::given(method("POST"))
            .and(path("/v1/audio/transcriptions"))
            .and(header("authorization", "Bearer dedicated"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"text":"synthetic","segments":[]})),
            )
            .expect(1)
            .mount(&target)
            .await;
        let snapshot = crate::commands::providers::capture_provider_snapshot(&state)
            .await
            .unwrap();
        let gate = std::sync::Arc::new(tokio::sync::Barrier::new(2));
        let worker_gate = gate.clone();
        let worker_state = state.clone();
        let stale = tokio::spawn(async move {
            worker_gate.wait().await;
            crate::commands::providers::publish_stt_snapshot(&worker_state, snapshot).await
        });
        super::refresh_paired_ports_inner(&state).await.unwrap();
        gate.wait().await;
        assert!(!stale.await.unwrap());
        state
            .remote_stt_provider
            .read()
            .await
            .as_ref()
            .unwrap()
            .transcribe(
                medical_core::types::AudioData {
                    samples: vec![0.0; 16000],
                    sample_rate: 16000,
                    channels: 1,
                },
                medical_core::types::SttConfig::default(),
                tokio_util::sync::CancellationToken::new(),
            )
            .await
            .unwrap();
        std::fs::remove_file(super::paired_connection_path().unwrap()).unwrap();
    }

    #[tokio::test]
    async fn metadata_failure_after_save_rolls_back_and_invalidates_old_stt_snapshot_before_retry()
    {
        use medical_core::{
            traits::SttProvider,
            types::settings::{AppConfig, SttMode},
        };
        use wiremock::matchers::{header, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let _serial = super::super::test_app_data_guard().await;
        let _strings = crate::testutil::StringSecretMockGuard::with_secrets(
            std::collections::HashMap::from([(
                medical_security::keychain::KEYCHAIN_SHARING_BEARER_ACCOUNT.into(),
                "dedicated".into(),
            )]),
        );
        let control = MockServer::start().await;
        let target = MockServer::start().await;
        let config = AppConfig {
            stt_mode: SttMode::Remote,
            stt_remote_host: "127.0.0.1".into(),
            stt_remote_port: 8081,
            ..Default::default()
        };
        let (state, _) =
            crate::commands::generation::test_helpers::build_test_state_with_recording(
                config,
                "synthetic",
            )
            .await;
        let state = std::sync::Arc::new(state);
        let original = super::PairedConnection {
            lan: Some("127.0.0.1".into()),
            tailscale: None,
            label: "synthetic".into(),
            ports: medical_sharing::qr::PairPorts {
                pairing: control.address().port(),
                whisper: 8081,
                ollama: 11435,
                ..Default::default()
            },
            tls_fingerprint: None,
        };
        super::persist_connection_metadata(&original).unwrap();
        state
            .keys
            .store_key("stt_remote_api_key", "dedicated")
            .unwrap();
        Mock::given(method("GET"))
            .and(path("/ports"))
            .and(header("authorization", "Bearer dedicated"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"whisper":target.address().port()})),
            )
            .expect(2)
            .mount(&control)
            .await;
        Mock::given(method("POST"))
            .and(path("/v1/audio/transcriptions"))
            .and(header("authorization", "Bearer dedicated"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"text":"synthetic","segments":[]})),
            )
            .expect(1)
            .mount(&target)
            .await;
        let snapshot = crate::commands::providers::capture_provider_snapshot(&state)
            .await
            .unwrap();
        let generation = state
            .stt_generation
            .load(std::sync::atomic::Ordering::SeqCst);
        let gate = std::sync::Arc::new(tokio::sync::Barrier::new(2));
        let worker_gate = gate.clone();
        let worker_state = state.clone();
        let paused = tokio::spawn(async move {
            worker_gate.wait().await;
            crate::commands::providers::publish_stt_snapshot(&worker_state, snapshot).await
        });
        let attempted = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let observed = attempted.clone();
        let error = super::refresh_paired_ports_impl(
            &state,
            None,
            Some(std::sync::Arc::new(move |_, _| {
                observed.store(true, std::sync::atomic::Ordering::SeqCst);
                Err(medical_core::error::AppError::Config(
                    "synthetic metadata persistence failure after save".into(),
                ))
            })),
        )
        .await
        .unwrap_err();
        assert!(attempted.load(std::sync::atomic::Ordering::SeqCst));
        assert!(error.to_string().contains("previous settings restored"));
        assert!(
            state
                .stt_generation
                .load(std::sync::atomic::Ordering::SeqCst)
                > generation
        );
        assert_eq!(
            crate::commands::load_app_config(&state.db, "test")
                .await
                .unwrap()
                .stt_remote_port,
            8081
        );
        assert_eq!(
            crate::state::load_paired_connection().as_ref(),
            Some(&original)
        );
        gate.wait().await;
        assert!(!paused.await.unwrap());
        assert!(super::refresh_paired_ports_inner(&state).await.unwrap());
        assert_eq!(
            crate::commands::load_app_config(&state.db, "test")
                .await
                .unwrap()
                .stt_remote_port,
            target.address().port()
        );
        assert_eq!(
            crate::state::load_paired_connection()
                .unwrap()
                .ports
                .whisper,
            target.address().port()
        );
        state
            .remote_stt_provider
            .read()
            .await
            .as_ref()
            .unwrap()
            .transcribe(
                medical_core::types::AudioData {
                    samples: vec![0.0; 16000],
                    sample_rate: 16000,
                    channels: 1,
                },
                medical_core::types::SttConfig::default(),
                tokio_util::sync::CancellationToken::new(),
            )
            .await
            .unwrap();
        std::fs::remove_file(super::paired_connection_path().unwrap()).unwrap();
    }

    #[tokio::test]
    async fn credential_lookup_failure_retries_without_consuming_ports_and_preserves_custom_keys() {
        refresh_storage_fault_regression("read").await;
        refresh_storage_fault_regression("custom").await;
    }

    #[tokio::test]
    async fn failed_metadata_and_config_compensation_reconcile_owned_ports_on_retry() {
        refresh_storage_fault_regression("double").await;
    }

    #[tokio::test]
    async fn recovery_retains_q_when_the_next_r_save_fails() {
        refresh_storage_fault_regression("r-save").await;
    }

    #[tokio::test]
    async fn recovery_retains_q_when_r_metadata_failure_compensates_to_q() {
        refresh_storage_fault_regression("r-metadata").await;
    }

    #[tokio::test]
    async fn recovery_reconciles_a_return_to_unchanged_original_ports() {
        refresh_storage_fault_regression("revert").await;
    }

    #[tokio::test]
    async fn recovery_reconciles_reverted_stt_with_other_changes_then_stt_can_move_again() {
        refresh_storage_fault_regression("mixed").await;
    }

    #[tokio::test]
    async fn unpair_clears_failed_compensation_recovery_even_when_cleanup_fails() {
        refresh_storage_fault_regression("unpair").await;
        refresh_storage_fault_regression("unpair-cleanup").await;
    }

    #[tokio::test]
    async fn recovery_respects_key_endpoint_and_local_edits_made_after_the_fault() {
        for edit in ["edit-key", "edit-endpoint", "edit-local"] {
            refresh_storage_fault_regression(edit).await;
        }
    }

    async fn assert_current_stt_http(state: &crate::state::AppState) {
        use medical_core::traits::SttProvider;
        state
            .remote_stt_provider
            .read()
            .await
            .as_ref()
            .unwrap()
            .transcribe(
                medical_core::types::AudioData {
                    samples: vec![0.0; 16000],
                    sample_rate: 16000,
                    channels: 1,
                },
                medical_core::types::SttConfig::default(),
                tokio_util::sync::CancellationToken::new(),
            )
            .await
            .unwrap();
    }

    async fn refresh_storage_fault_regression(fault: &str) {
        use medical_core::{
            traits::SttProvider,
            types::settings::{AppConfig, SttMode},
        };
        use wiremock::{
            Mock, MockServer, ResponseTemplate,
            matchers::{header, method, path},
        };
        let _serial = super::super::test_app_data_guard().await;
        let _strings = crate::testutil::StringSecretMockGuard::with_secrets(
            std::collections::HashMap::from([(
                medical_security::keychain::KEYCHAIN_SHARING_BEARER_ACCOUNT.into(),
                "dedicated".into(),
            )]),
        );
        let control = MockServer::start().await;
        let target = MockServer::start().await;
        let previous_target = MockServer::start().await;
        let next_target = MockServer::start().await;
        let p = previous_target.address().port();
        let q = target.address().port();
        let r = next_target.address().port();
        let advertised = std::sync::Arc::new(std::sync::atomic::AtomicU16::new(q));
        let advertised_ai =
            std::sync::Arc::new(std::sync::atomic::AtomicU16::new(if fault == "revert" {
                11435
            } else {
                31001
            }));
        let config = AppConfig {
            stt_mode: SttMode::Remote,
            stt_remote_host: "127.0.0.1".into(),
            stt_remote_port: p,
            ollama_host: "127.0.0.1".into(),
            ollama_port: 11435,
            ..Default::default()
        };
        let (mut state, _) =
            crate::commands::generation::test_helpers::build_test_state_with_recording(
                config,
                "synthetic",
            )
            .await;
        let key_dir = tempfile::tempdir().unwrap();
        state.keys = std::sync::Arc::new(
            medical_security::key_storage::KeyStorage::open(key_dir.path()).unwrap(),
        );
        state
            .keys
            .store_key(
                "stt_remote_api_key",
                if fault == "custom" {
                    "custom-stt"
                } else {
                    "dedicated"
                },
            )
            .unwrap();
        state.keys.store_key("ollama_api_key", "custom-ai").unwrap();
        let original = super::PairedConnection {
            lan: Some("127.0.0.1".into()),
            tailscale: None,
            label: "synthetic".into(),
            ports: medical_sharing::qr::PairPorts {
                pairing: control.address().port(),
                whisper: p,
                ollama: 11435,
                ..Default::default()
            },
            tls_fingerprint: None,
        };
        super::persist_connection_metadata(&original).unwrap();
        let advertised_response = advertised.clone();
        let advertised_ai_response = advertised_ai.clone();
        Mock::given(method("GET"))
            .and(path("/ports"))
            .and(header("authorization", "Bearer dedicated"))
            .respond_with(move |_: &wiremock::Request| {
                ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "whisper":advertised_response.load(std::sync::atomic::Ordering::SeqCst),
                    "ollama":advertised_ai_response.load(std::sync::atomic::Ordering::SeqCst)
                }))
            })
            .mount(&control)
            .await;
        for (server, expected) in [
            (
                &target,
                usize::from(matches!(fault, "read" | "double" | "mixed")),
            ),
            (
                &previous_target,
                usize::from(matches!(fault, "revert" | "mixed")),
            ),
            (
                &next_target,
                usize::from(matches!(fault, "r-save" | "r-metadata")),
            ),
        ] {
            Mock::given(method("POST"))
                .and(path("/v1/audio/transcriptions"))
                .and(header("authorization", "Bearer dedicated"))
                .respond_with(
                    ResponseTemplate::new(200)
                        .set_body_json(serde_json::json!({"text":"synthetic","segments":[]})),
                )
                .expect(expected as u64)
                .mount(server)
                .await;
        }
        let initial = crate::commands::providers::capture_provider_snapshot(&state)
            .await
            .unwrap();
        assert!(crate::commands::providers::publish_stt_snapshot(&state, initial).await);
        let initial_config = crate::commands::load_app_config(&state.db, "test")
            .await
            .unwrap();
        *state.ollama_provider.write().await =
            crate::state::init_ai_providers(&initial_config, None, None, None, None).ollama;
        let snapshot = crate::commands::providers::capture_provider_snapshot(&state)
            .await
            .unwrap();
        let generation = state
            .stt_generation
            .load(std::sync::atomic::Ordering::SeqCst);
        let old_stt = state.remote_stt_provider.read().await.clone().unwrap();
        let old_ai = state.ollama_provider.read().await.clone().unwrap();
        let key_path = key_dir.path().join("keys.json");
        if fault == "read" {
            let valid_keys = std::fs::read(&key_path).unwrap();
            std::fs::write(&key_path, b"invalid JSON").unwrap();
            let error = super::refresh_paired_ports_inner(&state).await.unwrap_err();
            assert!(error.to_string().contains("credential ownership"));
            assert_eq!(
                state
                    .stt_generation
                    .load(std::sync::atomic::Ordering::SeqCst),
                generation
            );
            assert_eq!(
                crate::commands::load_app_config(&state.db, "test")
                    .await
                    .unwrap()
                    .stt_remote_port,
                p
            );
            assert_eq!(
                crate::state::load_paired_connection().as_ref(),
                Some(&original)
            );
            assert!(std::sync::Arc::ptr_eq(
                state.remote_stt_provider.read().await.as_ref().unwrap(),
                &old_stt
            ));
            assert!(
                !super::pending_port_refreshes()
                    .unwrap()
                    .iter()
                    .any(|pending| pending
                        .database
                        .upgrade()
                        .is_some_and(|db| std::sync::Arc::ptr_eq(&db, &state.db)))
            );
            std::fs::write(&key_path, valid_keys).unwrap();
        } else if fault != "custom" {
            let q = target.address().port();
            let error = super::refresh_paired_ports_impl(&state,None,Some(std::sync::Arc::new(move |_, conn| {
                assert_eq!(medical_db::settings::SettingsRepo::load_config(conn)?.stt_remote_port,q);
                // Real SQLite failure of the compensating save, installed only
                // after the Q write has succeeded, plus metadata publication failure.
                conn.execute_batch("CREATE TRIGGER reject_refresh_compensation BEFORE UPDATE ON settings BEGIN SELECT RAISE(ABORT, 'synthetic compensation failure'); END;")
                    .map_err(|_| medical_core::error::AppError::Config("Cannot inject compensation fault".into()))?;
                Err(medical_core::error::AppError::Config("synthetic metadata failure".into()))
            }))).await.unwrap_err();
            assert!(error.to_string().contains("rollback failed"));
            assert_eq!(
                crate::commands::load_app_config(&state.db, "test")
                    .await
                    .unwrap()
                    .stt_remote_port,
                q
            );
            assert_eq!(
                crate::state::load_paired_connection().as_ref(),
                Some(&original)
            );
            assert!(std::sync::Arc::ptr_eq(
                state.remote_stt_provider.read().await.as_ref().unwrap(),
                &old_stt
            ));
            assert!(
                super::pending_port_refreshes()
                    .unwrap()
                    .iter()
                    .any(|pending| pending
                        .database
                        .upgrade()
                        .is_some_and(|db| std::sync::Arc::ptr_eq(&db, &state.db)))
            );
            state
                .db
                .conn()
                .unwrap()
                .execute_batch("DROP TRIGGER reject_refresh_compensation;")
                .unwrap();
        }
        if !matches!(fault, "read" | "custom" | "double") {
            let pending = || {
                super::pending_port_refreshes()
                    .unwrap()
                    .iter()
                    .find(|record| {
                        record
                            .database
                            .upgrade()
                            .is_some_and(|db| std::sync::Arc::ptr_eq(&db, &state.db))
                    })
                    .cloned()
            };
            if matches!(fault, "unpair" | "unpair-cleanup") {
                let path = super::paired_connection_path().unwrap();
                if fault == "unpair-cleanup" {
                    std::fs::remove_file(&path).unwrap();
                    std::fs::create_dir(&path).unwrap();
                }
                let result = super::unpair_inner(&state).await;
                assert_eq!(result.is_err(), fault == "unpair-cleanup");
                assert!(pending().is_none());
                assert!(state.remote_stt_provider.read().await.is_none());
                if fault == "unpair-cleanup" {
                    std::fs::remove_dir(path).unwrap();
                }
                return;
            }
            if matches!(fault, "edit-key" | "edit-endpoint" | "edit-local") {
                let mut edited = crate::commands::load_app_config(&state.db, "test")
                    .await
                    .unwrap();
                if fault == "edit-key" {
                    state
                        .keys
                        .store_key("stt_remote_api_key", "custom-after-fault")
                        .unwrap();
                }
                if fault == "edit-endpoint" {
                    edited.stt_remote_host = "localhost".into();
                    edited.stt_remote_port = r;
                }
                if fault == "edit-local" {
                    edited.stt_mode = SttMode::Local;
                }
                crate::commands::settings::save_settings_config(&state, &edited, None)
                    .await
                    .unwrap();
                let edited_snapshot = crate::commands::providers::capture_provider_snapshot(&state)
                    .await
                    .unwrap();
                assert!(
                    crate::commands::providers::publish_stt_snapshot(&state, edited_snapshot).await
                );
                let edited_live = state.remote_stt_provider.read().await.clone();
                assert!(super::refresh_paired_ports_inner(&state).await.unwrap());
                let saved = crate::commands::load_app_config(&state.db, "test")
                    .await
                    .unwrap();
                assert_eq!(saved.stt_remote_host, edited.stt_remote_host);
                assert_eq!(saved.stt_remote_port, edited.stt_remote_port);
                assert_eq!(saved.stt_mode, edited.stt_mode);
                let live = state.remote_stt_provider.read().await.clone();
                match (edited_live, live) {
                    (Some(before), Some(after)) => assert!(std::sync::Arc::ptr_eq(&before, &after)),
                    (None, None) => {}
                    _ => panic!("refresh overwrote deliberate STT edit"),
                }
                if fault == "edit-key" {
                    assert_eq!(
                        state.keys.get_key("stt_remote_api_key").unwrap().as_deref(),
                        Some("custom-after-fault")
                    );
                }
                assert!(pending().is_none());
            } else {
                let desired = if matches!(fault, "r-save" | "r-metadata") {
                    r
                } else {
                    p
                };
                advertised.store(desired, std::sync::atomic::Ordering::SeqCst);
                if fault == "r-save" {
                    state.db.conn().unwrap().execute_batch("CREATE TRIGGER reject_next_save BEFORE UPDATE ON settings BEGIN SELECT RAISE(ABORT, 'synthetic next save failure'); END;").unwrap();
                    assert!(super::refresh_paired_ports_inner(&state).await.is_err());
                    state
                        .db
                        .conn()
                        .unwrap()
                        .execute_batch("DROP TRIGGER reject_next_save;")
                        .unwrap();
                } else if fault == "r-metadata" {
                    let error = super::refresh_paired_ports_impl(
                        &state,
                        None,
                        Some(std::sync::Arc::new(move |_, conn| {
                            assert_eq!(
                                medical_db::settings::SettingsRepo::load_config(conn)?
                                    .stt_remote_port,
                                r
                            );
                            Err(medical_core::error::AppError::Config(
                                "synthetic second metadata failure".into(),
                            ))
                        })),
                    )
                    .await
                    .unwrap_err();
                    assert!(error.to_string().contains("previous settings restored"));
                }
                if matches!(fault, "r-save" | "r-metadata") {
                    assert_eq!(
                        crate::commands::load_app_config(&state.db, "test")
                            .await
                            .unwrap()
                            .stt_remote_port,
                        q
                    );
                    assert_eq!(
                        crate::state::load_paired_connection().as_ref(),
                        Some(&original)
                    );
                    let record = pending().unwrap();
                    assert!(record.targets[0].contains(&("127.0.0.1".into(), q)));
                    assert!(record.targets[0].contains(&("127.0.0.1".into(), r)));
                    assert!(std::sync::Arc::ptr_eq(
                        state.remote_stt_provider.read().await.as_ref().unwrap(),
                        &old_stt
                    ));
                }
                assert!(super::refresh_paired_ports_inner(&state).await.unwrap());
                assert_eq!(
                    crate::commands::load_app_config(&state.db, "test")
                        .await
                        .unwrap()
                        .stt_remote_port,
                    desired
                );
                assert_eq!(
                    crate::state::load_paired_connection()
                        .unwrap()
                        .ports
                        .whisper,
                    desired
                );
                assert!(pending().is_none());
                assert_current_stt_http(&state).await;
                if fault == "mixed" {
                    // P STT recovery plus an unrelated advertised AI change must
                    // not strand the later Q transition or consume custom AI.
                    advertised.store(q, std::sync::atomic::Ordering::SeqCst);
                    assert!(super::refresh_paired_ports_inner(&state).await.unwrap());
                    assert_eq!(
                        crate::commands::load_app_config(&state.db, "test")
                            .await
                            .unwrap()
                            .stt_remote_port,
                        q
                    );
                    assert_eq!(
                        crate::state::load_paired_connection()
                            .unwrap()
                            .ports
                            .whisper,
                        q
                    );
                    assert!(pending().is_none());
                    assert_current_stt_http(&state).await;
                }
                assert!(!crate::commands::providers::publish_stt_snapshot(&state, snapshot).await);
            }
            assert_eq!(
                crate::commands::load_app_config(&state.db, "test")
                    .await
                    .unwrap()
                    .ollama_port,
                11435
            );
            assert_eq!(
                state.keys.get_key("ollama_api_key").unwrap().as_deref(),
                Some("custom-ai")
            );
            assert!(std::sync::Arc::ptr_eq(
                state.ollama_provider.read().await.as_ref().unwrap(),
                &old_ai
            ));
            std::fs::remove_file(super::paired_connection_path().unwrap()).unwrap();
            return;
        }
        // Repeat the same Q advertisement after removing the fault. A confirmed
        // custom key remains a deliberate override, unlike a failed lookup.
        assert!(super::refresh_paired_ports_inner(&state).await.unwrap());
        let saved = crate::commands::load_app_config(&state.db, "test")
            .await
            .unwrap();
        assert_eq!(saved.ollama_port, 11435);
        assert_eq!(
            state.keys.get_key("ollama_api_key").unwrap().as_deref(),
            Some("custom-ai")
        );
        assert!(std::sync::Arc::ptr_eq(
            state.ollama_provider.read().await.as_ref().unwrap(),
            &old_ai
        ));
        assert_eq!(
            crate::state::load_paired_connection()
                .unwrap()
                .ports
                .whisper,
            target.address().port()
        );
        assert!(
            !super::pending_port_refreshes()
                .unwrap()
                .iter()
                .any(|pending| pending
                    .database
                    .upgrade()
                    .is_some_and(|db| std::sync::Arc::ptr_eq(&db, &state.db)))
        );
        if fault == "custom" {
            assert_eq!(saved.stt_remote_port, p);
            assert_eq!(
                state
                    .stt_generation
                    .load(std::sync::atomic::Ordering::SeqCst),
                generation
            );
            assert_eq!(
                state.keys.get_key("stt_remote_api_key").unwrap().as_deref(),
                Some("custom-stt")
            );
            assert!(std::sync::Arc::ptr_eq(
                state.remote_stt_provider.read().await.as_ref().unwrap(),
                &old_stt
            ));
        } else {
            assert_eq!(saved.stt_remote_port, target.address().port());
            assert!(
                state
                    .stt_generation
                    .load(std::sync::atomic::Ordering::SeqCst)
                    > generation
            );
            assert!(!crate::commands::providers::publish_stt_snapshot(&state, snapshot).await);
            state
                .remote_stt_provider
                .read()
                .await
                .as_ref()
                .unwrap()
                .transcribe(
                    medical_core::types::AudioData {
                        samples: vec![0.0; 16000],
                        sample_rate: 16000,
                        channels: 1,
                    },
                    medical_core::types::SttConfig::default(),
                    tokio_util::sync::CancellationToken::new(),
                )
                .await
                .unwrap();
        }
        std::fs::remove_file(super::paired_connection_path().unwrap()).unwrap();
    }

    #[tokio::test]
    async fn aborted_refresh_worker_keeps_the_mutation_lock_until_its_write_finishes() {
        use medical_core::types::settings::{AppConfig, SttMode};
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let _serial = super::super::test_app_data_guard().await;
        let _strings = crate::testutil::StringSecretMockGuard::with_secrets(
            std::collections::HashMap::from([(
                medical_security::keychain::KEYCHAIN_SHARING_BEARER_ACCOUNT.into(),
                "dedicated".into(),
            )]),
        );
        let control = MockServer::start().await;
        let config = AppConfig {
            stt_mode: SttMode::Remote,
            stt_remote_host: "127.0.0.1".into(),
            stt_remote_port: 8081,
            ..Default::default()
        };
        let (state, _) =
            crate::commands::generation::test_helpers::build_test_state_with_recording(
                config.clone(),
                "synthetic",
            )
            .await;
        let state = std::sync::Arc::new(state);
        super::persist_connection_metadata(&super::PairedConnection {
            lan: Some("127.0.0.1".into()),
            tailscale: None,
            label: "synthetic".into(),
            ports: medical_sharing::qr::PairPorts {
                pairing: control.address().port(),
                whisper: 8081,
                ollama: 11435,
                ..Default::default()
            },
            tls_fingerprint: None,
        })
        .unwrap();
        Mock::given(method("GET"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"whisper":8082})),
            )
            .mount(&control)
            .await;
        let entered = std::sync::Arc::new(tokio::sync::Notify::new());
        let signal = entered.clone();
        let (release, receiver) = std::sync::mpsc::channel();
        let receiver = std::sync::Mutex::new(receiver);
        let worker_state = state.clone();
        let refresh = tokio::spawn(async move {
            super::refresh_paired_ports_impl(
                &worker_state,
                Some(std::sync::Arc::new(move || {
                    signal.notify_one();
                    receiver.lock().unwrap().recv().unwrap();
                })),
                None,
            )
            .await
        });
        entered.notified().await;
        refresh.abort();
        assert!(refresh.await.unwrap_err().is_cancelled());
        let mut newer = config;
        newer.stt_remote_port = 9090;
        let save_state = state.clone();
        let mut saving = tokio::spawn(async move {
            crate::commands::settings::save_settings_config(&save_state, &newer, None).await
        });
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(30), &mut saving)
                .await
                .is_err()
        );
        release.send(()).unwrap();
        saving.await.unwrap().unwrap();
        assert_eq!(
            crate::commands::load_app_config(&state.db, "test")
                .await
                .unwrap()
                .stt_remote_port,
            9090
        );
        std::fs::remove_file(super::paired_connection_path().unwrap()).unwrap();
    }

    #[test]
    fn served_providers_reflects_advertised_ports() {
        // Ollama-only server (LM Studio / oMLX never came ready).
        assert_eq!(served_providers(&ports(None, None)), vec!["ollama"]);
        // All three advertised.
        assert_eq!(
            served_providers(&ports(Some(1235), Some(8001))),
            vec!["ollama", "lmstudio", "omlx"]
        );
        // oMLX-only (Apple Silicon office without LM Studio).
        assert_eq!(
            served_providers(&ports(None, Some(8001))),
            vec!["ollama", "omlx"]
        );
    }

    #[test]
    fn provider_proxy_port_maps_ids_to_advertised_ports() {
        let p = ports(Some(1235), Some(8001));
        assert_eq!(provider_proxy_port(&p, "ollama"), Some(11435));
        assert_eq!(provider_proxy_port(&p, "lmstudio"), Some(1235));
        assert_eq!(provider_proxy_port(&p, "omlx"), Some(8001));
        assert_eq!(provider_proxy_port(&p, "unknown"), None);
        let none = ports(None, None);
        assert_eq!(provider_proxy_port(&none, "lmstudio"), None);
        assert_eq!(provider_proxy_port(&none, "omlx"), None);
    }

    /// Regression: an unbracketed IPv6 host used to make reqwest fail URL
    /// parsing, so the availability probe silently never succeeded.
    #[test]
    fn provider_probe_url_brackets_ipv6_literals() {
        assert_eq!(
            provider_probe_url("fe80::1", 8001, "omlx"),
            "http://[fe80::1]:8001/v1/models"
        );
        assert_eq!(
            provider_probe_url("2001:db8::a:1", 11435, "ollama"),
            "http://[2001:db8::a:1]:11435/api/tags"
        );
        // Plain hostnames and IPv4 are untouched.
        assert_eq!(
            provider_probe_url("clinic.local", 1235, "lmstudio"),
            "http://clinic.local:1235/v1/models"
        );
        assert_eq!(
            provider_probe_url("192.168.1.9", 11435, "ollama"),
            "http://192.168.1.9:11435/api/tags"
        );
    }

    #[test]
    fn refreshed_model_replaces_model_not_offered_by_server() {
        let offered = vec![
            "mlx-community--Qwen2.5-0.5B-Instruct-4bit".to_string(),
            "Ornith-1.5-35B-A3B-MLX-4bit".to_string(),
        ];
        // Regression: a kept provider with a placeholder saved as ai_model
        // 404s every generation after re-pairing.
        assert_eq!(
            refreshed_model("default", &offered, None),
            Some("mlx-community--Qwen2.5-0.5B-Instruct-4bit".to_string())
        );
        // A model left over from another server/provider isn't offered.
        assert_eq!(
            refreshed_model("llama3:8b", &offered, None),
            Some("mlx-community--Qwen2.5-0.5B-Instruct-4bit".to_string())
        );
    }

    // A model that happens to share a name with the old fallback ids is a
    // REAL server model — filtering by name would shadow it and override
    // the user's explicit choice.
    #[test]
    fn refreshed_model_respects_offered_model_named_like_old_placeholder() {
        let offered = vec!["llama3".to_string(), "llama3.1:8b".to_string()];
        assert_eq!(refreshed_model("llama3", &offered, None), None);
    }

    #[test]
    fn refreshed_model_keeps_valid_saved_choice() {
        let offered = vec![
            "mlx-community--Qwen2.5-0.5B-Instruct-4bit".to_string(),
            "Ornith-1.5-35B-A3B-MLX-4bit".to_string(),
        ];
        assert_eq!(
            refreshed_model("Ornith-1.5-35B-A3B-MLX-4bit", &offered, None),
            None,
            "an explicitly chosen offered model must be respected"
        );
    }

    #[test]
    fn refreshed_model_no_ops_when_nothing_offered() {
        // Defensive: available_models errors on an empty list, so this only
        // guards the pure function's contract.
        assert_eq!(refreshed_model("anything", &[], None), None);
    }

    /// The oMLX listing from the field report (Room-6 ↔ Mac office server),
    /// in the server's own alphabetical order: the OCR model sorts first.
    fn omlx_listing() -> Vec<String> {
        [
            "GLM-OCR-bf16",
            "Qwen4-35B-A3B-oQ4e-mtp",
            "mlx-community--parakeet-tdt-0.6b-v2",
        ]
        .map(str::to_string)
        .to_vec()
    }

    /// Field bug: a client whose saved model the office server doesn't offer
    /// was switched to `offered[0]` — oMLX's OCR model, which answered the
    /// SOAP prompt with 9 KB of looping SRT timestamps. A replacement has
    /// to be a general-chat model, even against an older server that
    /// advertises no default.
    #[test]
    fn refreshed_model_never_replaces_with_a_specialized_model() {
        let offered = omlx_listing();
        assert_eq!(
            refreshed_model("qwen3.6:35b-mlx", &offered, None).as_deref(),
            Some("Qwen4-35B-A3B-oQ4e-mtp"),
            "first GENERAL-chat model, not the alphabetically-first OCR model"
        );
        // The saved model is itself the OCR model. It IS offered, but it
        // cannot generate notes: replaced, not kept.
        assert_eq!(
            refreshed_model("GLM-OCR-bf16", &offered, None).as_deref(),
            Some("Qwen4-35B-A3B-oQ4e-mtp")
        );
        // A speech model is never a generation model either.
        assert_eq!(
            refreshed_model("mlx-community--parakeet-tdt-0.6b-v2", &offered, None).as_deref(),
            Some("Qwen4-35B-A3B-oQ4e-mtp")
        );
    }

    /// The office server's configured clinical LLM is the informed choice:
    /// it beats alphabetical order among the general-chat models. An
    /// explicit, offered, general-chat choice still beats the default.
    #[test]
    fn refreshed_model_prefers_the_servers_advertised_default() {
        let offered = [
            "GLM-OCR-bf16",
            "mlx-community--Qwen2.5-0.5B-Instruct-4bit",
            "Qwen4-35B-A3B-oQ4e-mtp",
        ]
        .map(str::to_string)
        .to_vec();
        assert_eq!(
            refreshed_model("qwen3.6:35b-mlx", &offered, Some("Qwen4-35B-A3B-oQ4e-mtp")).as_deref(),
            Some("Qwen4-35B-A3B-oQ4e-mtp"),
            "the server's clinical model beats the alphabetically-first chat model"
        );
        assert_eq!(
            refreshed_model(
                "mlx-community--Qwen2.5-0.5B-Instruct-4bit",
                &offered,
                Some("Qwen4-35B-A3B-oQ4e-mtp")
            ),
            None,
            "an explicitly chosen offered general-chat model is kept"
        );
    }

    /// The advertised default is a hint, not an order: a model the effective
    /// provider doesn't offer (the client stayed on another provider), or
    /// one that is itself specialized, is ignored.
    #[test]
    fn refreshed_model_ignores_an_unusable_server_default() {
        let offered = omlx_listing();
        assert_eq!(
            refreshed_model("missing", &offered, Some("llama3:8b")).as_deref(),
            Some("Qwen4-35B-A3B-oQ4e-mtp"),
            "not offered by this provider"
        );
        assert_eq!(
            refreshed_model("missing", &offered, Some("GLM-OCR-bf16")).as_deref(),
            Some("Qwen4-35B-A3B-oQ4e-mtp"),
            "specialized itself"
        );
        assert_eq!(
            refreshed_model("missing", &[], Some("Qwen4-35B-A3B-oQ4e-mtp")),
            None
        );
    }

    /// A server hosting ONLY specialized models still yields a model id —
    /// Settings then warns about it — rather than leaving the client on a
    /// name the server doesn't have.
    #[test]
    fn refreshed_model_falls_back_to_the_first_offered_when_all_are_specialized() {
        let offered = ["GLM-OCR-bf16", "nomic-embed-text"]
            .map(str::to_string)
            .to_vec();
        assert_eq!(
            refreshed_model("llama3", &offered, None),
            Some("GLM-OCR-bf16".to_string())
        );
    }

    /// Ollama and LM Studio listings are untyped, so an embedding model is
    /// offered exactly like a chat model and only its id tells it apart.
    /// The main embedding families carry no task word (`embed`, `whisper`,
    /// …), so the classifier knows them by family.
    #[test]
    fn refreshed_model_skips_embedding_families_in_an_untyped_listing() {
        for (embedding, chat) in [
            ("all-minilm:latest", "llama3:8b"),
            ("embeddinggemma:300m", "llama3:8b"),
            ("all-MiniLM-L6-v2", "mistral"),
            ("bge-m3", "qwen3:8b"),
            ("intfloat/e5-base-v2", "mistral"),
            ("thenlper/gte-base", "qwen3:8b"),
        ] {
            let offered = [embedding, chat].map(str::to_string).to_vec();
            assert_eq!(
                refreshed_model("stale-model", &offered, None).as_deref(),
                Some(chat),
                "{embedding} must never be the replacement"
            );
        }
    }

    /// Healing: a client already saved on an embedding model — which the
    /// server offers, so the old offered-only rule kept it — is moved to a
    /// chat model on the next pair.
    #[test]
    fn refreshed_model_heals_a_saved_embedding_model() {
        let offered = ["all-minilm:latest", "embeddinggemma:300m", "llama3:8b"]
            .map(str::to_string)
            .to_vec();
        for saved in ["all-minilm:latest", "embeddinggemma:300m"] {
            assert_eq!(
                refreshed_model(saved, &offered, None).as_deref(),
                Some("llama3:8b"),
                "saved {saved} must be healed"
            );
        }
    }

    /// A host that is itself misconfigured on an embedding model must not
    /// propagate it: the advertised default is rejected when it is
    /// specialized, exactly as when it is an OCR model.
    #[test]
    fn refreshed_model_rejects_an_advertised_embedding_model_as_default() {
        for unsafe_default in ["all-minilm:latest", "embeddinggemma:300m"] {
            let offered = [unsafe_default, "llama3:8b"].map(str::to_string).to_vec();
            assert_eq!(
                refreshed_model("stale-model", &offered, Some(unsafe_default)).as_deref(),
                Some("llama3:8b"),
                "an advertised embedding model must not be adopted"
            );
        }
    }

    /// When the client's provider isn't served, the office server's own
    /// provider is the informed candidate: probed ahead of the static
    /// Ollama → LM Studio → oMLX preference.
    #[test]
    fn switch_candidates_try_the_servers_default_provider_first() {
        let all = ports(Some(1235), Some(8001));
        assert_eq!(
            switch_candidates(&all, "ollama", Some("omlx")),
            vec!["omlx", "lmstudio"]
        );
        // No advertised default: the static preference.
        assert_eq!(
            switch_candidates(&all, "ollama", None),
            vec!["lmstudio", "omlx"]
        );
        // The default is the current provider (already probed) or is not
        // served by this server: it must not be probed twice or at all.
        assert_eq!(
            switch_candidates(&all, "omlx", Some("omlx")),
            vec!["ollama", "lmstudio"]
        );
        assert_eq!(
            switch_candidates(&all, "ollama", Some("vllm")),
            vec!["lmstudio", "omlx"]
        );
        assert!(switch_candidates(&ports(None, None), "ollama", Some("omlx")).is_empty());
    }

    #[tokio::test]
    async fn probe_provider_proxy_hits_provider_specific_path_with_bearer() {
        use wiremock::matchers::{header, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let srv = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .and(header("authorization", "Bearer fixture-auth-value"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "data": [{"id": "qwen3-8b"}]
            })))
            .expect(1)
            .mount(&srv)
            .await;
        let parsed: reqwest::Url = srv.uri().parse().unwrap();
        let host = parsed.host_str().unwrap().to_string();
        let port = parsed.port().unwrap();

        let http = reqwest::Client::new();
        assert!(probe_provider_proxy(&http, &host, port, "omlx", "fixture-auth-value").await);
        srv.verify().await;
    }
}

#[cfg(test)]
mod command_tests {
    //! Full-flow coverage for `pair_with_server_inner` against a wiremock
    //! office server: handshake, keychain mirror, provider availability
    //! switch, model refresh, and AppConfig persistence. Machine-global
    //! side effects are contained — the OS-keychain bearer write routes
    //! through the string-secret provider seam (mock installed per test
    //! via `StringSecretMockGuard`), and the
    //! paired-connection file lands in the per-process test tempdir
    //! (`super::super::test_app_data_dir`).
    use super::super::{paired_connection_path, test_app_data_guard};
    use super::*;
    use crate::commands::generation::test_helpers::build_test_state_with_provider;
    use medical_core::types::settings::{AppConfig, SttMode};
    use medical_db::settings::SettingsRepo;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    /// Neutral fixture token the mock enroll endpoint hands out.
    const FIXTURE_TOKEN: &str = "pair-flow-fixture-42";

    /// Bind an ephemeral port and drop the listener — connects against it
    /// fail instantly with ECONNREFUSED, standing in for an unbound proxy.
    fn closed_port() -> u16 {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("addr").port();
        drop(listener);
        port
    }

    /// A wiremock "office server": /pair/enroll hands out the fixture
    /// token, /v1/models serves `models`. The caller must keep the
    /// returned server alive for the duration of the test (a dropped
    /// MockServer can unmount its mocks mid-request).
    async fn office_server(models: &[&str]) -> (MockServer, u16) {
        let entries: Vec<serde_json::Value> = models
            .iter()
            .map(|m| serde_json::json!({ "id": m }))
            .collect();
        office_server_advertising(serde_json::Value::Array(entries), serde_json::json!({})).await
    }

    /// Like [`office_server`], but `/v1/models` serves `models` verbatim
    /// (entries may carry `model_type`) and `/pair/enroll` merges
    /// `enroll_extra` into its response — how a server advertises the
    /// clinical LLM it is configured to use (`default_ai_*`).
    async fn office_server_advertising(
        models: serde_json::Value,
        enroll_extra: serde_json::Value,
    ) -> (MockServer, u16) {
        let srv = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/pair/enroll"))
            .respond_with(move |_: &wiremock::Request| {
                let mut body = enroll_extra.clone();
                body["token"] = serde_json::json!(FIXTURE_TOKEN);
                ResponseTemplate::new(200).set_body_json(body)
            })
            .mount(&srv)
            .await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "object": "list",
                "data": models
            })))
            .mount(&srv)
            .await;
        let port = srv
            .uri()
            .parse::<reqwest::Url>()
            .expect("url")
            .port()
            .expect("port");
        (srv, port)
    }

    /// The oMLX `/v1/models` body from the field report: ids, types, and
    /// alphabetical order exactly as the server serves them.
    fn omlx_fixture() -> serde_json::Value {
        serde_json::json!([
            { "id": "GLM-OCR-bf16", "object": "model", "owned_by": "omlx", "model_type": "vlm", "max_model_len": 16384 },
            { "id": "Qwen4-35B-A3B-oQ4e-mtp", "object": "model", "owned_by": "omlx", "model_type": "vlm", "max_model_len": 131072 },
            { "id": "mlx-community--parakeet-tdt-0.6b-v2", "object": "model", "owned_by": "omlx", "model_type": "audio_stt", "max_model_len": 131072 },
        ])
    }

    const OMLX_CLINICAL_MODEL: &str = "Qwen4-35B-A3B-oQ4e-mtp";

    fn ports(pairing: u16, lmstudio: Option<u16>, omlx: Option<u16>) -> PairPorts {
        PairPorts {
            ollama: closed_port(), // never answers in these scenarios
            whisper: 8081,
            pairing,
            lmstudio,
            omlx,
            vocab: None,
        }
    }

    /// State whose registry holds ONE oMLX provider statically pointed at
    /// the mock office server (so post-pair model refreshes hit its
    /// /v1/models), plus the config fields the flow reads.
    async fn client_state(
        srv_port: u16,
        ai_provider: &str,
        ai_model: &str,
    ) -> crate::state::AppState {
        let mut config = AppConfig::default();
        config.ai_provider = ai_provider.to_string();
        config.ai_model = ai_model.to_string();
        let base = format!("http://127.0.0.1:{srv_port}");
        let provider = medical_ai_providers::omlx::OmlxProvider::new(
            Some(base.as_str()),
            false,
            None,
            medical_ai_providers::http_client::RetryConfig {
                max_retries: 0,
                ..Default::default()
            },
        )
        .expect("build omlx provider");
        let (mut state, _recording_id) = build_test_state_with_provider(
            config,
            "transcript text",
            std::sync::Arc::new(provider) as std::sync::Arc<dyn medical_core::traits::AiProvider>,
        )
        .await;
        // The pair flow initializes STT providers under data_dir; point it
        // at a real tempdir so those reads don't fail with NotFound.
        let dir = tempfile::tempdir().expect("stt tempdir");
        state.data_dir = dir.path().to_path_buf();
        std::mem::forget(dir);
        state
    }

    async fn load_cfg(state: &crate::state::AppState) -> AppConfig {
        let conn = state.db.conn().expect("conn");
        let mut cfg = SettingsRepo::load_config(&conn).expect("load config");
        cfg.migrate();
        cfg
    }

    #[tokio::test]
    async fn pair_switches_to_the_only_answering_provider_and_picks_its_model() {
        let _guard = test_app_data_guard().await;
        let _strings = crate::testutil::StringSecretMockGuard::empty();
        let (_server, srv_port) = office_server(&["Ornith-1.5-35B", "Qwen-4B"]).await;
        let state = client_state(srv_port, "lmstudio", "llama3:8b").await;

        // Only the oMLX proxy answers; LM Studio's port is closed.
        pair_with_server_inner(
            &state,
            Some("127.0.0.1".into()),
            None,
            ports(srv_port, Some(closed_port()), Some(srv_port)),
            "123456".into(),
            "Test Client".into(),
        )
        .await
        .expect("pair succeeds");

        let cfg = load_cfg(&state).await;
        assert_eq!(
            cfg.ai_provider, "omlx",
            "switched to the answering provider"
        );
        assert_eq!(cfg.ai_model, "Ornith-1.5-35B", "first offered model picked");
        assert_eq!(cfg.omlx_host, "127.0.0.1");
        assert_eq!(cfg.omlx_port, srv_port);
        assert_eq!(
            cfg.stt_mode,
            SttMode::Remote,
            "STT routed through the office"
        );

        // Bearer mirrored into the per-service keychain slots (state.keys
        // is the same file-backed KeyStorage the flow writes).
        assert_eq!(
            state.keys.get_key("omlx_api_key").expect("key read"),
            Some(FIXTURE_TOKEN.to_string())
        );
        assert!(paired_connection_path().expect("path").exists());
    }

    #[tokio::test]
    async fn pair_keeps_answering_provider_and_replaces_stale_saved_model() {
        let _guard = test_app_data_guard().await;
        let _strings = crate::testutil::StringSecretMockGuard::empty();
        let (_server, srv_port) = office_server(&["Ornith-1.5-35B", "Qwen-4B"]).await;
        // Saved model is the old placeholder id — not in the server's list.
        let state = client_state(srv_port, "omlx", "default").await;

        pair_with_server_inner(
            &state,
            Some("127.0.0.1".into()),
            None,
            ports(srv_port, None, Some(srv_port)),
            "123456".into(),
            "Test Client".into(),
        )
        .await
        .expect("pair succeeds");

        let cfg = load_cfg(&state).await;
        assert_eq!(cfg.ai_provider, "omlx", "answering provider kept");
        assert_eq!(
            cfg.ai_model, "Ornith-1.5-35B",
            "stale model replaced with the first offered one"
        );
    }

    #[tokio::test]
    async fn pair_respects_saved_model_when_the_server_actually_offers_it() {
        // Regression pin (2026-09-02): a REAL server model that happens to
        // share a name with the old placeholder ids must not be shadowed.
        let _guard = test_app_data_guard().await;
        let _strings = crate::testutil::StringSecretMockGuard::empty();
        let (_server, srv_port) = office_server(&["default", "Ornith-1.5-35B"]).await;
        let state = client_state(srv_port, "omlx", "default").await;

        pair_with_server_inner(
            &state,
            Some("127.0.0.1".into()),
            None,
            ports(srv_port, None, Some(srv_port)),
            "123456".into(),
            "Test Client".into(),
        )
        .await
        .expect("pair succeeds");

        let cfg = load_cfg(&state).await;
        assert_eq!(
            cfg.ai_model, "default",
            "an offered model is respected, even one named like the old placeholder"
        );
    }

    /// Field bug (Room-6 ↔ Mac office server): oMLX lists `GLM-OCR-bf16`
    /// first, so pairing replaced a saved model the server doesn't offer
    /// with the OCR model — which answered the SOAP prompt with looping SRT
    /// timestamps. Against an older server that advertises no default, the
    /// replacement is the first GENERAL-chat model.
    #[tokio::test]
    async fn pair_never_replaces_a_stale_saved_model_with_the_ocr_model() {
        let _guard = test_app_data_guard().await;
        let _strings = crate::testutil::StringSecretMockGuard::empty();
        let (_server, srv_port) =
            office_server_advertising(omlx_fixture(), serde_json::json!({})).await;
        let state = client_state(srv_port, "omlx", "qwen3.6:35b-mlx").await;

        pair_with_server_inner(
            &state,
            Some("127.0.0.1".into()),
            None,
            ports(srv_port, None, Some(srv_port)),
            "123456".into(),
            "Room-6".into(),
        )
        .await
        .expect("pair succeeds");

        assert_eq!(
            load_cfg(&state).await.ai_model,
            OMLX_CLINICAL_MODEL,
            "a general-chat model, not the alphabetically-first OCR model"
        );
    }

    /// The client adopts the clinical LLM the office server advertises — not
    /// merely the first general-chat model in alphabetical order.
    #[tokio::test]
    async fn pair_adopts_the_servers_advertised_clinical_model() {
        let _guard = test_app_data_guard().await;
        let _strings = crate::testutil::StringSecretMockGuard::empty();
        let (_server, srv_port) = office_server_advertising(
            serde_json::json!([
                { "id": "GLM-OCR-bf16", "model_type": "vlm" },
                { "id": "mlx-community--Qwen2.5-0.5B-Instruct-4bit", "model_type": "llm" },
                { "id": OMLX_CLINICAL_MODEL, "model_type": "vlm" },
            ]),
            serde_json::json!({
                "default_ai_provider": "omlx",
                "default_ai_model": OMLX_CLINICAL_MODEL,
            }),
        )
        .await;
        let state = client_state(srv_port, "omlx", "qwen3.6:35b-mlx").await;

        pair_with_server_inner(
            &state,
            Some("127.0.0.1".into()),
            None,
            ports(srv_port, None, Some(srv_port)),
            "123456".into(),
            "Room-6".into(),
        )
        .await
        .expect("pair succeeds");

        assert_eq!(
            load_cfg(&state).await.ai_model,
            OMLX_CLINICAL_MODEL,
            "the server's configured clinical LLM, not the alphabetically-first chat model"
        );
    }

    /// A saved generation model that is the OCR model is replaced even
    /// though the server offers it — "offered" alone must not keep an OCR
    /// model selected for note generation.
    #[tokio::test]
    async fn pair_replaces_a_saved_ocr_model_the_server_does_offer() {
        let _guard = test_app_data_guard().await;
        let _strings = crate::testutil::StringSecretMockGuard::empty();
        let (_server, srv_port) =
            office_server_advertising(omlx_fixture(), serde_json::json!({})).await;
        let state = client_state(srv_port, "omlx", "GLM-OCR-bf16").await;

        pair_with_server_inner(
            &state,
            Some("127.0.0.1".into()),
            None,
            ports(srv_port, None, Some(srv_port)),
            "123456".into(),
            "Room-6".into(),
        )
        .await
        .expect("pair succeeds");

        assert_eq!(
            load_cfg(&state).await.ai_model,
            OMLX_CLINICAL_MODEL,
            "an offered OCR model is still replaced"
        );
    }

    /// When the client's provider isn't served, the office server's own
    /// provider is tried first. Both optional proxies answer here, so only
    /// the advertised default explains picking oMLX over the static
    /// Ollama → LM Studio → oMLX preference.
    #[tokio::test]
    async fn pair_prefers_the_servers_advertised_provider_when_switching() {
        let _guard = test_app_data_guard().await;
        let _strings = crate::testutil::StringSecretMockGuard::empty();
        let (_omlx, omlx_port) = office_server_advertising(
            omlx_fixture(),
            serde_json::json!({
                "default_ai_provider": "omlx",
                "default_ai_model": OMLX_CLINICAL_MODEL,
            }),
        )
        .await;
        // Stands in for the office LM Studio proxy: it answers its probe too.
        let lmstudio = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "data": [{ "id": "lm-chat" }]
            })))
            .mount(&lmstudio)
            .await;
        let lm_port = lmstudio
            .uri()
            .parse::<reqwest::Url>()
            .expect("url")
            .port()
            .expect("port");
        let state = client_state(omlx_port, "ollama", "llama3:8b").await;

        pair_with_server_inner(
            &state,
            Some("127.0.0.1".into()),
            None,
            ports(omlx_port, Some(lm_port), Some(omlx_port)),
            "123456".into(),
            "Room-6".into(),
        )
        .await
        .expect("pair succeeds");

        let cfg = load_cfg(&state).await;
        assert_eq!(
            cfg.ai_provider, "omlx",
            "the server's advertised provider beats the static preference"
        );
        assert_eq!(cfg.ai_model, OMLX_CLINICAL_MODEL);
    }

    /// The bearer write lands in the installed string-secret mock, never
    /// the real OS keychain — the pairing flow's keychain mutation is now
    /// observable (and assertable) instead of a #[cfg(test)] no-op.
    #[tokio::test]
    async fn pair_stores_bearer_through_the_string_secret_mock() {
        let _guard = test_app_data_guard().await;
        let _strings = crate::testutil::StringSecretMockGuard::empty();
        let (_server, srv_port) = office_server(&["Qwen-4B"]).await;
        let state = client_state(srv_port, "omlx", "default").await;
        pair_with_server_inner(
            &state,
            Some("127.0.0.1".into()),
            None,
            ports(srv_port, None, Some(srv_port)),
            "123456".into(),
            "Test Client".into(),
        )
        .await
        .expect("pair succeeds");

        assert_eq!(
            crate::state::load_sharing_bearer(),
            Some(FIXTURE_TOKEN.to_string()),
            "bearer must round-trip through the string-secret mock, not the OS keychain"
        );
    }

    async fn assert_failed_unpair_is_closed(fail_metadata: bool) {
        let _guard = test_app_data_guard().await;
        let _strings = crate::testutil::StringSecretMockGuard::empty();
        let (server, port) = office_server(&["Qwen-4B"]).await;
        let state = client_state(port, "omlx", "default").await;
        switch_stt_to_remote(
            &state,
            Some(medical_core::types::RemoteEndpoint {
                lan: Some("127.0.0.1".into()),
                tailscale: None,
                port,
                bearer: Some("synthetic-token".into()),
                tls_fingerprint: None,
            }),
        )
        .await
        .unwrap();
        assert!(state.remote_stt_provider.read().await.is_some());
        let path = paired_connection_path().unwrap();
        if fail_metadata {
            if path.is_file() {
                std::fs::remove_file(&path).unwrap();
            }
            std::fs::create_dir_all(&path).unwrap(); // remove_file must fail
        } else {
            std::fs::write(&path, b"{}").unwrap();
            state.db.conn().unwrap().execute_batch(
                "CREATE TRIGGER fail_unpair BEFORE UPDATE ON settings WHEN NEW.key = 'app_config' BEGIN SELECT RAISE(FAIL, 'synthetic DB fault'); END;"
            ).unwrap();
        }
        let requests_before = server.received_requests().await.unwrap().len();
        assert!(unpair_inner(&state).await.is_err());
        assert!(state.stt_providers.lock().await.is_none());
        assert!(state.remote_stt_provider.read().await.is_none());
        assert!(state.local_stt_provider.read().await.is_none());
        // Mirror subsequent transcription dispatch: no live provider can issue
        // a request using the old endpoint or bearer after the partial failure.
        let next = state.stt_providers.lock().await.clone();
        if let Some(provider) = next {
            let _ = provider
                .transcribe(
                    medical_core::types::AudioData {
                        samples: vec![0.0; 16000],
                        sample_rate: 16000,
                        channels: 1,
                    },
                    medical_core::types::SttConfig::default(),
                    tokio_util::sync::CancellationToken::new(),
                )
                .await;
        }
        assert_eq!(
            server.received_requests().await.unwrap().len(),
            requests_before
        );
        if fail_metadata {
            std::fs::remove_dir(&path).unwrap(); // shared test app-data path
        } else {
            assert!(!path.exists(), "metadata was removed before DB failure");
        }
    }

    #[tokio::test]
    async fn unpair_metadata_removal_failure_disables_remote_dispatch() {
        assert_failed_unpair_is_closed(true).await;
    }

    #[tokio::test]
    async fn unpair_db_save_failure_disables_remote_dispatch() {
        assert_failed_unpair_is_closed(false).await;
    }

    #[tokio::test]
    async fn unpair_replaces_all_live_stt_handles_for_both_local_engines() {
        use medical_core::types::settings::LocalSttEngine;
        let _guard = test_app_data_guard().await;
        let _strings = crate::testutil::StringSecretMockGuard::empty();
        let (_server, srv_port) = office_server(&["Qwen-4B"]).await;
        for engine in [LocalSttEngine::Whisper, LocalSttEngine::Cohere] {
            let state = client_state(srv_port, "omlx", "default").await;
            {
                let conn = state.db.conn().unwrap();
                let mut config = medical_db::settings::SettingsRepo::load_config(&conn).unwrap();
                config.local_stt_engine = engine;
                medical_db::settings::SettingsRepo::save_config(&conn, &config).unwrap();
            }
            switch_stt_to_remote(&state, None).await.unwrap();
            assert!(state.remote_stt_provider.read().await.is_some());
            assert!(state.local_stt_provider.read().await.is_none());
            assert_eq!(
                state.stt_providers.lock().await.as_ref().unwrap().name(),
                "remote"
            );
            unpair_inner(&state).await.unwrap();
            assert!(state.remote_stt_provider.read().await.is_none());
            let whisper = engine == LocalSttEngine::Whisper;
            assert_eq!(state.local_stt_provider.read().await.is_some(), whisper);
            assert_eq!(
                state.stt_providers.lock().await.as_ref().unwrap().name(),
                if whisper { "local" } else { "cohere-local" }
            );
        }
    }

    /// The remote engine choice belongs to the server it was made for.
    /// Pairing (possibly to a different office) and unpairing both reset it,
    /// so a stale `cohere` preference is never carried to a server that was
    /// never asked what it has.
    #[tokio::test]
    async fn pair_and_unpair_reset_the_remote_engine_choice() {
        use medical_core::types::settings::LocalSttEngine;
        let _guard = test_app_data_guard().await;
        let _strings = crate::testutil::StringSecretMockGuard::empty();
        let (_server, srv_port) = office_server(&["Qwen-4B"]).await;
        let state = client_state(srv_port, "omlx", "default").await;
        let save_engine = |engine: Option<LocalSttEngine>| {
            let conn = state.db.conn().unwrap();
            let mut config = SettingsRepo::load_config(&conn).unwrap();
            config.stt_remote_engine = engine;
            SettingsRepo::save_config(&conn, &config).unwrap();
        };

        save_engine(Some(LocalSttEngine::Cohere));
        pair_with_server_inner(
            &state,
            Some("127.0.0.1".into()),
            None,
            ports(srv_port, None, Some(srv_port)),
            "123456".into(),
            "Room-6".into(),
        )
        .await
        .expect("pair succeeds");
        assert_eq!(
            load_cfg(&state).await.stt_remote_engine,
            None,
            "a fresh pairing follows the newly paired server's own engine"
        );

        save_engine(Some(LocalSttEngine::Cohere));
        unpair_inner(&state).await.expect("unpair succeeds");
        assert_eq!(
            load_cfg(&state).await.stt_remote_engine,
            None,
            "an unpaired client must not send an engine header anywhere"
        );
    }

    /// The live provider must follow the pairing's reset preference — never
    /// the engine saved for the previous server. It is built from the config
    /// the pair flow publishes, so that config must already be the final one.
    #[tokio::test]
    async fn paired_provider_never_requests_the_previous_servers_engine() {
        use medical_core::traits::SttProvider;
        use medical_core::types::settings::LocalSttEngine;
        use medical_core::types::stt::{AudioData, SttConfig};
        use tokio_util::sync::CancellationToken;
        use wiremock::matchers::header_exists;
        let _guard = test_app_data_guard().await;
        let _strings = crate::testutil::StringSecretMockGuard::empty();
        let (_server, srv_port) = office_server(&["Qwen-4B"]).await;
        // The office's STT proxy: any engine header is refused as the stale
        // choice it would be; a headerless request succeeds.
        let stt = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/audio/transcriptions"))
            .and(header_exists("x-ferriscribe-stt-engine"))
            .respond_with(ResponseTemplate::new(400))
            .mount(&stt)
            .await;
        Mock::given(method("POST"))
            .and(path("/v1/audio/transcriptions"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"text": "ok", "segments": []})),
            )
            .expect(1)
            .mount(&stt)
            .await;
        let state = client_state(srv_port, "omlx", "default").await;
        {
            let conn = state.db.conn().unwrap();
            let mut config = SettingsRepo::load_config(&conn).unwrap();
            config.stt_remote_engine = Some(LocalSttEngine::Cohere);
            SettingsRepo::save_config(&conn, &config).unwrap();
        }
        let mut advertised = ports(srv_port, None, Some(srv_port));
        advertised.whisper = stt.address().port();

        pair_with_server_inner(
            &state,
            Some("127.0.0.1".into()),
            None,
            advertised,
            "123456".into(),
            "Room-6".into(),
        )
        .await
        .expect("pair succeeds");

        assert_eq!(load_cfg(&state).await.stt_remote_engine, None);
        let provider = state
            .remote_stt_provider
            .read()
            .await
            .clone()
            .expect("remote provider published by pairing");
        provider
            .transcribe(
                AudioData {
                    samples: vec![0.0; 16_000],
                    sample_rate: 16_000,
                    channels: 1,
                },
                SttConfig::default(),
                CancellationToken::new(),
            )
            .await
            .expect("the freshly paired provider sends no stale engine header");

        // And directly on the wire: the one transcription request carried no
        // engine selection at all.
        let requests = stt.received_requests().await.expect("recorded requests");
        let posted = requests
            .iter()
            .find(|request| request.url.path() == "/v1/audio/transcriptions")
            .expect("the transcription request");
        assert!(
            !posted.headers.contains_key("x-ferriscribe-stt-engine"),
            "a fresh pairing must not request the previous server's engine"
        );
    }

    /// Unpair deletes the bearer from the string-secret mock (never the
    /// real keychain), removes the paired-connection file, and resets the
    /// per-service slots. Idempotent second call.
    #[tokio::test]
    async fn unpair_deletes_bearer_via_mock_and_is_idempotent() {
        let _guard = test_app_data_guard().await;
        let (_server, srv_port) = office_server(&["Qwen-4B"]).await;
        let state = client_state(srv_port, "omlx", "default").await;

        let _strings = crate::testutil::StringSecretMockGuard::empty();
        pair_with_server_inner(
            &state,
            Some("127.0.0.1".into()),
            None,
            ports(srv_port, None, Some(srv_port)),
            "123456".into(),
            "Test Client".into(),
        )
        .await
        .expect("pair succeeds");
        assert!(
            paired_connection_path().expect("path").exists(),
            "precondition: paired file exists"
        );
        assert_eq!(
            crate::state::load_sharing_bearer(),
            Some(FIXTURE_TOKEN.into())
        );

        unpair_inner(&state).await.expect("unpair succeeds");
        assert_eq!(
            crate::state::load_sharing_bearer(),
            None,
            "bearer must be deleted from the mock on unpair"
        );
        assert!(
            !paired_connection_path().expect("path").exists(),
            "paired-connection file must be removed"
        );
        assert_eq!(
            state.keys.get_key("omlx_api_key").expect("key read"),
            None,
            "per-service slot must be cleared"
        );

        // Idempotent: unpairing an already-unpaired client succeeds.
        unpair_inner(&state)
            .await
            .expect("second unpair is a no-op");
    }

    /// Unpair must evict live AI endpoints & pairing bearers immediately (not
    /// leave stale RemoteEndpoints in `state.ai_providers` or typed handles).
    #[tokio::test]
    async fn unpair_evicts_live_ai_providers_and_bearers_immediately() {
        let _guard = test_app_data_guard().await;
        let _strings = crate::testutil::StringSecretMockGuard::empty();
        let (_server, srv_port) = office_server(&["Qwen-4B"]).await;
        let state = client_state(srv_port, "omlx", "Qwen-4B").await;
        // Also populate live typed handles through init_ai_providers so we
        // test the exact production layout.
        let paired_ep = medical_core::types::RemoteEndpoint {
            lan: Some("127.0.0.1".into()),
            tailscale: None,
            port: srv_port,
            bearer: Some(FIXTURE_TOKEN.into()),
            tls_fingerprint: None,
        };
        let cfg = load_cfg(&state).await;
        let mut handles = crate::state::init_ai_providers(
            &cfg,
            Some(&state.keys),
            Some(paired_ep.clone()),
            Some(paired_ep.clone()),
            Some(paired_ep),
        );
        handles.registry.set_active("omlx");
        {
            let mutation = medical_stt_providers::models::cohere_settings_lock().await;
            crate::commands::providers::publish_ai_locked(&state, handles, &mutation).await;
        }
        let before = crate::commands::providers::capture_active_ai_dispatch(&state)
            .await
            .unwrap()
            .bound
            .expect("bound before unpair");
        assert!(before.target_endpoint().is_some());
        assert_eq!(before.bearer(), Some(FIXTURE_TOKEN));

        let gen_before = state
            .ai_generation
            .load(std::sync::atomic::Ordering::SeqCst);

        unpair_inner(&state).await.expect("unpair succeeds");

        assert!(
            state
                .ai_generation
                .load(std::sync::atomic::Ordering::SeqCst)
                > gen_before,
            "unpair must bump ai_generation"
        );
        let after = crate::commands::providers::capture_active_ai_dispatch(&state)
            .await
            .unwrap()
            .bound
            .expect("bound local provider after unpair");
        assert!(
            after.target_endpoint().is_none(),
            "paired RemoteEndpoint must be cleared from live AI provider on unpair"
        );
        assert!(
            !after.has_bearer(),
            "pairing bearer must be evicted from live AI provider on unpair"
        );
        assert_eq!(after.static_origin_url(), "http://localhost:8000");

        let ollama = state
            .ollama_provider
            .read()
            .await
            .clone()
            .unwrap()
            .bound()
            .await;
        assert!(ollama.target_endpoint().is_none() && !ollama.has_bearer());
        let lmstudio = state
            .lmstudio_provider
            .read()
            .await
            .clone()
            .unwrap()
            .bound()
            .await;
        assert!(lmstudio.target_endpoint().is_none() && !lmstudio.has_bearer());
    }

    /// `pair_with_server` auto-adopts `server_defaults.default_ocr_model` when
    /// explicitly set on the server, offered by the chosen provider, and the
    /// client's current `ocr_model` is unset or stale; preserves a valid saved
    /// `ocr_model` and ignores an unoffered `default_ocr_model`.
    #[tokio::test]
    async fn pair_adopts_server_default_ocr_model_when_unset_or_stale() {
        let _guard = test_app_data_guard().await;
        let _strings = crate::testutil::StringSecretMockGuard::empty();
        let (_server, srv_port) = office_server_advertising(
            serde_json::json!([
                { "id": "GLM-OCR-bf16", "model_type": "vlm" },
                { "id": "Alt-OCR-vlm", "model_type": "vlm" },
                { "id": OMLX_CLINICAL_MODEL, "model_type": "llm" },
            ]),
            serde_json::json!({
                "default_ai_provider": "omlx",
                "default_ai_model": OMLX_CLINICAL_MODEL,
                "default_ocr_model": "GLM-OCR-bf16",
            }),
        )
        .await;

        // 1. Unset ocr_model -> adopts GLM-OCR-bf16.
        let state = client_state(srv_port, "omlx", OMLX_CLINICAL_MODEL).await;
        pair_with_server_inner(
            &state,
            Some("127.0.0.1".into()),
            None,
            ports(srv_port, None, Some(srv_port)),
            "123456".into(),
            "Room-6".into(),
        )
        .await
        .expect("pair unset");
        assert_eq!(
            load_cfg(&state).await.ocr_model.as_deref(),
            Some("GLM-OCR-bf16")
        );

        // 2. Stale ocr_model (not offered) -> adopts GLM-OCR-bf16.
        {
            let conn = state.db.conn().unwrap();
            let mut cfg = SettingsRepo::load_config(&conn).unwrap();
            cfg.ocr_model = Some("old-missing-ocr".into());
            SettingsRepo::save_config(&conn, &cfg).unwrap();
        }
        pair_with_server_inner(
            &state,
            Some("127.0.0.1".into()),
            None,
            ports(srv_port, None, Some(srv_port)),
            "123456".into(),
            "Room-6".into(),
        )
        .await
        .expect("pair stale");
        assert_eq!(
            load_cfg(&state).await.ocr_model.as_deref(),
            Some("GLM-OCR-bf16")
        );

        // 3. Valid offered ocr_model -> preserved!
        {
            let conn = state.db.conn().unwrap();
            let mut cfg = SettingsRepo::load_config(&conn).unwrap();
            cfg.ocr_model = Some("Alt-OCR-vlm".into());
            SettingsRepo::save_config(&conn, &cfg).unwrap();
        }
        pair_with_server_inner(
            &state,
            Some("127.0.0.1".into()),
            None,
            ports(srv_port, None, Some(srv_port)),
            "123456".into(),
            "Room-6".into(),
        )
        .await
        .expect("pair valid saved");
        assert_eq!(
            load_cfg(&state).await.ocr_model.as_deref(),
            Some("Alt-OCR-vlm")
        );

        // 4. Server default_ocr_model NOT offered by provider -> untouched.
        assert_eq!(
            refreshed_ocr_model(None, &["Qwen3-32B".into()], Some("Missing-OCR")),
            None
        );
    }

    /// `pair_with_server` auto-adopts `server_defaults.default_translation_model`
    /// when offered & non-specialized and client's current override is unset or
    /// stale; preserves a valid saved override, ignores specialized/unoffered
    /// defaults, and clears a stale override when no server default applies.
    #[tokio::test]
    async fn pair_adopts_server_default_translation_model_and_clears_stale() {
        let _guard = test_app_data_guard().await;
        let _strings = crate::testutil::StringSecretMockGuard::empty();
        let (_server, srv_port) = office_server_advertising(
            serde_json::json!([
                { "id": "GLM-OCR-bf16", "model_type": "vlm" },
                { "id": "Qwen3-4B", "model_type": "llm" },
                { "id": "Alt-Chat-4B", "model_type": "llm" },
                { "id": OMLX_CLINICAL_MODEL, "model_type": "llm" },
            ]),
            serde_json::json!({
                "default_ai_provider": "omlx",
                "default_ai_model": OMLX_CLINICAL_MODEL,
                "default_translation_model": "Qwen3-4B",
            }),
        )
        .await;

        // 1. Unset translation_model -> adopts Qwen3-4B.
        let state = client_state(srv_port, "omlx", OMLX_CLINICAL_MODEL).await;
        pair_with_server_inner(
            &state,
            Some("127.0.0.1".into()),
            None,
            ports(srv_port, None, Some(srv_port)),
            "123456".into(),
            "Room-7".into(),
        )
        .await
        .expect("pair unset");
        assert_eq!(
            load_cfg(&state).await.translation_model.as_deref(),
            Some("Qwen3-4B")
        );

        // 2. Stale translation_model (not offered) -> adopts Qwen3-4B.
        {
            let conn = state.db.conn().unwrap();
            let mut cfg = SettingsRepo::load_config(&conn).unwrap();
            cfg.translation_model = Some("old-missing-tr".into());
            SettingsRepo::save_config(&conn, &cfg).unwrap();
        }
        pair_with_server_inner(
            &state,
            Some("127.0.0.1".into()),
            None,
            ports(srv_port, None, Some(srv_port)),
            "123456".into(),
            "Room-7".into(),
        )
        .await
        .expect("pair stale");
        assert_eq!(
            load_cfg(&state).await.translation_model.as_deref(),
            Some("Qwen3-4B")
        );

        // 3. Valid offered non-specialized translation_model -> preserved!
        {
            let conn = state.db.conn().unwrap();
            let mut cfg = SettingsRepo::load_config(&conn).unwrap();
            cfg.translation_model = Some("Alt-Chat-4B".into());
            SettingsRepo::save_config(&conn, &cfg).unwrap();
        }
        pair_with_server_inner(
            &state,
            Some("127.0.0.1".into()),
            None,
            ports(srv_port, None, Some(srv_port)),
            "123456".into(),
            "Room-7".into(),
        )
        .await
        .expect("pair valid saved");
        assert_eq!(
            load_cfg(&state).await.translation_model.as_deref(),
            Some("Alt-Chat-4B")
        );

        // 4. Pure helper edge cases: unoffered/specialized server default ignored,
        //    stale client override cleared when no valid server default exists.
        assert_eq!(
            refreshed_translation_model(None, &["Qwen3-32B".into()], Some("Missing-TR")),
            None
        );
        assert_eq!(
            refreshed_translation_model(
                None,
                &["GLM-OCR-bf16".into(), "Qwen3-32B".into()],
                Some("GLM-OCR-bf16")
            ),
            None
        );
        assert_eq!(
            refreshed_translation_model(Some("stale-local"), &["Qwen3-32B".into()], None),
            Some(None)
        );
    }

    #[tokio::test]
    async fn pair_rejects_public_endpoint_before_handshake() {
        let _guard = test_app_data_guard().await;
        let _strings = crate::testutil::StringSecretMockGuard::empty();
        if let Ok(path) = paired_connection_path() {
            let _ = std::fs::remove_file(path);
        }
        let (_server, srv_port) = office_server(&["Qwen-4B"]).await;
        let state = client_state(srv_port, "omlx", "Qwen-4B").await;

        // Public LAN host must be rejected before any HTTP request or Phase 2 write.
        let err = pair_with_server_inner(
            &state,
            Some("8.8.8.8".into()),
            None,
            ports(srv_port, None, Some(srv_port)),
            "123456".into(),
            "Room-1".into(),
        )
        .await
        .expect_err("public LAN host must be rejected pre-handshake");
        assert!(
            matches!(err, AppError::InvalidEndpoint { .. }),
            "expected InvalidEndpoint, got {err:?}"
        );
        assert!(
            crate::state::load_paired_connection_offload()
                .await
                .is_none(),
            "no pairing metadata may be written when pre-handshake validation fails"
        );
        assert!(
            crate::state::load_sharing_bearer_offload().await.is_none(),
            "no bearer may be written when pre-handshake validation fails"
        );

        // Public Tailscale fallback host alongside valid LAN host must ALSO be rejected.
        let err = pair_with_server_inner(
            &state,
            Some("127.0.0.1".into()),
            Some("8.8.8.8".into()),
            ports(srv_port, None, Some(srv_port)),
            "123456".into(),
            "Room-1".into(),
        )
        .await
        .expect_err("public Tailscale host must be rejected pre-handshake");
        assert!(
            matches!(err, AppError::InvalidEndpoint { .. }),
            "expected InvalidEndpoint, got {err:?}"
        );
    }

    #[tokio::test]
    async fn pair_rolls_back_phase2_state_on_downstream_failure_and_stamps_onboarding() {
        let _guard = test_app_data_guard().await;
        let _strings = crate::testutil::StringSecretMockGuard::empty();
        if let Ok(path) = paired_connection_path() {
            let _ = std::fs::remove_file(path);
        }
        let (_server, srv_port) = office_server(&["Qwen-4B"]).await;
        let state = client_state(srv_port, "omlx", "Qwen-4B").await;

        // 1. Fresh pair fails in Phase 4 (settings write aborted by SQLite trigger):
        //    Phase 2 metadata file and keychain bearer MUST be rolled back to absent.
        {
            let conn = state.db.conn().unwrap();
            conn.execute_batch(
                "CREATE TRIGGER fail_settings_write
                 BEFORE UPDATE ON settings
                 BEGIN
                     SELECT RAISE(ABORT, 'injected phase 4 db failure');
                 END;",
            )
            .unwrap();
        }

        let err = pair_with_server_inner(
            &state,
            Some("127.0.0.1".into()),
            None,
            ports(srv_port, None, Some(srv_port)),
            "123456".into(),
            "Room-Fail".into(),
        )
        .await
        .expect_err("Phase 4 failure must bubble up");
        assert!(err.to_string().contains("injected phase 4 db failure"));
        assert!(
            crate::state::load_paired_connection_offload()
                .await
                .is_none(),
            "Phase 2 metadata must be rolled back on Phase 4 failure"
        );
        assert!(
            crate::state::load_sharing_bearer_offload().await.is_none(),
            "Phase 2 keychain bearer must be rolled back on Phase 4 failure"
        );

        // 2. Re-pair with an existing prior pairing: on failure, the PRIOR metadata
        //    and PRIOR bearer must be restored intact.
        let prior_conn = PairedConnection {
            lan: Some("192.168.1.20".into()),
            tailscale: None,
            ports: ports(9999, None, None),
            label: "Old-Server".into(),
            tls_fingerprint: None,
        };
        store_sharing_bearer("prior-bearer-token").unwrap();
        persist_connection_metadata(&prior_conn).unwrap();

        let _ = pair_with_server_inner(
            &state,
            Some("127.0.0.1".into()),
            None,
            ports(srv_port, None, Some(srv_port)),
            "123456".into(),
            "Room-Fail-2".into(),
        )
        .await
        .expect_err("re-pair Phase 4 failure must bubble up");
        assert_eq!(
            crate::state::load_paired_connection_offload().await,
            Some(prior_conn),
            "prior pairing metadata must be restored on rollback"
        );
        assert_eq!(
            crate::state::load_sharing_bearer_offload().await.as_deref(),
            Some("prior-bearer-token"),
            "prior bearer must be restored on rollback"
        );

        // 3. Remove the trigger and pair successfully while onboarding_completed=false:
        //    verify `onboarding_started` sentinel is stamped atomically.
        {
            let conn = state.db.conn().unwrap();
            conn.execute_batch("DROP TRIGGER fail_settings_write;")
                .unwrap();
        }
        pair_with_server_inner(
            &state,
            Some("127.0.0.1".into()),
            None,
            ports(srv_port, None, Some(srv_port)),
            "123456".into(),
            "Room-OK".into(),
        )
        .await
        .expect("pair succeeds after trigger removed");
        let conn = state.db.conn().unwrap();
        assert_eq!(
            SettingsRepo::get(&conn, "onboarding_started")
                .unwrap()
                .as_deref(),
            Some("1"),
            "pairing while !onboarding_completed must stamp onboarding_started"
        );
        if let Ok(path) = paired_connection_path() {
            let _ = std::fs::remove_file(path);
        }
    }

    /// Regression test (P0-2): `backfill_tailscale` must authenticate against
    /// `/v1/info` with the paired bearer, refuse redirects, reject any
    /// non-Tailscale host, accept valid Tailscale names, and refuse to
    /// resurrect `sharing-paired.json` if unpaired during the probe.
    #[tokio::test]
    async fn backfill_tailscale_requires_auth_no_redirect_valid_tailscale_and_no_resurrect() {
        let _guard = test_app_data_guard().await;
        let _strings = crate::testutil::StringSecretMockGuard::empty();
        if let Ok(path) = paired_connection_path() {
            let _ = std::fs::remove_file(path);
        }

        let make_conn = |port: u16| PairedConnection {
            lan: Some("127.0.0.1".into()),
            tailscale: None,
            ports: PairPorts {
                ollama: 11435,
                whisper: 8081,
                pairing: port,
                lmstudio: None,
                omlx: None,
                vocab: Some(11437),
            },
            label: "Office".into(),
            tls_fingerprint: None,
        };

        // 1. Redirect response must NOT be followed.
        let redirect_target = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/info"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "tailscale": "clinic.tail-abc.ts.net"
            })))
            .mount(&redirect_target)
            .await;

        let server = MockServer::start().await;
        let port = server.address().port();
        Mock::given(method("GET"))
            .and(path("/v1/info"))
            .respond_with(
                ResponseTemplate::new(302)
                    .insert_header("location", format!("{}/v1/info", redirect_target.uri())),
            )
            .mount(&server)
            .await;

        store_sharing_bearer("valid-bearer").unwrap();
        persist_connection_metadata(&make_conn(port)).unwrap();
        backfill_tailscale().await.unwrap();
        assert_eq!(
            crate::state::load_paired_connection_offload()
                .await
                .and_then(|c| c.tailscale),
            None,
            "redirect response must not backfill tailscale"
        );

        // 2. Non-Tailscale (attacker public domain / LAN / delimiter spoof) must be rejected.
        for bad_host in [
            "attacker.example.com",
            "192.168.1.99",
            "attacker.example.com\\x.ts.net",
        ] {
            let bad_srv = MockServer::start().await;
            Mock::given(method("GET"))
                .and(path("/v1/info"))
                .and(wiremock::matchers::header(
                    "authorization",
                    "Bearer valid-bearer",
                ))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "tailscale": bad_host
                })))
                .mount(&bad_srv)
                .await;
            persist_connection_metadata(&make_conn(bad_srv.address().port())).unwrap();
            backfill_tailscale().await.unwrap();
            assert_eq!(
                crate::state::load_paired_connection_offload()
                    .await
                    .and_then(|c| c.tailscale),
                None,
                "non-Tailscale host {bad_host:?} must be rejected"
            );
        }

        // 3. Valid Tailscale host on authenticated /v1/info persists atomically.
        let good_srv = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/info"))
            .and(wiremock::matchers::header(
                "authorization",
                "Bearer valid-bearer",
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "tailscale": "clinic.tail-abc.ts.net"
            })))
            .mount(&good_srv)
            .await;
        persist_connection_metadata(&make_conn(good_srv.address().port())).unwrap();
        backfill_tailscale().await.unwrap();
        assert_eq!(
            crate::state::load_paired_connection_offload()
                .await
                .and_then(|c| c.tailscale)
                .as_deref(),
            Some("clinic.tail-abc.ts.net"),
            "valid Tailscale name from authenticated /v1/info must persist"
        );

        // 4. Unpair during in-flight probe must NOT resurrect sharing-paired.json.
        let slow_srv = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/info"))
            .and(wiremock::matchers::header(
                "authorization",
                "Bearer valid-bearer",
            ))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_delay(std::time::Duration::from_millis(150))
                    .set_body_json(serde_json::json!({
                        "tailscale": "clinic.tail-abc.ts.net"
                    })),
            )
            .mount(&slow_srv)
            .await;
        persist_connection_metadata(&make_conn(slow_srv.address().port())).unwrap();
        let path_to_remove = paired_connection_path().unwrap();
        let probe_task = tokio::spawn(backfill_tailscale());
        tokio::time::sleep(std::time::Duration::from_millis(40)).await;
        let _ = std::fs::remove_file(&path_to_remove);
        probe_task.await.unwrap().unwrap();
        assert!(
            crate::state::load_paired_connection_offload()
                .await
                .is_none(),
            "backfill must not resurrect sharing-paired.json removed by unpair"
        );
    }

    /// Regression test (P2-18a): if Phase 6 fails after Phase 3 (live AI
    /// endpoints) and Phase 4 (`stt_mode = Remote` + live remote STT),
    /// `pair_with_server_inner` must roll back `stt_mode` and live AI/STT
    /// providers so the running app does not stay pointed at the failed server.
    #[tokio::test]
    async fn pair_phase6_failure_rolls_back_live_providers_and_stt_mode() {
        let _guard = test_app_data_guard().await;
        let _strings = crate::testutil::StringSecretMockGuard::empty();
        if let Ok(path) = paired_connection_path() {
            let _ = std::fs::remove_file(path);
        }
        let (_server, srv_port) = office_server(&["Qwen-4B"]).await;
        let state = client_state(srv_port, "omlx", "Qwen-4B").await;
        // Start in Local STT mode with no remote STT provider.
        assert_eq!(
            crate::commands::load_app_config(&state.db, "test")
                .await
                .unwrap()
                .stt_mode,
            medical_core::types::settings::SttMode::Local
        );
        assert!(state.remote_stt_provider.read().await.is_none());

        // Let Phase 4 succeed (writes `stt_mode = "remote"` into the
        // `app_config` JSON row), then fail Phase 6 when `apply_paired_settings`
        // writes `"stt_remote_host":"127.0.0.1"`.
        {
            let conn = state.db.conn().unwrap();
            conn.execute_batch(
                "CREATE TRIGGER fail_phase6_only
                 BEFORE UPDATE ON settings
                 WHEN NEW.value LIKE '%\"stt_remote_host\":\"127.0.0.1\"%'
                 BEGIN
                     SELECT RAISE(ABORT, 'injected phase 6 db failure');
                 END;",
            )
            .unwrap();
        }

        let err = pair_with_server_inner(
            &state,
            Some("127.0.0.1".into()),
            None,
            ports(srv_port, None, Some(srv_port)),
            "123456".into(),
            "Room-Phase6-Fail".into(),
        )
        .await
        .expect_err("Phase 6 failure must bubble up");
        assert!(err.to_string().contains("injected phase 6 db failure"));

        // `stt_mode` must be restored to Local, live remote STT must be cleared,
        // and live AI providers must no longer carry the failed server's bearer.
        let cfg = crate::commands::load_app_config(&state.db, "test")
            .await
            .unwrap();
        assert_eq!(
            cfg.stt_mode,
            medical_core::types::settings::SttMode::Local,
            "Phase 6 rollback must restore prior stt_mode"
        );
        assert!(
            state.remote_stt_provider.read().await.is_none(),
            "Phase 6 rollback must clear live remote STT provider"
        );
        assert!(
            state.keys.get_key("ollama_api_key").unwrap().is_none(),
            "Phase 6 rollback must revert mirrored per-service keys"
        );
        if let Ok(path) = paired_connection_path() {
            let _ = std::fs::remove_file(path);
        }
    }

    #[tokio::test]
    async fn pair_and_unpair_invalidate_and_populate_pairing_cache_without_redundant_reads() {
        let _guard = test_app_data_guard().await;
        let _strings = crate::testutil::StringSecretMockGuard::empty();
        if let Ok(path) = paired_connection_path() {
            let _ = std::fs::remove_file(path);
        }
        crate::state::invalidate_pairing_cache();

        let srv = MockServer::start().await;
        let srv_port = srv.address().port();
        Mock::given(method("POST"))
            .and(path("/pair/enroll"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({ "token": "fresh-pair-token" })),
            )
            .mount(&srv)
            .await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({ "data": [{"id": "qwen3-8b"}] })),
            )
            .mount(&srv)
            .await;

        let state = client_state(srv_port, "omlx", "qwen3-8b").await;
        // Prime cache with unpaired state first.
        assert!(state.pairing_cache.load_paired_connection().await.is_none());

        pair_with_server_inner(
            &state,
            Some("127.0.0.1".into()),
            None,
            ports(srv_port, None, Some(srv_port)),
            "123456".into(),
            "Cache-Test-Room".into(),
        )
        .await
        .expect("pair should succeed");

        let paired_misses_after_pair = state.pairing_cache.paired_miss_count();
        let bearer_misses_after_pair = state.pairing_cache.bearer_miss_count();
        let conn = state
            .pairing_cache
            .load_paired_connection()
            .await
            .expect("cache must reflect new pairing after pair_with_server_inner");
        assert_eq!(conn.label, "Cache-Test-Room");
        assert_eq!(
            state.pairing_cache.load_paired_connection().await,
            Some(conn)
        );
        assert_eq!(
            state.pairing_cache.paired_miss_count(),
            paired_misses_after_pair + 1,
            "second paired-connection read after pair must hit AppState::pairing_cache"
        );
        assert_eq!(
            state.pairing_cache.load_sharing_bearer().await.as_deref(),
            Some("fresh-pair-token")
        );
        // Repeated reads hit cache without additional OS Keychain reads.
        assert_eq!(
            state.pairing_cache.load_sharing_bearer().await.as_deref(),
            Some("fresh-pair-token")
        );
        assert_eq!(
            state.pairing_cache.bearer_miss_count(),
            bearer_misses_after_pair + 1,
            "second bearer read after pair must hit AppState::pairing_cache"
        );

        unpair_inner(&state).await.expect("unpair should succeed");
        assert!(
            state.pairing_cache.load_paired_connection().await.is_none(),
            "unpair must invalidate cached PairedConnection"
        );
        assert!(
            state.pairing_cache.load_sharing_bearer().await.is_none(),
            "unpair must invalidate cached bearer token"
        );
        assert_eq!(
            state.pairing_cache.paired_miss_count(),
            paired_misses_after_pair + 2,
            "unpair must invalidate paired metadata cache"
        );
        assert_eq!(
            state.pairing_cache.bearer_miss_count(),
            bearer_misses_after_pair + 2,
            "unpair must invalidate bearer cache"
        );
    }

    /// Regression test (#85.4): `rollback_pair_mutation` must:
    /// 1. Not touch per-service keys when `revert_service_keys == false` (Phase 3/4).
    /// 2. Skip any slot whose pre-pair snapshot was `Err(_)` (never delete user API keys).
    /// 3. Resolve `prior_eps` via `owned_paired_endpoints` so custom provider
    ///    overrides (e.g., custom Ollama host/port/key) are preserved instead of
    ///    being forcibly re-routed onto the prior paired server's proxies.
    #[tokio::test]
    async fn rollback_pair_mutation_preserves_unreadable_keys_and_custom_provider_overrides() {
        use medical_core::traits::AiProvider;
        let _guard = test_app_data_guard().await;
        let _strings = crate::testutil::StringSecretMockGuard::empty();
        if let Ok(path) = paired_connection_path() {
            let _ = std::fs::remove_file(path);
        }

        // Mock "Server A" (prior paired server) vs "Custom Ollama" (user override).
        let server_a = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .and(wiremock::matchers::header(
                "authorization",
                "Bearer server-a-token",
            ))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({ "data": [{"id": "server-a-omlx"}] })),
            )
            .mount(&server_a)
            .await;

        let custom_ollama = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .and(wiremock::matchers::header(
                "authorization",
                "Bearer custom-ollama-secret",
            ))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({ "data": [{"id": "custom-llama"}] })),
            )
            .expect(1)
            .mount(&custom_ollama)
            .await;

        let mut prior_cfg = medical_core::types::settings::AppConfig::default();
        prior_cfg.ai_provider = "omlx".into();
        prior_cfg.ai_model = "server-a-omlx".into();
        // oMLX is owned by Server A; Ollama is a custom user override.
        prior_cfg.omlx_host = "127.0.0.1".into();
        prior_cfg.omlx_port = server_a.address().port();
        prior_cfg.ollama_host = "127.0.0.1".into();
        prior_cfg.ollama_port = custom_ollama.address().port();

        let (state, _) =
            crate::commands::generation::test_helpers::build_test_state_with_recording(
                prior_cfg.clone(),
                "synthetic",
            )
            .await;
        state
            .keys
            .store_key("ollama_api_key", "custom-ollama-secret")
            .unwrap();
        state
            .keys
            .store_key("omlx_api_key", "server-a-token")
            .unwrap();
        state
            .keys
            .store_key("lmstudio_api_key", "mutated-phase6-key")
            .unwrap();

        let prior_conn = PairedConnection {
            lan: Some("127.0.0.1".into()),
            tailscale: None,
            ports: PairPorts {
                ollama: server_a.address().port(),
                whisper: 8081,
                pairing: server_a.address().port(),
                lmstudio: None,
                omlx: Some(server_a.address().port()),
                vocab: None,
            },
            label: "Server-A".into(),
            tls_fingerprint: None,
        };

        let mutation =
            std::sync::Arc::new(medical_stt_providers::models::cohere_settings_lock().await);

        // Case 1: Phase 3/4 rollback (`revert_service_keys = false`) must NOT
        // remove existing keys even if their snapshot had `Ok(None)` or `Err(_)`.
        let phase3_snapshot: [(&'static str, Result<Option<String>, String>); 4] = [
            ("stt_remote_api_key", Ok(None)),
            ("ollama_api_key", Ok(None)),
            ("lmstudio_api_key", Ok(None)),
            ("omlx_api_key", Ok(None)),
        ];
        rollback_pair_mutation(
            &state,
            &mutation,
            Some(&prior_conn),
            Some("server-a-token"),
            &prior_cfg,
            &phase3_snapshot,
            false,
            false,
        )
        .await;
        assert_eq!(
            state.keys.get_key("ollama_api_key").unwrap().as_deref(),
            Some("custom-ollama-secret"),
            "Phase 3/4 rollback must not mutate per-service keys"
        );
        assert_eq!(
            state.keys.get_key("lmstudio_api_key").unwrap().as_deref(),
            Some("mutated-phase6-key")
        );

        // Case 2: Phase 6 rollback (`revert_service_keys = true`):
        // - `ollama_api_key` snapshot was `Err` -> MUST be left untouched!
        // - `lmstudio_api_key` snapshot was `Ok(None)` -> removed cleanly.
        // - `omlx_api_key` snapshot was `Ok(Some("server-a-token"))` -> restored.
        let phase6_snapshot: [(&'static str, Result<Option<String>, String>); 4] = [
            ("stt_remote_api_key", Ok(None)),
            (
                "ollama_api_key",
                Err("transient keychain read error".into()),
            ),
            ("lmstudio_api_key", Ok(None)),
            ("omlx_api_key", Ok(Some("server-a-token".into()))),
        ];
        rollback_pair_mutation(
            &state,
            &mutation,
            Some(&prior_conn),
            Some("server-a-token"),
            &prior_cfg,
            &phase6_snapshot,
            false,
            true,
        )
        .await;

        assert_eq!(
            state.keys.get_key("ollama_api_key").unwrap().as_deref(),
            Some("custom-ollama-secret"),
            "Err(_) snapshot must never delete an existing user API key"
        );
        assert_eq!(
            state.keys.get_key("lmstudio_api_key").unwrap(),
            None,
            "Ok(None) snapshot on Phase 6 rollback removes newly-written key"
        );
        assert_eq!(
            state.keys.get_key("omlx_api_key").unwrap().as_deref(),
            Some("server-a-token")
        );

        // Live Ollama provider must still hit the user's custom Ollama server
        // with `custom-ollama-secret` (NOT Server A's proxy!).
        let ollama = state
            .ollama_provider
            .read()
            .await
            .clone()
            .expect("ollama provider");
        let models = ollama
            .available_models()
            .await
            .expect("custom ollama must still be reachable after rollback");
        assert_eq!(models[0].id, "custom-llama");
        custom_ollama.verify().await;

        // Live oMLX provider (owned by Server A) must still route to Server A.
        let omlx = state
            .omlx_provider
            .read()
            .await
            .clone()
            .expect("omlx provider");
        let omlx_models = omlx
            .available_models()
            .await
            .expect("paired omlx must still route to Server A");
        assert_eq!(omlx_models[0].id, "server-a-omlx");

        if let Ok(path) = paired_connection_path() {
            let _ = std::fs::remove_file(path);
        }
    }

    /// Regression test (#85.6): `pairing_qr` must emit `tf=` when the Office
    /// Server has TLS enabled, and omit `tf=` in plaintext mode.
    #[test]
    fn format_pairing_qr_emits_tls_fingerprint_when_service_has_tls() {
        let dir = tempfile::tempdir().unwrap();
        let tls_svc = medical_sharing::SharingService::new(medical_sharing::SharingConfig {
            friendly_name: "TLS Clinic Server".into(),
            token_store_path: dir.path().join("tls-tokens.db"),
            token_store_key: [3u8; 32],
            tls_dir: Some(dir.path().join("tls")),
            ..Default::default()
        })
        .expect("init TLS service");
        let expected_fp = tls_svc
            .tls_fingerprint()
            .expect("TLS service has fingerprint")
            .to_string();

        let qr_tls =
            format_pairing_qr(&tls_svc, Some("192.168.1.50".into()), None, "654321".into());
        let decoded = medical_sharing::qr::decode_with_tls(&qr_tls).expect("decode TLS QR");
        assert_eq!(
            decoded.tls_fingerprint.as_deref(),
            Some(expected_fp.as_str())
        );
        assert_eq!(decoded.payload.host, "TLS Clinic Server");
        assert_eq!(decoded.payload.code, "654321");

        let plain_svc = medical_sharing::SharingService::new(medical_sharing::SharingConfig {
            friendly_name: "Plain Clinic Server".into(),
            token_store_path: dir.path().join("plain-tokens.db"),
            token_store_key: [4u8; 32],
            tls_dir: None,
            ..Default::default()
        })
        .expect("init plain service");
        let qr_plain = format_pairing_qr(
            &plain_svc,
            Some("192.168.1.50".into()),
            None,
            "111222".into(),
        );
        let decoded_plain =
            medical_sharing::qr::decode_with_tls(&qr_plain).expect("decode plain QR");
        assert_eq!(decoded_plain.tls_fingerprint, None);
    }

    #[tokio::test]
    async fn pair_with_server_inner_with_tls_wires_pinned_https_providers_and_backfill() {
        use axum::routing::{get, post};
        use axum::serve::ListenerExt as _;
        use medical_core::traits::AiProvider;
        use medical_sharing::tls::{TlsIdentity, TlsListener, build_tls_acceptor};

        let _guard = test_app_data_guard().await;
        let _strings = crate::testutil::StringSecretMockGuard::empty();
        if let Ok(path) = paired_connection_path() {
            let _ = std::fs::remove_file(path);
        }

        let identity = TlsIdentity::generate_ephemeral().expect("ephemeral tls identity");
        let fp = identity.fingerprint().to_string();
        let acceptor = build_tls_acceptor(&identity).expect("tls acceptor");

        let app = axum::Router::new()
            .route(
                "/pair/enroll",
                post(|| async {
                    axum::Json(serde_json::json!({
                        "token": "tls-tok-123",
                        "default_ai_provider": "ollama",
                        "default_ai_model": "llama3.1:8b"
                    }))
                }),
            )
            .route(
                "/v1/info",
                get(|| async {
                    axum::Json(serde_json::json!({
                        "host": "office-tls",
                        "version": "0.97.0",
                        "ports": {},
                        "tailscale": "office-tls.tailnet.ts.net"
                    }))
                }),
            )
            .route(
                "/api/tags",
                get(|headers: axum::http::HeaderMap| async move {
                    let ok = headers
                        .get(axum::http::header::AUTHORIZATION)
                        .and_then(|v| v.to_str().ok())
                        == Some("Bearer tls-tok-123");
                    if ok {
                        (
                            axum::http::StatusCode::OK,
                            axum::Json(
                                serde_json::json!({ "models": [{ "name": "llama3.1:8b" }] }),
                            ),
                        )
                    } else {
                        (
                            axum::http::StatusCode::UNAUTHORIZED,
                            axum::Json(serde_json::json!({})),
                        )
                    }
                }),
            )
            .route(
                "/v1/models",
                get(|headers: axum::http::HeaderMap| async move {
                    let ok = headers
                        .get(axum::http::header::AUTHORIZATION)
                        .and_then(|v| v.to_str().ok())
                        == Some("Bearer tls-tok-123");
                    if ok {
                        (
                            axum::http::StatusCode::OK,
                            axum::Json(serde_json::json!({ "data": [{ "id": "llama3.1:8b" }] })),
                        )
                    } else {
                        (
                            axum::http::StatusCode::UNAUTHORIZED,
                            axum::Json(serde_json::json!({})),
                        )
                    }
                }),
            );

        let tcp = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = tcp.local_addr().unwrap().port();
        let tls_listener = TlsListener::new(tcp, acceptor).unwrap().tap_io(|_| {});
        let server_task = tokio::spawn(async move {
            let _ = axum::serve(tls_listener, app).await;
        });

        let state = client_state(port, "ollama", "llama3.1:8b").await;
        // Seed a real live OllamaProvider (matching AppState::initialize) so
        // Phase 3 rewires it onto the pinned HTTPS RemoteEndpoint.
        let ollama_live = std::sync::Arc::new(
            medical_ai_providers::ollama::OllamaProvider::new(
                Some("http://127.0.0.1:11434"),
                false,
                None,
                Default::default(),
            )
            .expect("seed ollama provider"),
        );
        *state.ollama_provider.write().await = Some(std::sync::Arc::clone(&ollama_live));
        state.ai_providers.lock().await.register(ollama_live);
        let ports = medical_sharing::qr::PairPorts {
            ollama: port,
            whisper: port,
            pairing: port,
            lmstudio: None,
            omlx: None,
            vocab: Some(port),
        };

        // Mismatched pin must fail closed before storing credentials.
        let bad_fp = format!("sha256:{}", "ff".repeat(32));
        let err = pair_with_server_inner_with_tls(
            &state,
            Some("127.0.0.1".into()),
            None,
            ports.clone(),
            "123456".into(),
            "laptop".into(),
            Some(bad_fp),
        )
        .await
        .expect_err("mismatched TLS pin must fail pairing");
        assert!(!err.to_string().is_empty());

        // Matching pin succeeds end-to-end.
        pair_with_server_inner_with_tls(
            &state,
            Some("127.0.0.1".into()),
            None,
            ports,
            "123456".into(),
            "laptop".into(),
            Some(fp.clone()),
        )
        .await
        .expect("pinned HTTPS pair must succeed");

        let persisted = crate::state::load_paired_connection().expect("paired connection saved");
        assert_eq!(persisted.tls_fingerprint.as_deref(), Some(fp.as_str()));

        // Live Ollama provider uses pinned HTTPS and lists models.
        let ollama = state
            .ollama_provider
            .read()
            .await
            .clone()
            .expect("ollama provider wired");
        let models = ollama
            .available_models()
            .await
            .expect("pinned HTTPS available_models must succeed");
        assert_eq!(models[0].id, "llama3.1:8b");

        // probe_provider_proxy_with_tls succeeds over pinned HTTPS.
        let pinned_http = medical_core::tls_pin::build_pinned_reqwest_client(
            &fp,
            Some(std::time::Duration::from_secs(5)),
        )
        .unwrap();
        assert!(
            probe_provider_proxy_with_tls(
                &pinned_http,
                "127.0.0.1",
                port,
                "ollama",
                "tls-tok-123",
                true
            )
            .await
        );

        // backfill_tailscale authenticates over pinned HTTPS and persists tailscale DNS.
        backfill_tailscale()
            .await
            .expect("backfill_tailscale over pinned HTTPS must succeed");
        let backfilled = crate::state::load_paired_connection().expect("backfilled connection");
        assert_eq!(
            backfilled.tailscale.as_deref(),
            Some("office-tls.tailnet.ts.net")
        );
        assert_eq!(backfilled.tls_fingerprint.as_deref(), Some(fp.as_str()));

        server_task.abort();
        if let Ok(path) = paired_connection_path() {
            let _ = std::fs::remove_file(path);
        }
    }

    #[tokio::test]
    async fn unpair_inner_cancels_all_sse_subscribers() {
        let _guard = test_app_data_guard().await;
        let _strings = crate::testutil::StringSecretMockGuard::empty();
        let state = client_state(11436, "ollama", "llama3.1:8b").await;

        let content_tok = tokio_util::sync::CancellationToken::new();
        let condition_tok = tokio_util::sync::CancellationToken::new();
        let dict_tok = tokio_util::sync::CancellationToken::new();

        *state.content_sse_cancel.lock().unwrap() = Some(content_tok.clone());
        *state.condition_sse_cancel.lock().unwrap() = Some(condition_tok.clone());
        *state.dict_sse_cancel.lock().unwrap() = Some(dict_tok.clone());

        unpair_inner(&state).await.expect("unpair succeeds");

        assert!(
            content_tok.is_cancelled(),
            "unpair must cancel content SSE token"
        );
        assert!(
            condition_tok.is_cancelled(),
            "unpair must cancel condition SSE token"
        );
        assert!(dict_tok.is_cancelled(), "unpair must cancel dict SSE token");
        assert!(state.content_sse_cancel.lock().unwrap().is_none());
        assert!(state.condition_sse_cancel.lock().unwrap().is_none());
        assert!(state.dict_sse_cancel.lock().unwrap().is_none());
    }
}
