//! Content-sync handlers for the `/v1/content/*` routes.
//!
//! Bidirectional content sync for recordings (transcript, SOAP, referral,
//! letter, etc.) operating at per-field granularity via last-write-wins.
//! Audio files are synced through dedicated GET/PUT endpoints (see
//! [`audio`]). All DB work runs inside `spawn_blocking`. No PHI
//! (transcript/SOAP/recording content) is ever logged — only counts, IDs,
//! and lengths.

use std::collections::HashMap;

use axum::Json;
use axum::extract::Query;
use axum::extract::State as AxumState;
use axum::http::StatusCode;
use axum::response::sse::{Event, KeepAlive, Sse};
use chrono::Utc;
use futures_util::Stream;
use medical_core::types::recording::Recording;
use medical_db::content_sync::{
    ContentSyncRepo, FieldRevision, MergeConflict, PurgedRef, SyncFieldValue, SyncRecording,
};
use medical_db::recordings::RecordingsRepo;
use serde::Deserialize;
use tokio::sync::broadcast;
use tracing::{debug, info, warn};
use uuid::Uuid;

use super::{ApiState, with_conn};

// ── Content-sync DTOs ───────────────────────────────────────────────────
//
// Wire-format request/response types for the content-sync routes
// (/v1/content/*). These mirror the types in `medical_db::content_sync`
// but are kept here as thin serde wrappers so the handler signatures read
// clearly. No PHI appears in these types beyond what the client already
// sent us; logs emit counts and lengths only.

#[derive(Deserialize)]
pub(super) struct SyncSinceQuery {
    since: Option<String>,
    limit: Option<usize>,
}

#[derive(serde::Serialize)]
pub(super) struct ContentPullResponse {
    recordings: Vec<SyncRecording>,
    server_time: String,
    has_more: bool,
    /// Purge notifications: `purged_recordings` ledger entries newer than
    /// the client's `since` cursor (all entries when it sent none — a
    /// fresh client's first pull). Clients tombstone any local live copy
    /// so machines that missed a deletion converge. Wire-compatible both
    /// ways: `skip_serializing_if` keeps the payload byte-identical to the
    /// pre-purge format when empty, and older clients ignore the unknown
    /// field (no `deny_unknown_fields` anywhere on this path).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    purged: Vec<PurgedRef>,
}

#[derive(Deserialize)]
pub(super) struct ContentPushRequest {
    #[serde(default)]
    pub(super) recordings: Vec<SyncRecording>,
    /// Client-side permanent-purge notifications (#6-HIGH-4). Applied via
    /// `ContentSyncRepo::apply_purged_refs` so offline client deletions that
    /// were purged before syncing still propagate to the server and peers.
    /// `#[serde(default)]` preserves wire compatibility with older clients.
    #[serde(default)]
    pub(super) purged: Vec<PurgedRef>,
}

#[derive(serde::Serialize)]
pub(super) struct ContentPushResponse {
    conflicts: Vec<MergeConflict>,
    server_time: String,
}

#[derive(serde::Serialize)]
pub(super) struct ContentMetaResponse {
    server_time: String,
    recording_count: i64,
    latest_updated_at: Option<String>,
}

/// Build the sparse `fields` map for a `SyncRecording` from a `Recording`
/// row plus its optional field revisions.
///
/// Delegates to the shared [`crate::sync_sparse_fields::build_sparse_fields`]
/// (single source of truth for both sync directions — the server's pull
/// responses here and the client's push path).
fn build_sparse_fields(
    rec: &Recording,
    revisions: Option<&Vec<FieldRevision>>,
) -> HashMap<String, SyncFieldValue> {
    crate::sync_sparse_fields::build_sparse_fields(
        rec,
        revisions.map(|v| v.as_slice()).unwrap_or(&[]),
    )
}

/// Convert a `Recording` row into a wire-format `SyncRecording`.
///
/// `deleted_at` is read separately (it's not on the `Recording` struct).
pub(super) fn recording_to_sync(
    rec: &Recording,
    raw_updated_at: Option<String>,
    deleted_at: Option<String>,
    revisions: Option<&Vec<FieldRevision>>,
    audio: Option<medical_db::content_sync::AudioDeclarationV1>,
) -> SyncRecording {
    // Preserve the raw DB `updated_at` string verbatim (including legacy
    // space-format rows) so `changed_since`'s keyset tie-breaker
    // (`updated_at = ?1 AND id > ?2`) matches overflow rows on page 2+.
    let updated_at = raw_updated_at.filter(|s| !s.is_empty()).unwrap_or_else(|| {
        rec.updated_at
            .map(|dt| dt.to_rfc3339())
            .unwrap_or_else(|| rec.created_at.to_rfc3339())
    });
    SyncRecording {
        id: rec.id.to_string(),
        filename: rec.filename.clone(),
        created_at: rec.created_at.to_rfc3339(),
        updated_at,
        deleted_at,
        patient_name: rec.patient_name.clone(),
        duration_seconds: rec.duration_seconds,
        file_size_bytes: rec.file_size_bytes,
        stt_provider: rec.stt_provider.clone(),
        ai_provider: rec.ai_provider.clone(),
        fields: build_sparse_fields(rec, revisions),
        // Stage02 B1a: typed audio declaration from LOCAL-ONLY evidence,
        // same shared mapping as the client push path. Omitted when the
        // local obligation is UNKNOWN (legacy readers see UNKNOWN).
        audio,
    }
}

/// Load a batch of recordings (including soft-deleted ones) as wire-format
/// `SyncRecording`s, with their field revisions attached.
///
/// `get_many` on the repo filters out deleted rows, so we run a custom
/// query here that includes the `deleted_at` column. Returns at most the
/// number of IDs supplied.
pub(super) fn load_sync_recordings(
    conn: &rusqlite::Connection,
    ids: &[String],
) -> Result<Vec<SyncRecording>, medical_core::error::AppError> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let placeholders = vec!["?"; ids.len()].join(",");
    let sql = format!(
        "SELECT id, filename, transcript, soap_note, referral, letter, peer_discussion, chat,
                patient_name, audio_path, duration_seconds, file_size_bytes,
                stt_provider, ai_provider, tags, processing_status, created_at, metadata,
                updated_at, deleted_at
         FROM recordings
         WHERE id IN ({placeholders})"
    );
    let params: Vec<&dyn rusqlite::ToSql> = ids.iter().map(|s| s as &dyn rusqlite::ToSql).collect();
    let mut stmt = conn
        .prepare(&sql)
        .map_err(|e| medical_core::error::AppError::from(medical_db::DbError::from(e)))?;
    let rows: Vec<(Recording, Option<String>, Option<String>)> = stmt
        .query_map(params.as_slice(), |row| {
            let rec = RecordingsRepo::row_to_recording(row)?;
            let raw_updated_at: Option<String> = row.get(18)?;
            let deleted_at: Option<String> = row.get(19)?;
            Ok((rec, raw_updated_at, deleted_at))
        })
        .map_err(|e| medical_core::error::AppError::from(medical_db::DbError::from(e)))?
        .filter_map(|r| {
            r.map_err(|e| {
                warn!(
                    error_kind = crate::phi_safe_log::rusqlite_error_kind(&e),
                    sqlite_extended_code = crate::phi_safe_log::rusqlite_error_code(&e),
                    "dropping unreadable sync row"
                )
            })
            .ok()
        })
        .collect();

    // Bulk-load revisions for the batch.
    let rec_ids: Vec<Uuid> = rows.iter().map(|(r, _, _)| r.id).collect();
    let rev_map = ContentSyncRepo::revisions_for_batch(conn, &rec_ids)
        .map_err(medical_core::error::AppError::from)?;

    let out: Result<Vec<SyncRecording>, medical_core::error::AppError> = rows
        .into_iter()
        .map(|(rec, raw_updated_at, deleted_at)| {
            let id_str = rec.id.to_string();
            let revs = rev_map.get(&id_str);
            // Stage02 B1a: pull responses carry the typed audio
            // declaration derived from LOCAL-ONLY evidence (shared
            // mapping with the client push path). A state-read failure
            // fails the whole pull — an omission would let the client
            // misread a REQUIRED recording's audio as absent.
            let audio = crate::commands::content_sync::audio_declaration_from_state(conn, &rec.id)?;
            Ok(recording_to_sync(
                &rec,
                raw_updated_at,
                deleted_at,
                revs,
                audio,
            ))
        })
        .collect();
    out
}

/// GET /v1/content/sync — incremental delta pull.
///
/// Query params: `since` (RFC 3339 watermark, omit for initial full pull),
/// `limit` (default 200, max 500). Returns changed recordings ordered by
/// `updated_at` ascending so the client can page through with the last
/// item's `updated_at` as the next cursor.
pub(super) async fn content_sync_pull_handler<R: tauri::Runtime>(
    AxumState(state): AxumState<ApiState<R>>,
    Query(q): Query<SyncSinceQuery>,
) -> Result<Json<ContentPullResponse>, StatusCode> {
    let limit = q.limit.unwrap_or(200).clamp(1, 500) as u32;
    let since = q.since;

    let (recordings, has_more, purged) = with_conn(&state, move |_, conn| {
        let res = (|| -> Result<(Vec<SyncRecording>, bool, Vec<PurgedRef>), medical_core::error::AppError> {
            let (ids, has_more) = ContentSyncRepo::changed_since(&conn, since.as_deref(), limit)
                .map_err(medical_core::error::AppError::from)?;
            let recs = load_sync_recordings(&conn, &ids)?;
            // Purge notifications ride on the same response: ledger entries
            // newer than the client's cursor (all of them for a fresh
            // client). A ledger read failure FAILS the pull: the client
            // holds its cursor on pull failure and re-requests this window
            // next cycle, whereas an empty list would let the cursor
            // advance past notifications the client never saw — machines
            // that missed a practice-wide deletion would keep a live copy
            // of purged PHI forever. (The failure is logged error-only, no
            // PHI, so a persistently broken ledger stays diagnosable.)
            let purged = ContentSyncRepo::purged_since(&conn, since.as_deref())
                .map_err(medical_core::error::AppError::from)?;
            Ok((recs, has_more, purged))
        })();
        res.map_err(|e| {
            warn!(
                error_kind = crate::phi_safe_log::app_error_kind(&e),
                sqlite_extended_code = crate::phi_safe_log::app_error_sqlite_code(&e).unwrap_or(0),
                "content_sync pull failed"
            );
            StatusCode::INTERNAL_SERVER_ERROR
        })
    })
    .await?;

    info!(
        count = recordings.len(),
        has_more,
        purged_count = purged.len(),
        "content_sync: pull"
    );
    Ok(Json(ContentPullResponse {
        recordings,
        server_time: Utc::now().to_rfc3339(),
        has_more,
        purged,
    }))
}

/// POST /v1/content/sync — push (two-way merge).
///
/// Body: `ContentPushRequest` with the client's changed recordings. The
/// server merges each field via last-write-wins and returns the fields
/// where the server's local copy won (conflicts). After a successful merge
/// the server broadcasts on `content_changed_tx` so other SSE-connected
/// clients refresh.
pub(super) async fn content_sync_push_handler<R: tauri::Runtime>(
    AxumState(state): AxumState<ApiState<R>>,
    Json(req): Json<ContentPushRequest>,
) -> Result<Json<ContentPushResponse>, StatusCode> {
    let incoming_count = req.recordings.len();
    let incoming_purged_count = req.purged.len();

    // Acquire the merge lock to serialize concurrent pushes. Without this,
    // two clients pushing simultaneously could interleave their
    // read-modify-write cycles on field revisions, losing data. The lock is
    // held across the spawn_blocking merge+purge call and released before SSE
    // events are sent so a slow broadcast never blocks other merges.
    let merge_guard = state.merge_lock.lock().await;

    let (result, purge_outcome) = with_conn(&state, move |_, conn| {
        ContentSyncRepo::merge_incoming_and_apply_purged_refs(&conn, &req.recordings, &req.purged)
            .map_err(|e| {
                let app_err = medical_core::error::AppError::from(e);
                warn!(
                    error_kind = crate::phi_safe_log::app_error_kind(&app_err),
                    sqlite_extended_code =
                        crate::phi_safe_log::app_error_sqlite_code(&app_err).unwrap_or(0),
                    "content_sync push failed"
                );
                StatusCode::INTERNAL_SERVER_ERROR
            })
    })
    .await?;

    // Release the merge lock before fanning out notifications so a slow
    // broadcast/SSE never blocks the next concurrent push merge.
    drop(merge_guard);

    // Notify SSE subscribers ONLY when something actually changed (either
    // recordings changed or purge-ledger rows were inserted/advanced), so
    // identical no-op replays do not trigger sync feedback loops.
    if !result.changed_recording_ids.is_empty() || purge_outcome.any_changed() {
        let _ = state.content_changed_tx.send("*".to_string());
    }

    // Emit a `recording-updated` Tauri event for each changed or newly
    // tombstoned recording so THIS server's own webview refreshes.
    for id in &result.changed_recording_ids {
        let _ = state
            .app_handle
            .emit("recording-updated", serde_json::json!({ "id": id }));
    }
    for id in &purge_outcome.tombstoned_recording_ids {
        if !result.changed_recording_ids.contains(id) {
            let _ = state
                .app_handle
                .emit("recording-updated", serde_json::json!({ "id": id }));
        }
    }

    info!(
        incoming_count,
        incoming_purged_count,
        conflict_count = result.conflicts.len(),
        changed_count = result.changed_recording_ids.len(),
        tombstoned_count = purge_outcome.tombstoned_recording_ids.len(),
        ledger_changed_count = purge_outcome.ledger_changed_count,
        "content_sync: push"
    );
    Ok(Json(ContentPushResponse {
        conflicts: result.conflicts,
        server_time: Utc::now().to_rfc3339(),
    }))
}

/// GET /v1/content/sync/meta — server diagnostics for sync clients.
///
/// Returns the current recording count (non-deleted), the latest
/// `updated_at` watermark, and the server time. Clients use this to decide
/// whether a full re-pull is warranted.
pub(super) async fn content_sync_meta_handler<R: tauri::Runtime>(
    AxumState(state): AxumState<ApiState<R>>,
) -> Result<Json<ContentMetaResponse>, StatusCode> {
    let (count, latest) = with_conn(&state, move |_, conn| {
        let count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM recordings WHERE deleted_at IS NULL",
                [],
                |row| row.get(0),
            )
            .map_err(|e| {
                let app_err = medical_core::error::AppError::from(medical_db::DbError::from(e));
                warn!(
                    error_kind = crate::phi_safe_log::app_error_kind(&app_err),
                    sqlite_extended_code =
                        crate::phi_safe_log::app_error_sqlite_code(&app_err).unwrap_or(0),
                    "content_sync meta failed"
                );
                StatusCode::INTERNAL_SERVER_ERROR
            })?;
        let latest: Option<String> = conn
            .query_row("SELECT MAX(updated_at) FROM recordings", [], |row| {
                row.get(0)
            })
            .ok()
            .flatten();
        Ok((count, latest))
    })
    .await?;

    debug!(count, "content_sync: meta");
    Ok(Json(ContentMetaResponse {
        server_time: Utc::now().to_rfc3339(),
        recording_count: count,
        latest_updated_at: latest,
    }))
}

/// GET /v1/content/events — Server-Sent Events stream for content changes.
///
/// Pushes `data: connected` on connect, then `data: changed` for each
/// broadcast on `content_changed_tx` (triggered by a push merge). Mirrors
/// the condition-chips events handler.
pub(super) async fn content_events_handler<R: tauri::Runtime>(
    AxumState(state): AxumState<ApiState<R>>,
    axum::Extension(super::AuthenticatedClient(client_id)): axum::Extension<
        super::AuthenticatedClient,
    >,
) -> Result<Sse<impl Stream<Item = Result<Event, std::convert::Infallible>>>, StatusCode> {
    // Subscribe to revocations BEFORE checking active state so a concurrent
    // revoke cannot slip between auth and stream setup.
    let mut revoked_rx = state.tokens.subscribe_revocations();
    if !state.tokens.is_client_active(client_id) {
        return Err(StatusCode::UNAUTHORIZED);
    }
    let tokens = std::sync::Arc::clone(&state.tokens);
    let mut rx = state.content_changed_tx.subscribe();
    let stream = async_stream::stream! {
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
                    Ok(_id) => yield Ok(Event::default().data("changed")),
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        yield Ok(Event::default().data("changed"));
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
        }
    };
    // Keep-alive comments (`:\n\n` every 15s by default) prevent NAT / relay
    // idle timeouts from silently dropping the long-lived SSE stream.
    Ok(Sse::new(stream).keep_alive(KeepAlive::default()))
}

// Re-export tauri::Emitter so the inline `state.app_handle.emit(...)` call
// above compiles without a top-level `use` cluttering the module's public
// imports. Kept private to this module.
use tauri::Emitter as _;

#[cfg(test)]
mod sparse_fields_tests {
    // Pins the max(revision, row) stamp on the SERVER-side builder — the
    // pull responses clients consume. A stale revision must not mask a
    // newer row-level write or clients' Equal-tie merges silently drop the
    // newer value (final whole-feature review, HIGH-1).
    use super::*;
    use medical_db::Database;

    #[test]
    fn server_builder_row_timestamp_wins_over_stale_revision() {
        let db = Database::open_in_memory().expect("db");
        let conn = db.conn().expect("conn");
        let mut rec = Recording::new("srv-rider.wav", std::path::PathBuf::from("/audio/srv.wav"));
        rec.soap_note = Some("regenerated soap".to_string());
        let row_time = chrono::Utc::now();
        rec.updated_at = Some(row_time);
        RecordingsRepo::insert(&conn, &rec).expect("insert");
        ContentSyncRepo::upsert_revision(&conn, &rec.id, "soap_note", "2020-01-01T00:00:00Z", None)
            .expect("stale revision");

        let revisions = ContentSyncRepo::revisions_for(&conn, &rec.id).expect("revisions");
        let fields = build_sparse_fields(&rec, Some(&revisions));
        let soap = &fields["soap_note"];
        assert_ne!(soap.updated_at, "2020-01-01T00:00:00Z");
        assert_eq!(soap.updated_at, row_time.to_rfc3339());
    }
}
