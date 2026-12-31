//! Tauri commands for condition chips ("Known conditions" quick-add presets).
//!
//! Dispatch model: condition-chip operations check two gates before routing
//! through the office server's HTTP API:
//!
//! 1. The `sync_condition_chips` opt-in setting must be enabled.
//! 2. This client must be paired with an office server that advertised a
//!    `vocab` port (which also hosts `/v1/condition-chips`).
//!
//! When both hold, list pulls from the server and merges locally, and
//! add/remove push the local state to the server in the background. When
//! either gate fails, operations run against the local SQLite repo only —
//! the feature is fully usable offline or unpaired.
//!
//! Writes (add/remove) always update the local DB first for instant UI
//! feedback, then fire a best-effort background sync push that does not
//! block the command's return. A failed push is retried implicitly on the
//! next `list` (which always pulls + merges when paired).

use std::sync::Arc;

use tracing::instrument;

use medical_core::error::{AppError, AppResult};
use medical_core::types::condition_chip::ConditionChip;

use crate::commands::sse_sync::{
    SseReconnectDecision, SseSubscriberConfig, start_sse_subscriber, vocab_port_sse_gate,
};
use crate::state::{self, AppState};

/// Returns `Some((conn, bearer))` when this client should route condition-chip
/// operations through the office server: the `sync_condition_chips` opt-in is
/// on AND the client is paired with a server that exposes the vocab/chips port.
///
/// Short-circuits on `sync_condition_chips == false`, absent pairing, and
/// absent `ports.vocab` BEFORE touching the OS keychain. Reads pairing
/// metadata and bearer through `pairing_cache` to avoid redundant disk reads
/// and keychain IPC on repeated calls.
async fn paired_conditions_target(
    db: &Arc<medical_db::Database>,
    pairing_cache: &Arc<state::PairingCache>,
) -> Option<(crate::commands::sharing::PairedConnection, String)> {
    // Gate 1: the user must opt in to condition-chip sync. Offload SQLite
    // read onto spawn_blocking so async workers never stall (P2-24).
    let config = crate::commands::load_app_config(db, "conditions")
        .await
        .ok()?;
    if !config.sync_condition_chips {
        return None;
    }
    // Gate 2: this client must be paired with a server that advertises the
    // vocab port (condition chips ride on the same port as the dictionary API).
    let conn = pairing_cache.load_paired_connection().await?;
    conn.ports.vocab?;
    let bearer = pairing_cache.load_sharing_bearer().await?;
    match vocab_port_sse_gate(config.sync_condition_chips, Some(conn), Some(bearer)) {
        SseReconnectDecision::Continue(conn, bearer) => Some((conn, bearer)),
        SseReconnectDecision::Stop => None,
    }
}

/// ISO 8601 UTC timestamp with millisecond precision, matching the format used
/// by [`medical_db::condition_chips`] rows.
fn now_iso() -> String {
    chrono::Utc::now()
        .format("%Y-%m-%dT%H:%M:%S%.3fZ")
        .to_string()
}

/// List active condition chips.
///
/// When paired + sync enabled, pull from the server and merge into the local
/// store (last-write-wins) so both sides converge, then return the resulting
/// active list. A remote failure logs a warning and falls back to the local
/// active list so the UI keeps working offline.
#[tauri::command]
#[instrument(skip(state), name = "conditions::list")]
pub async fn list_condition_chips(
    state: tauri::State<'_, AppState>,
) -> AppResult<Vec<ConditionChip>> {
    if let Some((conn, bearer)) = paired_conditions_target(&state.db, &state.pairing_cache).await
        && let Some(remote) = crate::conditions_remote::ConditionsRemote::from(
            &conn,
            Some(bearer),
            state.http_client.clone(),
        )
    {
        match remote.list().await {
            Ok(server_chips) => {
                let db = Arc::clone(&state.db);
                return tokio::task::spawn_blocking(move || {
                    let conn = db.conn()?;
                    medical_db::condition_chips::ConditionChipsRepo::merge_incoming(
                        &conn,
                        &server_chips,
                    )
                    .map_err(AppError::from)
                })
                .await
                .map_err(crate::commands::join_err)?;
            }
            Err(e) => {
                tracing::warn!(
                    error_kind = crate::phi_safe_log::app_error_kind(&e),
                    "conditions remote list failed, using local"
                );
                // Fall through to local fallback below.
            }
        }
    }
    // Local fallback (also reached when not paired / sync disabled, or when the
    // remote call failed).
    let db = Arc::clone(&state.db);
    tokio::task::spawn_blocking(move || {
        let conn = db.conn()?;
        medical_db::condition_chips::ConditionChipsRepo::list_active(&conn).map_err(AppError::from)
    })
    .await
    .map_err(crate::commands::join_err)?
}

/// Add a condition chip.
///
/// Writes locally first (instant UI), then fires a non-blocking background
/// sync push of the resulting active list so the server converges. The push
/// is best-effort; a failure is retried on the next pull (list).
#[tauri::command]
#[instrument(skip(state, text), name = "conditions::add")]
pub async fn add_condition_chip(
    state: tauri::State<'_, AppState>,
    text: String,
) -> AppResult<Vec<ConditionChip>> {
    let now = now_iso();

    // 1. Update local DB immediately (instant UI feedback).
    let db = Arc::clone(&state.db);
    let local_list = tokio::task::spawn_blocking(move || {
        let conn = db.conn()?;
        medical_db::condition_chips::ConditionChipsRepo::add(&conn, &text, &now)
            .map_err(AppError::from)
    })
    .await
    .map_err(crate::commands::join_err)??;

    state.notify_chips_changed();

    // 2. Best-effort background sync push (non-blocking) — push ALL chips
    //    (including tombstones) so offline deletions are not stranded behind
    //    an add on this machine.
    if let Some((conn, bearer)) = paired_conditions_target(&state.db, &state.pairing_cache).await {
        let http_client = state.http_client.clone();
        let db2 = Arc::clone(&state.db);
        tokio::spawn(async move {
            let all_chips = match tokio::task::spawn_blocking(move || {
                let conn = db2.conn()?;
                medical_db::condition_chips::ConditionChipsRepo::list_all(&conn)
                    .map_err(AppError::from)
            })
            .await
            {
                Ok(Ok(chips)) => chips,
                Ok(Err(e)) => {
                    tracing::warn!(
                        error_kind = crate::phi_safe_log::app_error_kind(&e),
                        "failed to load chips for sync push (add)"
                    );
                    return;
                }
                Err(e) => {
                    tracing::warn!(
                        error_kind = crate::phi_safe_log::join_error_kind(&e),
                        "task join error loading chips for sync push (add)"
                    );
                    return;
                }
            };
            let remote = match crate::conditions_remote::ConditionsRemote::from(
                &conn,
                Some(bearer),
                http_client,
            ) {
                Some(r) => r,
                None => {
                    tracing::warn!("condition chip sync push target unavailable");
                    return;
                }
            };
            match remote.sync(all_chips).await {
                Ok(_) => tracing::debug!("condition chip sync push succeeded"),
                Err(e) => tracing::warn!(
                    error_kind = crate::phi_safe_log::app_error_kind(&e),
                    "condition chip sync push failed (will retry on next pull)"
                ),
            }
        });
    }

    Ok(local_list)
}

/// Remove (soft-delete) a condition chip by text.
///
/// Writes the tombstone locally first, then pushes the FULL list (including
/// tombstones) so the server sees the deletion. Using `list_all` (not
/// `list_active`) is essential — otherwise the tombstone would never reach the
/// server and the chip would ghost-resurface on other machines.
#[tauri::command]
#[instrument(skip(state, text), name = "conditions::remove")]
pub async fn remove_condition_chip(
    state: tauri::State<'_, AppState>,
    text: String,
) -> AppResult<Vec<ConditionChip>> {
    let now = now_iso();

    // 1. Soft-delete locally (returns the active list, sans the removed chip).
    let db = Arc::clone(&state.db);
    let local_list = tokio::task::spawn_blocking(move || {
        let conn = db.conn()?;
        medical_db::condition_chips::ConditionChipsRepo::remove_by_text(&conn, &text, &now)
            .map_err(AppError::from)
    })
    .await
    .map_err(crate::commands::join_err)??;

    state.notify_chips_changed();

    // 2. Best-effort background sync — push ALL chips (including tombstones)
    //    so the server records the deletion. The owned `PairedConnection` is
    //    moved into the task and `ConditionsRemote` borrows it there.
    if let Some((conn, bearer)) = paired_conditions_target(&state.db, &state.pairing_cache).await {
        let http_client = state.http_client.clone();
        let db2 = Arc::clone(&state.db);
        tokio::spawn(async move {
            // Load the full local list (incl. tombstones) on the blocking pool.
            let all_chips = match tokio::task::spawn_blocking(move || {
                let conn = db2.conn()?;
                medical_db::condition_chips::ConditionChipsRepo::list_all(&conn)
                    .map_err(AppError::from)
            })
            .await
            {
                Ok(Ok(chips)) => chips,
                Ok(Err(e)) => {
                    tracing::warn!(
                        error_kind = crate::phi_safe_log::app_error_kind(&e),
                        "failed to load chips for sync push (remove)"
                    );
                    return;
                }
                Err(e) => {
                    tracing::warn!(
                        error_kind = crate::phi_safe_log::join_error_kind(&e),
                        "task join error loading chips for sync push (remove)"
                    );
                    return;
                }
            };
            let remote = match crate::conditions_remote::ConditionsRemote::from(
                &conn,
                Some(bearer),
                http_client,
            ) {
                Some(r) => r,
                None => {
                    tracing::warn!("condition chip sync push (remove) target unavailable");
                    return;
                }
            };
            match remote.sync(all_chips).await {
                Ok(_) => tracing::debug!("condition chip sync push (remove) succeeded"),
                Err(e) => tracing::warn!(
                    error_kind = crate::phi_safe_log::app_error_kind(&e),
                    "condition chip sync push (remove) failed (will retry on next pull)"
                ),
            }
        });
    }

    Ok(local_list)
}

/// Manually trigger a full bidirectional condition-chip sync.
///
/// Pushes the local full list (including tombstones) to the server, receives
/// the server's merged result, and merges that back into the local store.
/// Returns the active list afterwards.
///
/// Used when the user toggles `sync_condition_chips` on or reconnects after
/// being offline. When not paired / sync disabled, it simply returns the local
/// active list.
#[tauri::command]
#[instrument(skip(state), name = "conditions::sync")]
pub async fn sync_condition_chips_cmd(
    state: tauri::State<'_, AppState>,
) -> AppResult<Vec<ConditionChip>> {
    // Load the local full list (including tombstones) to push.
    let db = Arc::clone(&state.db);
    let local_all = tokio::task::spawn_blocking(move || {
        let conn = db.conn()?;
        medical_db::condition_chips::ConditionChipsRepo::list_all(&conn).map_err(AppError::from)
    })
    .await
    .map_err(crate::commands::join_err)??;

    if let Some((conn, bearer)) = paired_conditions_target(&state.db, &state.pairing_cache).await
        && let Some(remote) = crate::conditions_remote::ConditionsRemote::from(
            &conn,
            Some(bearer),
            state.http_client.clone(),
        )
    {
        let merged = remote.sync(local_all).await?;
        let db = Arc::clone(&state.db);
        return tokio::task::spawn_blocking(move || {
            let conn = db.conn()?;
            medical_db::condition_chips::ConditionChipsRepo::merge_incoming(&conn, &merged)
                .map_err(AppError::from)
        })
        .await
        .map_err(crate::commands::join_err)?;
    }

    // Not paired / sync disabled — return the local active list.
    let db = Arc::clone(&state.db);
    tokio::task::spawn_blocking(move || {
        let conn = db.conn()?;
        medical_db::condition_chips::ConditionChipsRepo::list_active(&conn).map_err(AppError::from)
    })
    .await
    .map_err(crate::commands::join_err)?
}

/// Increment the use count of a condition chip (frequency tracking).
///
/// Called when a user adds the condition to a note via the chip. Writes
/// locally first (instant UI + reorder), then fires a best-effort background
/// sync push so the count propagates. Cross-machine reconciliation to `MAX`
/// happens in `merge_incoming`, so a count bump here can never clobber a
/// larger count on another machine. The push is best-effort; a failure is
/// retried on the next pull (list).
#[tauri::command]
#[instrument(skip(state, text), name = "conditions::increment_use")]
pub async fn increment_condition_chip_use(
    state: tauri::State<'_, AppState>,
    text: String,
) -> AppResult<Vec<ConditionChip>> {
    let now = now_iso();

    // 1. Increment locally (returns the active list, now reordered by use_count).
    //    `increment_use` upserts-on-miss, so this also self-heals fresh installs
    //    whose default chips were never seeded.
    let db = Arc::clone(&state.db);
    let local_list = tokio::task::spawn_blocking(move || {
        let conn = db.conn()?;
        medical_db::condition_chips::ConditionChipsRepo::increment_use(&conn, &text, &now)
            .map_err(AppError::from)
    })
    .await
    .map_err(crate::commands::join_err)??;

    state.notify_chips_changed();

    // 2. Best-effort background sync push (non-blocking) — push ALL chips
    //    (including tombstones) so offline deletions are not stranded.
    if let Some((conn, bearer)) = paired_conditions_target(&state.db, &state.pairing_cache).await {
        let http_client = state.http_client.clone();
        let db2 = Arc::clone(&state.db);
        tokio::spawn(async move {
            let all_chips = match tokio::task::spawn_blocking(move || {
                let conn = db2.conn()?;
                medical_db::condition_chips::ConditionChipsRepo::list_all(&conn)
                    .map_err(AppError::from)
            })
            .await
            {
                Ok(Ok(chips)) => chips,
                Ok(Err(e)) => {
                    tracing::warn!(
                        error_kind = crate::phi_safe_log::app_error_kind(&e),
                        "failed to load chips for sync push (increment_use)"
                    );
                    return;
                }
                Err(e) => {
                    tracing::warn!(
                        error_kind = crate::phi_safe_log::join_error_kind(&e),
                        "task join error loading chips for sync push (increment_use)"
                    );
                    return;
                }
            };
            let remote = match crate::conditions_remote::ConditionsRemote::from(
                &conn,
                Some(bearer),
                http_client,
            ) {
                Some(r) => r,
                None => {
                    tracing::warn!("condition chip sync push (increment_use) target unavailable");
                    return;
                }
            };
            match remote.sync(all_chips).await {
                Ok(_) => tracing::debug!("condition chip sync push (increment_use) succeeded"),
                Err(e) => tracing::warn!(
                    error_kind = crate::phi_safe_log::app_error_kind(&e),
                    "condition chip sync push (increment_use) failed (will retry on next pull)"
                ),
            }
        });
    }

    Ok(local_list)
}

/// Start a long-lived SSE subscription to the office server's condition-chip
/// change notifications.
///
/// Spawns a background task that connects to `/v1/condition-chips/events` and
/// emits a `condition-chips-changed` Tauri event for each server-pushed
/// "changed" notification. The frontend listens for this event and calls
/// `refreshChips()` for near-realtime sync across machines. The task runs for
/// the lifetime of the app and reconnects with exponential backoff (capped at
/// 30s) when the stream ends or errors.
///
/// This is a complement to, not a replacement for, the 30s poll — the poll
/// remains as a safety net in case SSE delivery fails silently.
///
/// Returns `Ok(())` immediately when not paired / sync disabled (no task is
/// spawned). This command is safe to call repeatedly; each call spawns an
/// independent task. In practice the frontend calls it once on mount.
#[tauri::command]
#[instrument(skip(app, state), name = "conditions::subscribe")]
pub async fn subscribe_condition_chips(
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
) -> AppResult<()> {
    let db_for_task = Arc::clone(&state.db);
    let pairing_cache = Arc::clone(&state.pairing_cache);
    let http_client = state.http_client.clone();
    start_sse_subscriber(
        app,
        &state.condition_sse_cancel,
        SseSubscriberConfig {
            label: "condition chip",
            event_name: "condition-chips-changed",
            cancel_slot_label: "condition_sse_cancel",
        },
        move || {
            let db = Arc::clone(&db_for_task);
            let cache = Arc::clone(&pairing_cache);
            async move { paired_conditions_target(&db, &cache).await }
        },
        move |conn, bearer| {
            let http = http_client.clone();
            async move {
                let remote =
                    crate::conditions_remote::ConditionsRemote::from(&conn, Some(bearer), http)?;
                Some(remote.subscribe_events().await)
            }
        },
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::sharing::PairedConnection;

    fn paired_fixture(vocab: Option<u16>) -> PairedConnection {
        PairedConnection {
            lan: Some("192.168.1.10".into()),
            tailscale: None,
            ports: medical_sharing::qr::PairPorts {
                ollama: 11435,
                whisper: 8081,
                pairing: 11436,
                lmstudio: None,
                omlx: None,
                vocab,
            },
            label: "office".into(),
            tls_fingerprint: None,
        }
    }

    #[test]
    fn condition_sse_reconnect_decision_matrix() {
        match vocab_port_sse_gate(
            true,
            Some(paired_fixture(Some(11437))),
            Some("bearer".into()),
        ) {
            SseReconnectDecision::Continue(_, bearer) => assert_eq!(bearer, "bearer"),
            SseReconnectDecision::Stop => panic!("a fully-paired client must continue"),
        }
        assert_eq!(
            vocab_port_sse_gate(false, Some(paired_fixture(Some(11437))), Some("b".into())),
            SseReconnectDecision::Stop
        );
        assert_eq!(
            vocab_port_sse_gate(true, None, Some("stale-bearer".into())),
            SseReconnectDecision::Stop
        );
        assert_eq!(
            vocab_port_sse_gate(true, Some(paired_fixture(None)), Some("b".into())),
            SseReconnectDecision::Stop
        );
        assert_eq!(
            vocab_port_sse_gate(true, Some(paired_fixture(Some(11437))), None),
            SseReconnectDecision::Stop
        );
    }

    struct ClearStringProviderOnDrop;
    impl Drop for ClearStringProviderOnDrop {
        fn drop(&mut self) {
            medical_security::keychain::clear_test_string_provider();
        }
    }

    #[tokio::test]
    async fn paired_conditions_target_short_circuits_before_keychain_when_sync_disabled() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct CountingStringProvider {
            reads: Arc<AtomicUsize>,
        }
        impl medical_security::keychain::StringSecretProvider for CountingStringProvider {
            fn get_string(
                &self,
                _account: &str,
            ) -> medical_security::keychain::KeychainResult<Option<String>> {
                self.reads.fetch_add(1, Ordering::SeqCst);
                Ok(Some("bearer-token".into()))
            }
            fn set_string(
                &self,
                _account: &str,
                _secret: &str,
            ) -> medical_security::keychain::KeychainResult<()> {
                Ok(())
            }
            fn delete_string(
                &self,
                _account: &str,
            ) -> medical_security::keychain::KeychainResult<()> {
                Ok(())
            }
        }

        let _app_data_guard = crate::commands::sharing::test_app_data_guard().await;
        let reads = Arc::new(AtomicUsize::new(0));
        medical_security::keychain::set_test_string_provider(CountingStringProvider {
            reads: Arc::clone(&reads),
        });
        let _clear = ClearStringProviderOnDrop;

        let db = Arc::new(medical_db::Database::open_in_memory().expect("db"));
        // Default AppConfig has `sync_condition_chips == false`.
        let cache = Arc::new(state::PairingCache::new());
        let target = paired_conditions_target(&db, &cache).await;

        assert!(target.is_none());
        assert_eq!(
            reads.load(Ordering::SeqCst),
            0,
            "paired_conditions_target must short-circuit before touching the OS keychain when sync_condition_chips is false"
        );
    }
}
