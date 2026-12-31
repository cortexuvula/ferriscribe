//! Per-user spellcheck dictionary handlers for the `/v1/user-dictionary`
//! routes.
//!
//! Reads/writes hit `medical_db::user_dictionary::UserDictionaryRepo`
//! against the office server's local SQLite DB. Same bearer auth +
//! spawn_blocking pattern as the vocab handlers. No PHI in logs — only
//! word lengths, counts, and boolean outcomes are ever logged; the word
//! value itself never reaches a log line.
//!
//! In addition to the original list/add/remove CRUD, this module serves the
//! sync surface that mirrors `/v1/condition-chips`: a `POST /sync` two-way
//! merge (legacy wire shape — `Vec<String>` of active words), a
//! `POST /sync-full` full-fidelity merge whose response carries tombstones
//! so deletions propagate to every client, and a `GET /events` SSE stream.
//! See [`dict_sync_handler`], [`dict_sync_full_handler`], and
//! [`dict_events_handler`].

use axum::Json;
use axum::extract::Path;
use axum::extract::State as AxumState;
use axum::http::StatusCode;
use axum::response::sse::{Event, KeepAlive, Sse};
use futures_util::Stream;
use serde::Deserialize;
use tokio::sync::broadcast;
use tracing::{debug, info, warn};

use super::{ApiState, with_conn};

#[derive(Deserialize)]
pub(super) struct DictAddBody {
    word: String,
}

pub(super) async fn dict_list_handler<R: tauri::Runtime>(
    AxumState(state): AxumState<ApiState<R>>,
) -> Result<Json<Vec<String>>, StatusCode> {
    // Bearer authentication is already enforced by `require_bearer_auth` middleware.
    let words = with_conn(&state, move |_, conn| {
        medical_db::user_dictionary::UserDictionaryRepo::list(&conn).map_err(|e| {
            let app_err = medical_core::error::AppError::from(e);
            warn!(
                error_kind = crate::phi_safe_log::app_error_kind(&app_err),
                "dict_api list failed"
            );
            StatusCode::INTERNAL_SERVER_ERROR
        })
    })
    .await?;
    debug!(count = words.len(), "dict_api: list");
    Ok(Json(words))
}

pub(super) async fn dict_add_handler<R: tauri::Runtime>(
    AxumState(state): AxumState<ApiState<R>>,
    Json(body): Json<DictAddBody>,
) -> Result<Json<bool>, StatusCode> {
    let word = body.word;
    let word_len = word.len();
    let now_iso = now_iso();
    let added = with_conn(&state, move |_, conn| {
        medical_db::user_dictionary::UserDictionaryRepo::add(&conn, &word, &now_iso).map_err(|e| {
            let app_err = medical_core::error::AppError::from(e);
            warn!(
                error_kind = crate::phi_safe_log::app_error_kind(&app_err),
                "dict_api add failed"
            );
            StatusCode::INTERNAL_SERVER_ERROR
        })
    })
    .await?;
    info!(word_len, added, "dict_api: add");
    // Only notify SSE subscribers when a word was actually inserted/resurrected.
    if added {
        let _ = state.dict_changed_tx.send(());
    }
    Ok(Json(added))
}

pub(super) async fn dict_remove_handler<R: tauri::Runtime>(
    AxumState(state): AxumState<ApiState<R>>,
    Path(word): Path<String>,
) -> Result<Json<bool>, StatusCode> {
    let word_len = word.len();
    let now_iso = now_iso();
    let removed = with_conn(&state, move |_, conn| {
        medical_db::user_dictionary::UserDictionaryRepo::remove(&conn, &word, &now_iso).map_err(
            |e| {
                let app_err = medical_core::error::AppError::from(e);
                warn!(
                    error_kind = crate::phi_safe_log::app_error_kind(&app_err),
                    "dict_api remove failed"
                );
                StatusCode::INTERNAL_SERVER_ERROR
            },
        )
    })
    .await?;
    info!(word_len, removed, "dict_api: remove");
    // Only notify SSE subscribers when an active word was actually tombstoned.
    if removed {
        let _ = state.dict_changed_tx.send(());
    }
    Ok(Json(removed))
}

/// POST /v1/user-dictionary/sync — two-way merge (legacy wire shape).
///
/// Body: the client's full entry list (active words + tombstones).
/// Returns: the merged active word list after applying last-write-wins.
///
/// Mirrors `/v1/condition-chips/sync`. Incoming tombstones older than 365 days
/// are ignored before merging (preventing stale clients from re-inserting
/// already-pruned tombstones and triggering an SSE broadcast storm), and local
/// tombstones older than 365 days are pruned opportunistically in the same
/// pass. Fires `dict_changed_tx` only when the merge actually wrote a change.
pub(super) async fn dict_sync_handler<R: tauri::Runtime>(
    AxumState(state): AxumState<ApiState<R>>,
    Json(incoming): Json<Vec<medical_core::types::user_dict_entry::UserDictEntry>>,
) -> Result<Json<Vec<String>>, StatusCode> {
    let incoming_count = incoming.len();

    // Dedicated dictionary merge lock so clinical content-sync pushes never
    // stall dictionary syncs.
    let merge_guard = state.dict_merge_lock.lock().await;

    let cutoff_iso = crate::sweeps::user_dict_tombstone_cutoff_iso();

    let (merged, changed) = with_conn(&state, move |_, conn| {
        medical_db::user_dictionary::UserDictionaryRepo::merge_incoming_and_prune_active(
            &conn,
            &incoming,
            &cutoff_iso,
        )
        .map_err(|e| {
            let app_err = medical_core::error::AppError::from(e);
            warn!(
                error_kind = crate::phi_safe_log::app_error_kind(&app_err),
                "dict_api sync failed"
            );
            StatusCode::INTERNAL_SERVER_ERROR
        })
    })
    .await?;

    // Release the merge lock before the SSE fan-out so a slow broadcast
    // never blocks the next concurrent dictionary merge.
    drop(merge_guard);

    // Notify SSE subscribers that the dictionary changed — but ONLY when
    // the merge actually wrote something. Every client list pushes a full
    // sync, so broadcasting on a no-op merge fed the feedback storm (each
    // broadcast makes other clients re-list, which pushes again…).
    // Best-effort: no receivers is not an error.
    if changed {
        let _ = state.dict_changed_tx.send(());
    }

    info!(
        incoming_count,
        result_count = merged.len(),
        changed,
        "dict_api: sync"
    );
    Ok(Json(merged))
}

/// POST /v1/user-dictionary/sync-full — full-fidelity two-way merge.
///
/// Body: the client's full entry list (active words + tombstones).
/// Returns: the merged FULL entry list (active words + tombstones) after
/// applying last-write-wins. Tombstones travel intentionally so a deletion
/// on the server reaches every client; each client merges the response
/// locally via `merge_incoming_and_prune_active`, which applies the tombstones
/// and returns the active list for its UI.
///
/// Incoming tombstones older than 365 days are ignored before merging so an
/// unpruned client can never re-insert an expired tombstone and trigger an
/// infinite SSE reload storm. Uses `merge_incoming_and_prune_full` so no-op
/// syncs avoid acquiring `BEGIN IMMEDIATE` and never execute redundant
/// `list_active` / second `list_all` queries.
pub(super) async fn dict_sync_full_handler<R: tauri::Runtime>(
    AxumState(state): AxumState<ApiState<R>>,
    Json(incoming): Json<Vec<medical_core::types::user_dict_entry::UserDictEntry>>,
) -> Result<Json<Vec<medical_core::types::user_dict_entry::UserDictEntry>>, StatusCode> {
    let incoming_count = incoming.len();

    // Dedicated dictionary merge lock so clinical content-sync pushes never
    // stall dictionary syncs.
    let merge_guard = state.dict_merge_lock.lock().await;

    let cutoff_iso = crate::sweeps::user_dict_tombstone_cutoff_iso();

    let (merged, changed) = with_conn(&state, move |_, conn| {
        medical_db::user_dictionary::UserDictionaryRepo::merge_incoming_and_prune_full(
            &conn,
            &incoming,
            &cutoff_iso,
        )
        .map_err(|e| {
            let app_err = medical_core::error::AppError::from(e);
            warn!(
                error_kind = crate::phi_safe_log::app_error_kind(&app_err),
                "dict_api sync-full failed"
            );
            StatusCode::INTERNAL_SERVER_ERROR
        })
    })
    .await?;

    // Release the merge lock before the SSE fan-out.
    drop(merge_guard);

    // Notify SSE subscribers that the dictionary changed — but ONLY when
    // the merge actually wrote something (no-op merges must not broadcast;
    // see the `/sync` handler for the feedback-storm rationale).
    // Best-effort: no receivers is not an error.
    if changed {
        let _ = state.dict_changed_tx.send(());
    }

    info!(
        incoming_count,
        result_count = merged.len(),
        changed,
        "dict_api: sync-full"
    );
    Ok(Json(merged))
}

/// Build the SSE stream for `/v1/user-dictionary/events` with live revocation
/// teardown so revoking the authenticated client terminates its stream
/// immediately.
fn dict_events_stream_with_revocation(
    mut rx: broadcast::Receiver<()>,
    mut revoked_rx: broadcast::Receiver<i64>,
    tokens: std::sync::Arc<medical_sharing::token_store::TokenStore>,
    client_id: i64,
) -> impl Stream<Item = Result<Event, std::convert::Infallible>> {
    async_stream::stream! {
        yield Ok(Event::default().data("connected"));
        loop {
            tokio::select! {
                biased;
                rev = revoked_rx.recv() => match rev {
                    Ok(revoked_id) if revoked_id == client_id => break,
                    Ok(_) => continue,
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        if !tokens.is_client_active(client_id) {
                            break;
                        }
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                },
                item = rx.recv() => match item {
                    Ok(()) => yield Ok(Event::default().data("changed")),
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        yield Ok(Event::default().data("changed"));
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
        }
    }
}

/// Build the SSE stream for `/v1/user-dictionary/events` (test seam).
#[cfg(test)]
fn dict_events_stream(
    mut rx: broadcast::Receiver<()>,
) -> impl Stream<Item = Result<Event, std::convert::Infallible>> {
    async_stream::stream! {
        yield Ok(Event::default().data("connected"));
        loop {
            match rx.recv().await {
                Ok(()) => yield Ok(Event::default().data("changed")),
                Err(broadcast::error::RecvError::Lagged(_)) => {
                    yield Ok(Event::default().data("changed"));
                }
                Err(broadcast::error::RecvError::Closed) => break,
            }
        }
    }
}

/// GET /v1/user-dictionary/events — Server-Sent Events stream.
///
/// Pushes a `data: connected` event immediately on connection, then a
/// `data: changed` event each time a user-dictionary sync/add/remove
/// completes on the server. Clients use this to refresh their local word
/// list in near-realtime. The stream stays open until the client disconnects,
/// its token is revoked, or the server shuts down.
pub(super) async fn dict_events_handler<R: tauri::Runtime>(
    AxumState(state): AxumState<ApiState<R>>,
    axum::Extension(super::AuthenticatedClient(client_id)): axum::Extension<
        super::AuthenticatedClient,
    >,
) -> Result<Sse<impl Stream<Item = Result<Event, std::convert::Infallible>>>, StatusCode> {
    let revoked_rx = state.tokens.subscribe_revocations();
    if !state.tokens.is_client_active(client_id) {
        return Err(StatusCode::UNAUTHORIZED);
    }
    let rx = state.dict_changed_tx.subscribe();
    let stream = dict_events_stream_with_revocation(
        rx,
        revoked_rx,
        std::sync::Arc::clone(&state.tokens),
        client_id,
    );
    // Keep-alive comments (`:\n\n` every 15s by default) prevent NAT / relay
    // idle timeouts from silently dropping the long-lived SSE stream.
    Ok(Sse::new(stream).keep_alive(KeepAlive::default()))
}

/// ISO 8601 UTC timestamp with millisecond precision, matching the format
/// used by dictionary rows.
fn now_iso() -> String {
    chrono::Utc::now()
        .format("%Y-%m-%dT%H:%M:%S%.3fZ")
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::StreamExt;

    #[tokio::test]
    async fn dict_events_stream_emits_coalesced_changed_on_lagged_receiver() {
        // Capacity 2: sending 5 notifications overflows the receiver before
        // it polls, triggering `RecvError::Lagged`.
        let (tx, rx) = broadcast::channel::<()>(2);
        let stream = dict_events_stream(rx);
        tokio::pin!(stream);

        // First event is the initial "connected" handshake.
        assert!(stream.next().await.is_some());

        for _ in 0..5 {
            let _ = tx.send(());
        }
        drop(tx);

        let mut changed_count = 0usize;
        while let Some(Ok(_ev)) = stream.next().await {
            changed_count += 1;
        }
        // Lagged emits 1 coalesced changed + the 2 buffered messages still in
        // the ring buffer = 3 events total (at least 1 coalesced event instead
        // of silently dropping the lagged gap).
        assert_eq!(changed_count, 3);
    }
}
