//! Tauri commands for the per-user spellcheck dictionary.
//!
//! Dispatch model mirrors `commands::conditions`: dictionary operations check
//! two gates before routing through the office server's HTTP API:
//!
//! 1. The `sync_user_dictionary` opt-in setting must be enabled.
//! 2. This client must be paired with an office server that advertised a
//!    `vocab` port (which also hosts `/v1/user-dictionary`).
//!
//! When both hold, list/sync use the full-fidelity `/sync-full` endpoint:
//! they push the local full list (active + tombstones), receive the
//! server's post-merge FULL list, and merge it back into the local store so
//! deletions propagate in both directions (mirroring the condition-chips
//! path). Against an older server the remote transparently falls back to
//! the legacy word-only `/sync`. Add/remove push the local state to the
//! server in the background over the legacy `/sync` endpoint — the legacy
//! handler already accepts full entries (tombstones included) and the push
//! discards the response, so the fallback hop would only add a wasted
//! round-trip. When either gate fails, operations run against the local
//! SQLite repo only — the feature is fully usable offline or unpaired.
//!
//! Writes (add/remove) always update the local DB first for instant UI
//! feedback, then fire a best-effort background sync push that does not
//! block the command's return. A failed push is retried implicitly on the
//! next `list` (which always pulls + merges when paired).
//!
//! No word values are emitted to logs — the dictionary may contain
//! patient-context-specific terms (PHI). Only counts and lengths are logged.

use std::sync::Arc;
use std::time::Duration;

use futures_util::StreamExt;
use tauri::Emitter;
use tracing::instrument;

use medical_core::error::{AppError, AppResult};

use crate::state::{self, AppState};

/// Reconnect decision for the dict SSE subscriber's gate. Continue with the
/// re-resolved target while every gate holds; exit cleanly the moment any
/// fails — the content-sync subscriber's reconnect idiom (a captured
/// subscribe-time connection+bearer 401-loops forever with revoked
/// credentials after an unpair). Pure so the gate matrix is unit-testable.
enum DictSseReconnect {
    Continue(crate::commands::sharing::PairedConnection, String),
    Stop,
}

fn dict_sse_reconnect_decision(
    sync_enabled: bool,
    paired: Option<crate::commands::sharing::PairedConnection>,
    bearer: Option<String>,
) -> DictSseReconnect {
    if !sync_enabled {
        return DictSseReconnect::Stop;
    }
    let Some(conn) = paired else {
        return DictSseReconnect::Stop;
    };
    if conn.ports.vocab.is_none() {
        return DictSseReconnect::Stop;
    }
    match bearer {
        Some(bearer) => DictSseReconnect::Continue(conn, bearer),
        None => DictSseReconnect::Stop,
    }
}

/// Returns `Some((conn, bearer))` when this client should route user-dictionary
/// operations through the office server: the `sync_user_dictionary` opt-in is
/// on AND the client is paired with a server that exposes the vocab/dict port.
///
/// Short-circuits on `sync_user_dictionary == false`, absent pairing, and
/// absent `ports.vocab` BEFORE touching the OS keychain. Reads pairing
/// metadata and bearer through `pairing_cache` to avoid redundant disk reads
/// and keychain IPC on repeated calls.
async fn paired_dict_target(
    db: &Arc<medical_db::Database>,
    pairing_cache: &Arc<state::PairingCache>,
) -> Option<(crate::commands::sharing::PairedConnection, String)> {
    // Gate 1: the user must opt in to dictionary sync. Offload SQLite read
    // onto spawn_blocking so async workers never stall (P2-24).
    let config = crate::commands::load_app_config(db, "user_dictionary")
        .await
        .ok()?;
    if !config.sync_user_dictionary {
        return None;
    }
    // Gate 2: this client must be paired with a server that advertises the
    // vocab port (the dictionary API rides on the same port as the vocab API).
    let conn = pairing_cache.load_paired_connection().await?;
    conn.ports.vocab?;
    let bearer = pairing_cache.load_sharing_bearer().await?;
    match dict_sse_reconnect_decision(config.sync_user_dictionary, Some(conn), Some(bearer)) {
        DictSseReconnect::Continue(conn, bearer) => Some((conn, bearer)),
        DictSseReconnect::Stop => None,
    }
}

/// ISO 8601 UTC timestamp with millisecond precision, matching the format used
/// by dictionary rows.
fn now_iso() -> String {
    chrono::Utc::now()
        .format("%Y-%m-%dT%H:%M:%S%.3fZ")
        .to_string()
}

/// List active dictionary words.
///
/// When paired + sync enabled, push the local full list (active + tombstones)
/// to the server via the full-fidelity `/sync-full` endpoint, then merge the
/// server's post-merge FULL list (including tombstones) back into the local
/// store — so a deletion made on the server or another client converges here
/// too (mirroring the condition-chips path). Returns the local active list
/// post-merge. Against an older server the remote falls back to the legacy
/// word-only `/sync` (deletions still propagate TO the server; the response
/// just cannot carry tombstones back). A remote failure logs a warning and
/// falls back to the local active list so the UI keeps working offline.
#[tauri::command]
#[instrument(skip(state), name = "user_dict::list")]
pub async fn user_dict_list(state: tauri::State<'_, AppState>) -> AppResult<Vec<String>> {
    if let Some((conn, bearer)) = paired_dict_target(&state.db, &state.pairing_cache).await
        && let Some(remote) = crate::user_dict_remote::UserDictRemote::from(
            &conn,
            Some(bearer),
            state.http_client.clone(),
        )
    {
        match remote.sync_full(load_all_local(&state.db).await?).await {
            Ok((server_entries, legacy)) => {
                // Legacy fallback: the response carried no tombstones, so
                // the local merge cannot have learned of deletions. Capture
                // the server's active words for display (the pre-/sync-full
                // behavior) so deletions made elsewhere still disappear from
                // this machine's UI. Computed before the merge move below.
                let legacy_words = legacy.then(|| {
                    server_entries
                        .iter()
                        .filter(|e| e.deleted_at.is_none())
                        .map(|e| e.word.clone())
                        .collect::<Vec<String>>()
                });
                // Merge the server's full list (including tombstones) into
                // the local store and prune expired (>365d) local tombstones
                // in one pass.
                let db = Arc::clone(&state.db);
                let cutoff_iso = crate::sweeps::user_dict_tombstone_cutoff_iso();
                let active = tokio::task::spawn_blocking(move || -> AppResult<Vec<String>> {
                    let conn = db.conn()?;
                    medical_db::user_dictionary::UserDictionaryRepo::merge_incoming_and_prune_active(
                        &conn,
                        &server_entries,
                        &cutoff_iso,
                    )
                    .map(|(words, _)| words)
                    .map_err(AppError::from)
                })
                .await
                .map_err(crate::commands::join_err)??;
                if let Some(words) = legacy_words {
                    return Ok(words);
                }
                return Ok(active);
            }
            Err(e) => {
                tracing::warn!(
                    error_kind = crate::phi_safe_log::app_error_kind(&e),
                    "dict remote sync failed, using local"
                );
                // Fall through to local fallback below.
            }
        }
    }
    // Local fallback (also reached when not paired / sync disabled, or when the
    // remote call failed).
    load_active_local(&state.db).await
}

/// Add a word to the dictionary.
///
/// Writes locally first (instant UI), then fires a non-blocking background
/// sync push of the resulting full list (active + tombstones) so the server
/// converges. The push is best-effort; a failure is retried on the next pull
/// (list). Returns `true` if a new row was inserted or a tombstone resurrected.
#[tauri::command]
#[instrument(skip(state, word), name = "user_dict::add")]
pub async fn user_dict_add(state: tauri::State<'_, AppState>, word: String) -> AppResult<bool> {
    let now = now_iso();
    let word_len = word.len();

    // 1. Update local DB immediately (instant UI feedback).
    let db = Arc::clone(&state.db);
    let added = tokio::task::spawn_blocking(move || {
        let conn = db.conn()?;
        medical_db::user_dictionary::UserDictionaryRepo::add(&conn, &word, &now)
            .map_err(AppError::from)
    })
    .await
    .map_err(crate::commands::join_err)??;

    // 2. Best-effort background sync push (fully non-blocking — even the
    //    sync-gate / pairing / keychain resolution runs off the command's
    //    critical path). Skip on no-op duplicate adds.
    if added {
        let http_client = state.http_client.clone();
        let db2 = Arc::clone(&state.db);
        let pairing_cache = Arc::clone(&state.pairing_cache);
        tokio::spawn(async move {
            let Some((conn, bearer)) = paired_dict_target(&db2, &pairing_cache).await else {
                return;
            };
            let all_entries = match load_all_local_blocking(db2).await {
                Ok(e) => e,
                Err(e) => {
                    tracing::warn!(
                        error_kind = crate::phi_safe_log::app_error_kind(&e),
                        "failed to load dict for sync push (add)"
                    );
                    return;
                }
            };
            let remote = match crate::user_dict_remote::UserDictRemote::from(
                &conn,
                Some(bearer),
                http_client,
            ) {
                Some(r) => r,
                None => {
                    tracing::warn!("dict sync push (add) target unavailable");
                    return;
                }
            };
            match remote.sync(all_entries).await {
                Ok(_) => tracing::debug!("dict sync push (add) succeeded"),
                Err(e) => tracing::warn!(
                    error_kind = crate::phi_safe_log::app_error_kind(&e),
                    "dict sync push (add) failed (will retry on next pull)"
                ),
            }
        });
    }

    let _ = word_len; // available for debug logging if ever needed.
    Ok(added)
}

/// Remove (soft-delete) a word.
///
/// Writes the tombstone locally first, then pushes the FULL list (including
/// tombstones) so the server sees the deletion. Using the full list (not the
/// active list) is essential — otherwise the tombstone would never reach the
/// server and the word would ghost-resurface on other machines.
#[tauri::command]
#[instrument(skip(state, word), name = "user_dict::remove")]
pub async fn user_dict_remove(state: tauri::State<'_, AppState>, word: String) -> AppResult<bool> {
    let now = now_iso();

    // 1. Soft-delete locally.
    let db = Arc::clone(&state.db);
    let removed = tokio::task::spawn_blocking(move || {
        let conn = db.conn()?;
        medical_db::user_dictionary::UserDictionaryRepo::remove(&conn, &word, &now)
            .map_err(AppError::from)
    })
    .await
    .map_err(crate::commands::join_err)??;

    // 2. Best-effort background sync — push ALL entries (including tombstones)
    //    so the server records the deletion. Runs fully in the background so
    //    the UI returns immediately; skipped when no active word was removed.
    if removed {
        let http_client = state.http_client.clone();
        let db2 = Arc::clone(&state.db);
        let pairing_cache = Arc::clone(&state.pairing_cache);
        tokio::spawn(async move {
            let Some((conn, bearer)) = paired_dict_target(&db2, &pairing_cache).await else {
                return;
            };
            let all_entries = match load_all_local_blocking(db2).await {
                Ok(e) => e,
                Err(e) => {
                    tracing::warn!(
                        error_kind = crate::phi_safe_log::app_error_kind(&e),
                        "failed to load dict for sync push (remove)"
                    );
                    return;
                }
            };
            let remote = match crate::user_dict_remote::UserDictRemote::from(
                &conn,
                Some(bearer),
                http_client,
            ) {
                Some(r) => r,
                None => {
                    tracing::warn!("dict sync push (remove) target unavailable");
                    return;
                }
            };
            match remote.sync(all_entries).await {
                Ok(_) => tracing::debug!("dict sync push (remove) succeeded"),
                Err(e) => tracing::warn!(
                    error_kind = crate::phi_safe_log::app_error_kind(&e),
                    "dict sync push (remove) failed (will retry on next pull)"
                ),
            }
        });
    }

    Ok(removed)
}

/// Manually trigger a full bidirectional user-dictionary sync.
///
/// Pushes the local full list (including tombstones) to the server via the
/// full-fidelity `/sync-full` endpoint, receives the server's post-merge
/// FULL list (including tombstones), merges that back into the local store
/// (so remote deletions converge here — mirroring the condition-chips sync
/// command), and returns the local active list afterwards. Against an older
/// server the remote falls back to the legacy word-only `/sync`.
///
/// Used when the user toggles `sync_user_dictionary` on or reconnects after
/// being offline. When not paired / sync disabled, it simply returns the
/// local active list.
#[tauri::command]
#[instrument(skip(state), name = "user_dict::sync")]
pub async fn sync_user_dictionary_cmd(state: tauri::State<'_, AppState>) -> AppResult<Vec<String>> {
    if let Some((conn, bearer)) = paired_dict_target(&state.db, &state.pairing_cache).await
        && let Some(remote) = crate::user_dict_remote::UserDictRemote::from(
            &conn,
            Some(bearer),
            state.http_client.clone(),
        )
    {
        let local_all = load_all_local(&state.db).await?;
        let (merged_entries, legacy) = remote.sync_full(local_all).await?;
        // Legacy fallback: no tombstones in the response — mirror the
        // server's active words for display (see user_dict_list). Captured
        // before the merge move below.
        let legacy_words = legacy.then(|| {
            merged_entries
                .iter()
                .filter(|e| e.deleted_at.is_none())
                .map(|e| e.word.clone())
                .collect::<Vec<String>>()
        });
        // Merge the server's post-merge FULL list (including tombstones)
        // back into the local store and prune expired (>365d) local tombstones.
        let db = Arc::clone(&state.db);
        let cutoff_iso = crate::sweeps::user_dict_tombstone_cutoff_iso();
        let active = tokio::task::spawn_blocking(move || -> AppResult<Vec<String>> {
            let conn = db.conn()?;
            medical_db::user_dictionary::UserDictionaryRepo::merge_incoming_and_prune_active(
                &conn,
                &merged_entries,
                &cutoff_iso,
            )
            .map(|(words, _)| words)
            .map_err(AppError::from)
        })
        .await
        .map_err(crate::commands::join_err)??;
        if let Some(words) = legacy_words {
            return Ok(words);
        }
        return Ok(active);
    }

    // Not paired / sync disabled — return the local active list (single DB read).
    load_active_local(&state.db).await
}

/// Start a long-lived SSE subscription to the office server's user-dictionary
/// change notifications.
///
/// Spawns a background task that connects to `/v1/user-dictionary/events` and
/// emits a `user-dictionary-changed` Tauri event for each server-pushed
/// "changed" notification. The frontend listens for this event and reloads
/// the user dictionary for near-realtime sync across machines. The task runs
/// for the lifetime of the app and reconnects with exponential backoff
/// (capped at 30s) when the stream ends or errors.
///
/// Returns `Ok(())` immediately when not paired / sync disabled (no task is
/// spawned). This command is safe to call repeatedly; each call spawns an
/// independent task. In practice the frontend calls it once on mount.
#[tauri::command]
#[instrument(skip(app, state), name = "user_dict::subscribe")]
pub async fn subscribe_user_dictionary(
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
) -> AppResult<()> {
    // Gate the same way the other dict commands do: only subscribe when
    // paired + sync enabled. When not paired, also cancel any existing
    // subscriber — the user may have just unpaired, and the old task must
    // not keep reconnecting with stale credentials. The probe result is
    // otherwise unused — the spawned task re-resolves the target (fresh
    // connection + bearer) on EVERY reconnect.
    if paired_dict_target(&state.db, &state.pairing_cache)
        .await
        .is_none()
    {
        return crate::commands::swap_sse_cancel_token(
            &state.dict_sse_cancel,
            "dict_sse_cancel",
            None,
        );
    }

    // Replace any previous subscriber (same discipline as the content-sync
    // and condition-chip subscribers).
    let cancel_token = tokio_util::sync::CancellationToken::new();
    crate::commands::swap_sse_cancel_token(
        &state.dict_sse_cancel,
        "dict_sse_cancel",
        Some(cancel_token.clone()),
    )?;

    let http_client = state.http_client.clone();
    let db_for_task = Arc::clone(&state.db);
    let pairing_cache = Arc::clone(&state.pairing_cache);
    tokio::spawn(async move {
        let mut backoff = Duration::from_secs(5);
        loop {
            if cancel_token.is_cancelled() {
                break;
            }
            // Re-evaluate pairing on EVERY reconnect — the content-sync
            // subscriber's gate: pairing may have changed since the last
            // connection (re-pair issued a new token, an unpair revoked the
            // old one, sync was disabled). A captured subscribe-time
            // connection+bearer 401-loops with dead credentials forever.
            let Some((conn, bearer)) = paired_dict_target(&db_for_task, &pairing_cache).await
            else {
                tracing::info!("dict SSE: pairing gate no longer holds; subscriber exiting");
                break;
            };
            // `conn` and `bearer` are owned by this iteration; `UserDictRemote`
            // borrows `conn` from within the task scope (cannot borrow from the
            // calling frame because `tokio::spawn` requires `'static`).
            let remote = match crate::user_dict_remote::UserDictRemote::from(
                &conn,
                Some(bearer),
                http_client.clone(),
            ) {
                Some(r) => r,
                None => {
                    tracing::warn!("dict SSE subscription target unavailable, retrying");
                    tokio::select! {
                        _ = cancel_token.cancelled() => break,
                        _ = tokio::time::sleep(backoff) => {}
                    }
                    backoff = (backoff * 2).min(Duration::from_secs(30));
                    continue;
                }
            };
            match remote.subscribe_events().await {
                Ok(stream) => {
                    tracing::info!("dict SSE subscription connected");
                    backoff = Duration::from_secs(5);
                    // The stream from `filter_map` is `!Unpin`; pin it on the
                    // stack so `StreamExt::next` can borrow it mutably.
                    tokio::pin!(stream);
                    loop {
                        // Cancellation must interrupt a healthy stream too —
                        // an SSE connection stays open indefinitely.
                        tokio::select! {
                            _ = cancel_token.cancelled() => break,
                            item = stream.next() => match item {
                                Some(()) => {
                                    let _ = app.emit("user-dictionary-changed", ());
                                }
                                None => break,
                            },
                        }
                    }
                    tracing::info!("dict SSE stream ended, reconnecting");
                }
                Err(e) => tracing::warn!(
                    error_kind = crate::phi_safe_log::app_error_kind(&e),
                    "dict SSE subscription failed, reconnecting"
                ),
            }
            tokio::select! {
                _ = cancel_token.cancelled() => break,
                _ = tokio::time::sleep(backoff) => {}
            }
            backoff = (backoff * 2).min(Duration::from_secs(30));
        }
    });
    Ok(())
}

// --- small async helpers that run on the blocking pool ---

/// Load the active word list from the local DB.
async fn load_active_local(db: &Arc<medical_db::Database>) -> AppResult<Vec<String>> {
    let db = Arc::clone(db);
    tokio::task::spawn_blocking(move || {
        let conn = db.conn()?;
        medical_db::user_dictionary::UserDictionaryRepo::list_active(&conn).map_err(AppError::from)
    })
    .await
    .map_err(crate::commands::join_err)?
}

/// Load the full entry list (active + tombstones) from the local DB.
async fn load_all_local(
    db: &Arc<medical_db::Database>,
) -> AppResult<Vec<medical_core::types::user_dict_entry::UserDictEntry>> {
    load_all_local_blocking(Arc::clone(db)).await
}

/// Blocking-pool variant of [`load_all_local`] for reuse inside `tokio::spawn`
/// tasks (where we already own a fresh `Arc<Database>` and want to avoid the
/// extra async indirection on the calling frame).
async fn load_all_local_blocking(
    db: Arc<medical_db::Database>,
) -> AppResult<Vec<medical_core::types::user_dict_entry::UserDictEntry>> {
    tokio::task::spawn_blocking(move || {
        let conn = db.conn()?;
        medical_db::user_dictionary::UserDictionaryRepo::list_all(&conn).map_err(AppError::from)
    })
    .await
    .map_err(crate::commands::join_err)?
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
        }
    }

    /// The reconnect gate's decision matrix: continue only while EVERY gate
    /// holds, stop the moment any fails — the post-unpair 401-loop guard
    /// (mirrors the content-sync subscriber's fix).
    #[test]
    fn dict_sse_reconnect_decision_matrix() {
        // All gates hold → continue with the resolved target.
        match dict_sse_reconnect_decision(
            true,
            Some(paired_fixture(Some(11437))),
            Some("bearer".into()),
        ) {
            DictSseReconnect::Continue(_, bearer) => assert_eq!(bearer, "bearer"),
            DictSseReconnect::Stop => panic!("a fully-paired client must continue"),
        }
        // Sync disabled → stop (exits instead of looping).
        assert!(matches!(
            dict_sse_reconnect_decision(false, Some(paired_fixture(Some(11437))), Some("b".into())),
            DictSseReconnect::Stop
        ));
        // Unpaired → stop — the case the fix exists for: the old task kept
        // its subscribe-time bearer and 401-looped forever after an unpair.
        assert!(matches!(
            dict_sse_reconnect_decision(true, None, Some("stale-bearer".into())),
            DictSseReconnect::Stop
        ));
        // Paired but the server predates the vocab port → stop.
        assert!(matches!(
            dict_sse_reconnect_decision(true, Some(paired_fixture(None)), Some("b".into())),
            DictSseReconnect::Stop
        ));
        // Paired with vocab port but the keychain entry is gone (revoked) →
        // stop rather than connecting with no credentials.
        assert!(matches!(
            dict_sse_reconnect_decision(true, Some(paired_fixture(Some(11437))), None),
            DictSseReconnect::Stop
        ));
    }

    struct ClearStringProviderOnDrop;
    impl Drop for ClearStringProviderOnDrop {
        fn drop(&mut self) {
            medical_security::keychain::clear_test_string_provider();
        }
    }

    #[tokio::test]
    async fn paired_dict_target_short_circuits_before_keychain_when_sync_disabled() {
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
        // Default AppConfig has `sync_user_dictionary == false`.
        let cache = Arc::new(state::PairingCache::new());
        let target = paired_dict_target(&db, &cache).await;

        assert!(target.is_none());
        assert_eq!(
            reads.load(Ordering::SeqCst),
            0,
            "paired_dict_target must short-circuit before touching the OS keychain when sync_user_dictionary is false"
        );
    }

    #[tokio::test]
    async fn pairing_cache_caches_bearer_and_invalidates_on_epoch_bump() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct CountingStringProvider {
            reads: Arc<AtomicUsize>,
            value: std::sync::Mutex<Option<String>>,
        }
        impl medical_security::keychain::StringSecretProvider for CountingStringProvider {
            fn get_string(
                &self,
                _account: &str,
            ) -> medical_security::keychain::KeychainResult<Option<String>> {
                self.reads.fetch_add(1, Ordering::SeqCst);
                Ok(self.value.lock().unwrap().clone())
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
        let provider = CountingStringProvider {
            reads: Arc::clone(&reads),
            value: std::sync::Mutex::new(Some("tok-1".into())),
        };
        medical_security::keychain::set_test_string_provider(provider);
        let _clear = ClearStringProviderOnDrop;

        let cache = state::PairingCache::new();
        assert_eq!(cache.load_sharing_bearer().await.as_deref(), Some("tok-1"));
        assert_eq!(cache.load_sharing_bearer().await.as_deref(), Some("tok-1"));
        assert_eq!(
            reads.load(Ordering::SeqCst),
            1,
            "second bearer read must hit in-memory cache"
        );

        // Global invalidation forces a fresh load on next call.
        state::invalidate_pairing_cache();
        assert_eq!(cache.load_sharing_bearer().await.as_deref(), Some("tok-1"));
        assert_eq!(
            reads.load(Ordering::SeqCst),
            2,
            "invalidation must trigger a fresh keychain read"
        );
    }
}
