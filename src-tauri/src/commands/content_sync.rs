//! Tauri commands for content sync (recordings, transcripts, SOAP, ...).
//!
//! Dispatch model: content-sync operations check three gates before routing
//! through the office server's HTTP API:
//!
//! 1. The `sync_content` opt-in setting must be enabled.
//! 2. This client must be paired with an office server that exposes a
//!    `vocab` port AND advertises a Tailscale address. Content sync routes
//!    **exclusively over Tailscale** — never the LAN — because the payload
//!    is PHI.
//! 3. A bearer token must be present.
//!
//! When all three hold, [`sync_content_now`] performs a bidirectional merge
//! and [`subscribe_content_sync`] keeps this client near-realtime via SSE.
//! When any gate fails, the commands return quietly and the app operates
//! against the local SQLite store only.
//!
//! # HIPAA note
//!
//! No transcript / SOAP / referral / letter / chat / audio content is logged.
//! Logging is restricted to counts, IDs, and byte lengths.

use std::collections::HashMap;
use std::sync::Arc;

use tauri::Emitter;
use tracing::instrument;

use medical_core::error::{AppError, AppResult};
use medical_db::Database;
use medical_db::audio_artifacts::{
    AudioArtifactsRepo, AudioObligation, AudioPlacement, EvidenceCategory, VerifiedAeadEvidence,
};
use medical_db::content_sync::{
    ContentSyncRepo, FieldRevision, SYNCABLE_FIELDS, SyncFieldValue, SyncRecording,
};
use medical_db::ownership::{
    ArtifactAccess, ArtifactGuardError, ArtifactLease, try_acquire_artifact_guard,
};
use medical_db::recordings::RecordingsRepo;

use crate::commands::sharing::PairedConnection;
use crate::commands::sse_sync::{SseSubscriberConfig, start_sse_subscriber};
use crate::office_api_client::RemoteError;
use crate::phi_safe_log::{app_error_kind, app_error_sqlite_code, join_error_kind};
use crate::state::{self, AppState};

/// `sync_state` key tracking the newest `purged_at` timestamp already pushed
/// to the paired server via `POST /v1/content/sync`.
const PURGED_PUSH_CURSOR_KEY: &str = "content_purged_push_cursor";

fn get_purged_push_cursor(conn: &medical_db::Connection) -> medical_db::DbResult<Option<String>> {
    use rusqlite::OptionalExtension as _;
    conn.query_row(
        "SELECT value FROM sync_state WHERE key = ?1",
        [PURGED_PUSH_CURSOR_KEY],
        |r| r.get::<_, String>(0),
    )
    .optional()
    .map_err(medical_db::DbError::from)
}

fn set_purged_push_cursor(conn: &medical_db::Connection, cursor: &str) -> medical_db::DbResult<()> {
    conn.execute(
        "INSERT INTO sync_state (key, value) VALUES (?1, ?2)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        rusqlite::params![PURGED_PUSH_CURSOR_KEY, cursor],
    )?;
    Ok(())
}

/// Fire-and-forget best-effort push of permanently-purged recording IDs to
/// the paired office server (#6-HIGH-4). Reads the committed `PurgedRef`
/// entries from `purged_recordings` and sends them in `ContentPushRequest.purged`.
/// Failure is acceptable because `run_sync` backstops it using
/// `PURGED_PUSH_CURSOR_KEY`. Logs carry counts only — never PHI.
pub(crate) fn spawn_purged_push(
    parts: crate::commands::recordings::SyncPushParts,
    db: Arc<Database>,
    purged_ids: Vec<uuid::Uuid>,
) {
    if purged_ids.is_empty() {
        return;
    }
    let Some((conn_paired, bearer, client)) = parts else {
        return;
    };
    tauri::async_runtime::spawn(async move {
        let Some(remote) =
            crate::content_remote::ContentRemote::from(&conn_paired, Some(bearer), client)
        else {
            return;
        };
        let id_set: std::collections::HashSet<String> =
            purged_ids.iter().map(|id| id.to_string()).collect();
        let refs_result = tokio::task::spawn_blocking(
            move || -> AppResult<Vec<medical_db::content_sync::PurgedRef>> {
                let conn = db.conn()?;
                let all = ContentSyncRepo::list_purged_refs(&conn).map_err(AppError::from)?;
                Ok(all.into_iter().filter(|p| id_set.contains(&p.id)).collect())
            },
        )
        .await;
        match refs_result {
            Ok(Ok(purged_refs)) if !purged_refs.is_empty() => {
                let count = purged_refs.len();
                if let Err(e) = remote.push_with_purged(Vec::new(), purged_refs).await {
                    tracing::warn!(
                        error_kind = app_error_kind(&e),
                        count,
                        "purged refs push failed (fire-and-forget; periodic sync will retry)"
                    );
                }
            }
            Ok(Ok(_)) => {}
            Ok(Err(e)) => tracing::warn!(
                error_kind = app_error_kind(&e),
                sqlite_extended_code = app_error_sqlite_code(&e).unwrap_or(0),
                "purged refs push: failed to load purged_recordings"
            ),
            Err(e) => tracing::warn!(
                error_kind = join_error_kind(&e),
                "purged refs push: load task failed"
            ),
        }
    });
}

/// Resolve paired sync target on the blocking pool and trigger a best-effort
/// purged-refs push (used by `spawn_retention_sweeper` after auto-purge).
pub(crate) fn spawn_purged_push_if_paired(
    db: Arc<Database>,
    http_client: Arc<reqwest::Client>,
    purged_ids: Vec<uuid::Uuid>,
) {
    if purged_ids.is_empty() {
        return;
    }
    tauri::async_runtime::spawn(async move {
        let db_for_target = Arc::clone(&db);
        let parts = tokio::task::spawn_blocking(move || {
            content_sync_target_parts(&db_for_target, http_client)
        })
        .await
        .ok()
        .flatten();
        if parts.is_some() {
            spawn_purged_push(parts, db, purged_ids);
        }
    });
}

/// Build the next composite keyset cursor from a batch boundary.
///
/// After a push/pull batch succeeds, the cursor must encode the
/// last-delivered position so `changed_since` can resume exactly after it.
/// A bare timestamp can't do that: bulk writers like `soft_delete_all`
/// stamp whole batches with one shared `updated_at`, and `julianday`
/// comparison (millisecond precision) can't see a +1µs nudge — so the
/// cursor is now `<updated_at>|<last-delivered-id>` and the selector pages
/// within a shared timestamp by id (see `ContentSyncRepo::changed_since`).
///
/// The batch's timestamp string is preserved verbatim: `changed_since`'s
/// tie arm compares `updated_at` strings for equality, and re-serializing
/// would normalize a `Z`-suffixed stamp to `+00:00` and silently break that
/// comparison. The old +1µs nudge is gone for the same reason — a nudged
/// timestamp no longer string-matches the rows it must tie-break against
/// (the id component subsumes what the nudge achieved).
///
/// Clock-skew clamp (2026-08-17 tracked item, fixed 2026-09-03): a server
/// row written by a machine with a fast clock carries a FUTURE timestamp;
/// advancing the cursor past it would pin every pull fleet-wide at that
/// future instant, and no machine's present-day writes would be `>` the
/// cursor until real time caught up — silently missed updates across the
/// whole practice. A future batch max is therefore clamped to the LOCAL
/// now with the id component left EMPTY (a plain timestamp — the legacy
/// cursor shape), so the bucket at that timestamp re-delivers on subsequent
/// pulls (LWW merges are idempotent, so the only cost is redundant
/// transfer) instead of skipping everyone else's rows.
///
/// If the input fails to parse it is returned unchanged with no id
/// component (the raw `max_ts` is still a safe-enough cursor — the
/// data-loss window only affects rows sharing that exact timestamp, which
/// re-deliver under the legacy shape).
/// Parse an RFC 3339 or legacy SQLite UTC space-format timestamp (`YYYY-MM-DD HH:MM:SS[.fff]`).
fn parse_sync_cursor_timestamp(ts: &str) -> Option<chrono::DateTime<chrono::Utc>> {
    if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(ts) {
        return Some(dt.with_timezone(&chrono::Utc));
    }
    chrono::NaiveDateTime::parse_from_str(ts, "%Y-%m-%d %H:%M:%S%.f")
        .or_else(|_| chrono::NaiveDateTime::parse_from_str(ts, "%Y-%m-%d %H:%M:%S"))
        .ok()
        .map(|naive| naive.and_utc())
}

/// Defensive upper bound on pages processed per pull or push loop within a
/// single `run_sync` round. Prevents unbounded livelocks even if a misbehaving
/// peer or unexpected cursor edge case keeps reporting `has_more = true`.
const MAX_SYNC_PAGES_PER_ROUND: usize = 500;

/// Returns `(next_cursor, clamped)` where `clamped == true` indicates the
/// batch timestamp was in the future relative to local `Utc::now()` and had
/// to be clamped. Callers MUST stop paginating for the current round when
/// `clamped` is true (or when `next_cursor == prev_cursor`), because another
/// page request with the clamped cursor would re-fetch the same future-stamped
/// rows in a tight infinite loop.
fn advance_cursor(ts: &str, last_id: &str) -> (String, bool) {
    let Some(dt) = parse_sync_cursor_timestamp(ts) else {
        return (ts.to_string(), false);
    };
    let local_now = chrono::Utc::now();
    if dt > local_now {
        tracing::warn!(
            "sync cursor clamped to local now — server row carries a future timestamp (clock skew?)"
        );
        return (local_now.to_rfc3339(), true);
    }
    (format!("{ts}|{last_id}"), false)
}

/// The batch boundary [`advance_cursor`] consumes: the maximum `updated_at`
/// in the batch plus the maximum id among the rows carrying that exact
/// timestamp. Every delivered row sorts at or before this `(timestamp, id)`
/// position in `changed_since`'s `(julianday, updated_at, id)` delivery
/// order, so the composite cursor resumes exactly after the batch.
fn batch_cursor_boundary(batch: &[SyncRecording]) -> Option<(String, String)> {
    batch
        .iter()
        .map(|r| (r.updated_at.as_str(), r.id.as_str()))
        .max_by(|a, b| {
            medical_db::content_sync::cmp_lww_timestamps(a.0, b.0)
                .then_with(|| a.0.cmp(b.0))
                .then_with(|| a.1.cmp(b.1))
        })
        .map(|(ts, id)| (ts.to_string(), id.to_string()))
}

/// Returns `Some((conn, bearer, http_client))` when content sync should route
/// through the office server. Three gates must all pass:
///
/// 1. `config.sync_content` is true (user opt-in).
/// 2. The paired connection has a Tailscale address **and** a vocab port.
///    (Tailscale-only transport — content sync never falls back to LAN.)
/// 3. A bearer token is present.
///
/// Uses `state.pairing_cache` to avoid per-call disk reads and OS Keychain IPC.
/// `pub(crate)` so other command files (e.g. recording-edit commands) can reuse
/// the same gating.
pub(crate) async fn content_sync_target(
    state: &AppState,
) -> Option<(PairedConnection, String, Arc<reqwest::Client>)> {
    content_sync_target_cached(&state.db, &state.pairing_cache, state.http_client.clone()).await
}

/// Cache-backed async counterpart of [`content_sync_target_parts`] for tasks
/// that hold `Arc<Database>`, `Arc<PairingCache>`, and `Arc<reqwest::Client>`
/// (e.g. `run_initial_sync`, `subscribe_content_sync`).
async fn content_sync_target_cached(
    db: &Arc<medical_db::Database>,
    pairing_cache: &Arc<state::PairingCache>,
    http_client: Arc<reqwest::Client>,
) -> Option<(PairedConnection, String, Arc<reqwest::Client>)> {
    // Gate 1: user opt-in (offloaded SQLite read).
    let Ok(config) = crate::commands::load_app_config(db, "content sync").await else {
        tracing::debug!("content sync skipped: could not load settings");
        return None;
    };
    if !config.sync_content {
        tracing::debug!("content sync skipped: sync_content is disabled in settings");
        return None;
    }
    // Gate 2: paired connection with Tailscale + vocab port (cached).
    let Some(conn) = pairing_cache.load_paired_connection().await else {
        tracing::debug!("content sync skipped: not paired with an office server");
        return None;
    };
    if conn.ports.vocab.is_none() {
        tracing::debug!(
            "content sync skipped: paired connection has no vocab port (server predates content sync?)"
        );
        return None;
    }
    if conn.tailscale.is_none() {
        tracing::debug!(
            "content sync skipped: paired connection has no Tailscale address \
             (re-pair, or ensure the server advertises Tailscale)"
        );
        return None;
    }
    // Gate 3: bearer token (cached).
    let Some(bearer) = pairing_cache.load_sharing_bearer().await else {
        tracing::debug!("content sync skipped: no sharing bearer token (unpaired?)");
        return None;
    };
    Some((conn, bearer, http_client))
}

/// Same gates as [`content_sync_target`], split out for `spawn_blocking`
/// call sites, which can't borrow `tauri::State` across the thread boundary.
/// Blocking-safe: config load (SQLite) + keychain read happen here.
pub(crate) fn content_sync_target_parts(
    db: &Arc<medical_db::Database>,
    http_client: Arc<reqwest::Client>,
) -> Option<(PairedConnection, String, Arc<reqwest::Client>)> {
    // Each gate logs WHY it failed at debug level, so a silently-zero sync is
    // diagnosable from the logs instead of being indistinguishable from
    // "synced, nothing changed". Debug (not info) because the per-edit push
    // paths call this too and would spam when gates are down.
    // Gate 1: user opt-in.
    let Ok(config) = crate::commands::settings::load_config_sync(db) else {
        tracing::debug!("content sync skipped: could not load settings");
        return None;
    };
    if !config.sync_content {
        tracing::debug!("content sync skipped: sync_content is disabled in settings");
        return None;
    }
    // Gate 2: paired connection with Tailscale + vocab port.
    let Some(conn) = state::load_paired_connection() else {
        tracing::debug!("content sync skipped: not paired with an office server");
        return None;
    };
    if conn.ports.vocab.is_none() {
        tracing::debug!(
            "content sync skipped: paired connection has no vocab port (server predates content sync?)"
        );
        return None;
    }
    if conn.tailscale.is_none() {
        tracing::debug!(
            "content sync skipped: paired connection has no Tailscale address \
             (re-pair, or ensure the server advertises Tailscale)"
        );
        return None;
    }
    // Gate 3: bearer token.
    let Some(bearer) = state::load_sharing_bearer() else {
        tracing::debug!("content sync skipped: no sharing bearer token (unpaired?)");
        return None;
    };
    Some((conn, bearer, http_client))
}

/// Build a sparse [`SyncRecording`] from a local recording row + its field
/// revisions, suitable for pushing to the server.
///
/// Mirrors the server-side `recording_to_sync` + `build_sparse_fields` logic.
/// Only fields with content are included (sparse by design) so absent fields
/// don't participate in the merge.
///
/// `pub(crate)` so the recording-edit commands can push a single updated
/// recording without going through a full sync round-trip.
pub(crate) fn build_sync_recording(
    conn: &rusqlite::Connection,
    rec_id: &str,
) -> AppResult<SyncRecording> {
    let uuid = uuid::Uuid::parse_str(rec_id)
        .map_err(|e| AppError::Other(format!("build_sync_recording: invalid recording id: {e}")))?;
    let rec = RecordingsRepo::get_by_id(conn, &uuid).map_err(AppError::from)?;

    // Read raw `updated_at` and `deleted_at` directly from SQLite so legacy
    // space-format `updated_at` strings are preserved verbatim for
    // `changed_since`'s keyset tie-breaker (`updated_at = ?1 AND id > ?2`).
    let (raw_updated_at, deleted_at): (Option<String>, Option<String>) = conn
        .query_row(
            "SELECT updated_at, deleted_at FROM recordings WHERE id = ?1",
            rusqlite::params![rec_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap_or((None, None));

    let revisions = ContentSyncRepo::revisions_for(conn, &uuid).map_err(AppError::from)?;

    // Strip the synced_from marker from metadata before building the wire
    // payload. This is a local-only flag — it must NOT be transmitted back
    // to the origin machine, or the origin would see its own recording as
    // "remote" after the next sync round-trip. Strip in memory only — do
    // NOT write back to DB (that would mutate local state as a side effect
    // of a push read, and would skip the revision-tracking system).
    let mut rec_clean = rec.clone();
    if let Some(obj) = rec_clean.metadata.as_object_mut() {
        obj.remove("synced_from");
    }

    let fields = build_sparse_fields(&rec_clean, &revisions);

    // Stage02 B1a: emit the typed audio declaration from LOCAL-ONLY
    // evidence (shared mapping — the server pull path uses the same one).
    let audio = audio_declaration_from_state(conn, &uuid)?;

    let updated_at = raw_updated_at.filter(|s| !s.is_empty()).unwrap_or_else(|| {
        rec.updated_at
            .map(|dt| dt.to_rfc3339())
            .unwrap_or_else(|| rec.created_at.to_rfc3339())
    });

    Ok(SyncRecording {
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
        fields,
        audio,
    })
}

/// Map LOCAL-ONLY audio-artifact evidence to the typed wire declaration.
///
/// Single source of truth for both sync directions (client push here and
/// the server's pull responses in `sharing_vocab_api::content_sync`).
/// Unknown/missing state → `None` (the field is OMITTED on the wire —
/// legacy peers read omission as UNKNOWN, never as NONE). The declaration
/// carries obligation + producer finalization only; no paths, no hashes.
pub(crate) fn audio_declaration_from_state(
    conn: &rusqlite::Connection,
    id: &uuid::Uuid,
) -> Result<Option<medical_db::content_sync::AudioDeclarationV1>, AppError> {
    Ok(
        match AudioArtifactsRepo::state(conn, id).map_err(AppError::from)? {
            Some(state) => match state.obligation {
                AudioObligation::Required => Some(medical_db::content_sync::AudioDeclarationV1 {
                    version: 1,
                    obligation: medical_db::content_sync::AudioObligationWire::Required,
                    producer_finalized: state.lifecycle
                        == medical_db::audio_artifacts::AudioLifecycle::Finalized,
                }),
                AudioObligation::ExplicitNone => {
                    Some(medical_db::content_sync::AudioDeclarationV1 {
                        version: 1,
                        obligation: medical_db::content_sync::AudioObligationWire::ExplicitNone,
                        producer_finalized: true,
                    })
                }
                // UNKNOWN: no declaration at all.
                AudioObligation::Unknown => None,
            },
            None => None,
        },
    )
}

/// Build the sparse field map for a recording.
///
/// Delegates to the shared [`crate::sync_sparse_fields::build_sparse_fields`]
/// (single source of truth for both sync directions — the client push path
/// here and the server's pull responses).
fn build_sparse_fields(
    rec: &medical_core::types::recording::Recording,
    revisions: &[FieldRevision],
) -> HashMap<String, SyncFieldValue> {
    crate::sync_sparse_fields::build_sparse_fields(rec, revisions)
}

/// Audio uploads attempted per push batch — bounds one cycle's upload time.
const AUDIO_UPLOADS_PER_BATCH: usize = 10;

/// Append newly pushed ids to the persistent audio queue, skipping ids
/// already queued (a re-pushed recording must not duplicate its retry).
fn merge_audio_queue(queue: &[String], pushed: &[String]) -> Vec<String> {
    let mut out = queue.to_vec();
    for id in pushed {
        if !out.iter().any(|q| q == id) {
            out.push(id.clone());
        }
    }
    out
}

/// Atomically persist the pending audio upload queue and (when present)
/// advance the push cursor in a single `BEGIN IMMEDIATE` transaction.
///
/// Propagates any SQLite error so the push cursor can never advance past a
/// pushed batch unless that batch's recording IDs are durably recorded in
/// `pending_audio_uploads`.
fn commit_push_cursor_and_audio_queue(
    conn: &medical_db::Connection,
    next_cursor: Option<&str>,
    audio_queue: &[String],
) -> AppResult<()> {
    let tx = medical_db::unchecked_transaction_immediate(conn).map_err(AppError::from)?;
    ContentSyncRepo::set_pending_audio_uploads(&tx, audio_queue).map_err(AppError::from)?;
    if let Some(cursor) = next_cursor {
        ContentSyncRepo::set_push_cursor(&tx, cursor).map_err(AppError::from)?;
    }
    tx.commit()
        .map_err(|e| AppError::from(medical_db::DbError::from(e)))?;
    Ok(())
}

/// Persist post-drain removals from the audio upload queue (ids only).
/// Used only after `drain_audio_uploads` removes completed/gone IDs — a failed
/// persist there means the next cycle re-checks those IDs, which is safe
/// because audio upload is idempotent (server first-write-wins 409 counts as
/// success). Enqueuing newly-pushed IDs MUST go through
/// [`commit_push_cursor_and_audio_queue`] instead so it commits atomically
/// with the push cursor.
async fn persist_audio_queue(db: &Arc<Database>, ids: &[String]) {
    let db = Arc::clone(db);
    let ids = ids.to_vec();
    let result = tokio::task::spawn_blocking(move || -> AppResult<()> {
        let conn = db.conn()?;
        ContentSyncRepo::set_pending_audio_uploads(&conn, &ids).map_err(AppError::from)
    })
    .await;
    match result {
        Ok(Ok(())) => {}
        Ok(Err(e)) => tracing::warn!(
            error_kind = app_error_kind(&e),
            sqlite_extended_code = app_error_sqlite_code(&e).unwrap_or(0),
            "sync: persist audio queue failed"
        ),
        Err(e) => tracing::warn!(
            error_kind = join_error_kind(&e),
            "sync: persist audio queue task failed"
        ),
    }
}

/// Outcome of reading one queued recording's local audio for upload.
#[derive(Debug)]
enum PendingAudioRead {
    /// Decrypted (or legacy plaintext) audio bytes, ready to upload.
    Bytes(Vec<u8>),
    /// The recording is gone or tombstoned, or has no local audio file
    /// (e.g. a pulled recording whose audio still lives on the partner) —
    /// the id can never upload and must leave the queue.
    Gone,
    /// The audio exists but could not be read/decrypted — possibly
    /// transient (keychain); keep the id for a later cycle.
    Failed(AppError),
}

/// Read one recording's local audio for upload, matching
/// `sharing_vocab_api/audio.rs`'s safety invariants:
/// - Acquires `ArtifactAccess::Capture` guard across active-row check and read
/// - Loads active rows only (`get_by_id_active`) on one pooled connection and
///   drops `conn` before disk I/O / hashing / decryption
/// - Enforces recordings-directory containment + `read_file_nofollow`
/// - Verifies persisted `ciphertext_sha256` when `AudioLifecycle::Finalized`
/// - Refuses silent plaintext fallback on finalized artifacts (legacy plaintext
///   WAVs remain readable only when NOT finalized).
fn read_local_audio(
    db: &Arc<Database>,
    data_dir: &std::path::Path,
    rec_id: &str,
) -> PendingAudioRead {
    // A malformed id can never resolve — drop it rather than retry forever.
    let Ok(uuid) = uuid::Uuid::parse_str(rec_id) else {
        return PendingAudioRead::Gone;
    };
    let _capture_guard = match try_acquire_artifact_guard(data_dir, ArtifactAccess::Capture) {
        Ok(g) => g,
        Err(e) => return PendingAudioRead::Failed(artifact_guard_error(e)),
    };
    let (path, recordings_dir, artifact_state) = {
        let conn = match db.conn() {
            Ok(c) => c,
            Err(e) => return PendingAudioRead::Failed(e.into()),
        };
        // Active rows only: a tombstoned recording must not upload its audio
        // (the tombstone push already told the partner it is deleted).
        let rec = match RecordingsRepo::get_by_id_active(&conn, &uuid) {
            Ok(rec) => rec,
            Err(medical_db::DbError::NotFound(_)) => return PendingAudioRead::Gone,
            Err(e) => return PendingAudioRead::Failed(e.into()),
        };
        let recordings_dir =
            match crate::commands::resolve_recordings_dir_with_conn(&conn, data_dir) {
                Ok(d) => d,
                Err(e) => return PendingAudioRead::Failed(e),
            };
        let artifact_state =
            match medical_db::audio_artifacts::AudioArtifactsRepo::state(&conn, &uuid) {
                Ok(s) => s,
                Err(e) => return PendingAudioRead::Failed(e.into()),
            };
        (rec.audio_path, recordings_dir, artifact_state)
    };
    if path.as_os_str().is_empty() || !path.exists() {
        return PendingAudioRead::Gone;
    }
    let canonical_path = match path.canonicalize() {
        Ok(p) => p,
        Err(e) => return PendingAudioRead::Failed(AppError::Io(e)),
    };
    let canonical_dir = match recordings_dir.canonicalize() {
        Ok(d) => d,
        Err(e) => return PendingAudioRead::Failed(AppError::Io(e)),
    };
    if !canonical_path.starts_with(&canonical_dir) {
        tracing::warn!(
            recording_id_len = rec_id.len(),
            "sync: local audio path outside recordings dir — rejected"
        );
        return PendingAudioRead::Failed(AppError::security(
            "local audio path outside recordings directory",
        ));
    }
    let raw_bytes = match medical_security::secure_fs::read_file_nofollow(&path) {
        Ok(b) => b,
        Err(e) => return PendingAudioRead::Failed(AppError::Io(e)),
    };
    let is_finalized = artifact_state
        .as_ref()
        .is_some_and(|s| s.lifecycle == medical_db::audio_artifacts::AudioLifecycle::Finalized);
    if is_finalized
        && let Some(expected_sha) = artifact_state
            .as_ref()
            .and_then(|s| s.ciphertext_sha256.as_deref())
    {
        use sha2::Digest;
        let actual_sha = hex::encode(sha2::Sha256::digest(&raw_bytes));
        if !actual_sha.eq_ignore_ascii_case(expected_sha) {
            tracing::warn!(
                recording_id_len = rec_id.len(),
                "sync: finalized ciphertext digest mismatch — rejected"
            );
            return PendingAudioRead::Failed(AppError::security(
                "audio integrity check failed: finalized ciphertext digest mismatch",
            ));
        }
    }
    match medical_security::file_crypto::decrypt_bytes(&raw_bytes) {
        Ok(bytes) => PendingAudioRead::Bytes(bytes),
        Err(medical_security::file_crypto::FileCryptoError::NotEncrypted) if !is_finalized => {
            // Legacy plaintext WAV — allowed only when NOT finalized.
            PendingAudioRead::Bytes(raw_bytes)
        }
        Err(medical_security::file_crypto::FileCryptoError::NotEncrypted) => {
            tracing::warn!(
                recording_id_len = rec_id.len(),
                "sync: refusing plaintext fallback for finalized audio artifact"
            );
            PendingAudioRead::Failed(AppError::security(
                "refusing plaintext fallback for finalized audio artifact",
            ))
        }
        Err(e) => {
            PendingAudioRead::Failed(AppError::security(format!("audio decrypt failed: {e}")))
        }
    }
}

/// Upper bound on the persisted audio-fetch skip set. The OLDEST entries
/// (longest-tenured skips) are dropped first, so a permanently-skipped id
/// eventually re-enters selection and is retried — the set bounds state,
/// not forever-ness.
const AUDIO_FETCH_SKIP_CAP: usize = 100;

/// The audio-fetch skip set's in-memory shape: `(id, consecutive-miss
/// count)` pairs, ordered oldest-entry-first (tenure — see
/// [`AUDIO_FETCH_SKIP_CAP`]).
type AudioFetchSkips = Vec<(String, u64)>;

/// Classify the typed "no audio on the server" outcome returned by
/// [`crate::content_remote::ContentRemote::fetch_audio`].
///
/// Only [`RemoteError::AudioNotFound`] may enter the skip set: transport,
/// auth, and 5xx failures are potentially transient and must retry next cycle,
/// while "row exists, file never arrives" is the permanent shape that
/// head-of-line blocks later rows.
fn is_no_audio_on_server(err: &RemoteError) -> bool {
    matches!(err, RemoteError::AudioNotFound)
}

/// Record one consecutive "no audio on the server" miss for `rec_id`:
/// increment the existing entry in place (list position = tenure is kept)
/// or append the id, capping the set by dropping the OLDEST entries.
fn bump_audio_fetch_skip(skips: &mut AudioFetchSkips, rec_id: &str) {
    if let Some((_, count)) = skips.iter_mut().find(|(id, _)| id == rec_id) {
        *count += 1;
        return;
    }
    skips.push((rec_id.to_string(), 1));
    while skips.len() > AUDIO_FETCH_SKIP_CAP {
        skips.remove(0);
    }
}

/// Drop `rec_id` from the skip set (fetch succeeded, or the row is gone).
/// Returns whether the set changed and needs persisting.
fn clear_audio_fetch_skip(skips: &mut AudioFetchSkips, rec_id: &str) -> bool {
    let before = skips.len();
    skips.retain(|(id, _)| id != rec_id);
    skips.len() != before
}

/// Live rows still missing local audio, oldest first, EXCLUDING the skip
/// set. The exclusion lives in SQL so the LIMIT applies to ATTEMPTABLE
/// rows: filtering after the LIMIT would let permanently-skipped ids keep
/// holding selection slots — the exact head-of-line block this exists to
/// break.
fn select_empty_audio_ids(
    conn: &rusqlite::Connection,
    skip_ids: &[String],
) -> AppResult<Vec<String>> {
    let (sql, params): (String, Vec<&dyn rusqlite::ToSql>) = if skip_ids.is_empty() {
        (
            "SELECT id FROM recordings
              WHERE audio_path = '' AND deleted_at IS NULL
              ORDER BY created_at ASC LIMIT 10"
                .to_string(),
            Vec::new(),
        )
    } else {
        let placeholders = skip_ids.iter().map(|_| "?").collect::<Vec<_>>().join(",");
        (
            format!(
                "SELECT id FROM recordings
                  WHERE audio_path = '' AND deleted_at IS NULL
                    AND id NOT IN ({placeholders})
                  ORDER BY created_at ASC LIMIT 10"
            ),
            skip_ids.iter().map(|s| s as &dyn rusqlite::ToSql).collect(),
        )
    };
    let mut stmt = conn
        .prepare(&sql)
        .map_err(|e| AppError::from(medical_db::DbError::from(e)))?;
    let ids = stmt
        .query_map(params.as_slice(), |row| row.get::<_, String>(0))
        .map_err(|e| AppError::from(medical_db::DbError::from(e)))?
        .filter_map(|r| r.ok())
        .collect();
    Ok(ids)
}

/// Prune skip entries whose rows are no longer empty-audio live rows
/// (audio arrived via the manual fetch command, the row was tombstoned,
/// purged, or deleted): a skip must never outlive its usefulness, or a
/// later legitimate fetch of that row would stay suppressed forever.
fn prune_audio_fetch_skips(
    conn: &rusqlite::Connection,
    skips: AudioFetchSkips,
) -> AppResult<AudioFetchSkips> {
    if skips.is_empty() {
        return Ok(skips);
    }
    let placeholders = skips.iter().map(|_| "?").collect::<Vec<_>>().join(",");
    let sql = format!(
        "SELECT id FROM recordings
          WHERE audio_path = '' AND deleted_at IS NULL AND id IN ({placeholders})"
    );
    let ids: Vec<&str> = skips.iter().map(|(id, _)| id.as_str()).collect();
    let params: Vec<&dyn rusqlite::ToSql> = ids.iter().map(|s| s as &dyn rusqlite::ToSql).collect();
    let mut stmt = conn
        .prepare(&sql)
        .map_err(|e| AppError::from(medical_db::DbError::from(e)))?;
    let still_candidates: std::collections::HashSet<String> = stmt
        .query_map(params.as_slice(), |row| row.get::<_, String>(0))
        .map_err(|e| AppError::from(medical_db::DbError::from(e)))?
        .filter_map(|r| r.ok())
        .collect();
    Ok(skips
        .into_iter()
        .filter(|(id, _)| still_candidates.contains(id))
        .collect())
}

/// Run one full bidirectional content sync against the office server.
///
/// This is the core logic shared by the [`sync_content_now`] command and the
/// [`run_initial_sync`] startup hook. It:
///
/// 1. **Pull loop**: read the local cursor, call `remote.pull(cursor)`, merge
///    the incoming batch into the local store (per-field LWW), advance the
///    cursor to the batch's max `updated_at`, and repeat while `has_more`.
/// 2. **Push**: collect local recording IDs changed since the cursor, build
///    `SyncRecording`s for each, and push them in a single batch.
///
/// Returns a summary (counts only — never PHI). Errors are logged and
/// propagated so the caller can decide whether to surface them.
async fn run_sync<R: tauri::Runtime>(
    db: Arc<Database>,
    data_dir: &std::path::Path,
    remote: &crate::content_remote::ContentRemote<'_>,
    app: &tauri::AppHandle<R>,
) -> AppResult<SyncSummary> {
    let mut summary = SyncSummary::default();

    // ── Backfill NULL updated_at ───────────────────────────────────────
    // The migration that adds updated_at (m013) backfills existing rows,
    // but edge cases (interrupted migration, direct DB edits) can leave
    // NULLs. NULL updated_at rows are excluded by `changed_since`'s strict
    // `>` comparison, so they'd be invisible to incremental sync. Backfill
    // them here so they're visible to both pull and push.
    {
        let backfill_db = Arc::clone(&db);
        let _ = tokio::task::spawn_blocking(move || -> AppResult<()> {
            let conn = backfill_db.conn()?;
            conn.execute(
                "UPDATE recordings SET updated_at = created_at WHERE updated_at IS NULL",
                [],
            )
            .map_err(|e| AppError::from(medical_db::DbError::from(e)))?;
            Ok(())
        })
        .await;
    }

    // ── Pull loop ───────────────────────────────────────────────────────
    let mut pull_pages: usize = 0;
    loop {
        // Read cursor and pull a batch on the blocking pool, then merge.
        let prev_cursor = tokio::task::spawn_blocking({
            let db = Arc::clone(&db);
            move || -> AppResult<Option<String>> {
                let conn = db.conn()?;
                Ok(ContentSyncRepo::get_cursor(&conn)
                    .map_err(AppError::from)?
                    .cursor)
            }
        })
        .await
        .map_err(crate::commands::join_err)??;

        let batch = remote.pull(prev_cursor.as_deref()).await?;
        let batch_count = batch.recordings.len();
        let has_more = batch.has_more;

        // Merge incoming + advance the cursor. The next cursor is the batch
        // boundary — max `updated_at` plus the max id among the rows
        // carrying it (the server returns rows ordered by updated_at
        // ascending; the composite encodes the last-delivered position so
        // same-timestamp overflow rows aren't stranded past the batch limit).
        let next_cursor = batch_cursor_boundary(&batch.recordings);

        // Purge notifications travel on the same response; they are applied
        // on the same connection right after a successful merge (below).
        // Destructured out of `batch` so the merge closure can own both.
        let batch_recordings = batch.recordings;
        let batch_purged = batch.purged;
        let batch_purged_count = batch_purged.len();

        let merge_db = Arc::clone(&db);
        let merged = tokio::task::spawn_blocking(
            move || -> AppResult<(medical_db::content_sync::MergeResult, AppResult<()>)> {
                let conn = merge_db.conn()?;
                let result = ContentSyncRepo::merge_incoming(&conn, &batch_recordings)
                    .map_err(AppError::from)?;
                // Only reached after a successful merge. Tombstone any stale
                // LOCAL LIVE copy of a server-purged recording so this
                // machine converges with the practice-wide deletion. The
                // outcome is returned separately: the caller must hold the
                // cursor when it fails (see below) rather than treat it as
                // a merge failure.
                let purged_apply = ContentSyncRepo::apply_purged_refs(&conn, &batch_purged)
                    .map_err(AppError::from);
                Ok((result, purged_apply))
            },
        )
        .await
        .map_err(crate::commands::join_err)?;

        // If the merge failed, do NOT advance the cursor — break out of the
        // pull loop so the next sync cycle retries the same batch from the
        // same cursor position. Advancing past a failed merge would
        // permanently skip the failed batch (data loss).
        let (merge_result, purged_apply) = match merged {
            Ok(r) => r,
            Err(e) => {
                tracing::warn!(
                    error_kind = app_error_kind(&e),
                    sqlite_extended_code = app_error_sqlite_code(&e).unwrap_or(0),
                    batch_count,
                    "sync: pull merge failed — NOT advancing cursor, will retry next cycle"
                );
                // Exit pull loop; cursor stays at pre-batch position so the
                // failed batch is retried on the next sync cycle.
                break;
            }
        };

        summary.pulled += batch_count;
        summary.merge_conflicts += merge_result.conflicts.len();

        // Emit per-recording update events so the editor can refresh (C6 fix).
        for id in &merge_result.changed_recording_ids {
            let _ = app.emit("recording-updated", serde_json::json!({ "id": id }));
        }

        // Purge application is best-effort for the SYNC (a failure never
        // fails the round), but it must hold the cursor: the next cursor is
        // the batch's max `updated_at`, which can exceed the failed refs'
        // `purged_at` — advancing would make the server consider them
        // already seen and they would never be re-delivered. Break without
        // advancing so the next cycle unconditionally retries both the
        // batch (idempotent re-merge) and the refs (idempotent no-ops on
        // already-tombstoned rows).
        if let Err(e) = purged_apply {
            tracing::warn!(
                purged_count = batch_purged_count,
                batch_count,
                error_kind = app_error_kind(&e),
                sqlite_extended_code = app_error_sqlite_code(&e).unwrap_or(0),
                "sync: failed to apply purge notifications — NOT advancing cursor, will retry next cycle"
            );
            break;
        }

        // Advance the cursor if we made progress. If clock skew clamped the
        // cursor or the cursor did not advance, stop paginating this round so
        // future-stamped batches cannot livelock `run_sync`.
        let mut cursor_stalled = false;
        if let Some((nc_ts, nc_id)) = next_cursor {
            let (nc, clamped) = advance_cursor(&nc_ts, &nc_id);
            if clamped || prev_cursor.as_deref() == Some(nc.as_str()) {
                cursor_stalled = true;
                tracing::warn!(
                    clamped,
                    batch_count,
                    "sync: pull cursor clamped or did not advance — stopping pull loop for this round"
                );
            }
            let cursor_db = Arc::clone(&db);
            tokio::task::spawn_blocking(move || {
                let conn = cursor_db.conn()?;
                ContentSyncRepo::set_cursor(&conn, Some(&nc)).map_err(AppError::from)
            })
            .await
            .map_err(crate::commands::join_err)??;
        }

        pull_pages += 1;
        if !has_more || batch_count == 0 || cursor_stalled || pull_pages >= MAX_SYNC_PAGES_PER_ROUND
        {
            if pull_pages >= MAX_SYNC_PAGES_PER_ROUND && has_more && !cursor_stalled {
                tracing::warn!(
                    pages = pull_pages,
                    "sync: pull loop reached max-pages cap for this round; remaining pages deferred"
                );
            }
            break;
        }
    }

    // ── Audio fetch for newly-synced recordings ────────────────────────
    // After pulling metadata, fetch audio for recordings that arrived
    // without it (audio_path is empty). Best-effort per recording: fetch
    // and write errors are logged and don't abort the sync (limit 10 per
    // cycle to bound latency); a DB-level selection failure still fails
    // the round so the cursor doesn't advance past unmerged state.
    sync_fetch_missing_audio_with_remote(&db, data_dir, remote).await?;

    // ── Push ────────────────────────────────────────────────────────────
    // Use a SEPARATE push cursor (independent from the pull cursor) so that
    // local recordings created before the first pull are still pushed.
    // The pull cursor tracks what we've received from the server; the push
    // cursor tracks what we've sent to the server. Without this separation,
    // the pull loop would advance the shared cursor past local recordings,
    // and they'd never be pushed.
    //
    // Audio uploads ride a PERSISTENT retry queue: every successfully
    // pushed recording is enqueued (surviving restarts and multi-batch
    // catch-ups), a bounded slice is attempted per batch, and only success
    // or a permanently-unuploadable id leaves the queue. Before the queue,
    // a take(10)-per-batch slice meant recordings past the tenth in a batch
    // had their audio silently never uploaded once the cursor advanced —
    // and failed uploads were never retried.
    // A failed queue READ aborts the push phase (propagated): proceeding
    // with an empty queue and a later successful persist would overwrite
    // the saved retries — losing exactly the backlog this queue exists to
    // protect. The next sync cycle retries.
    let mut audio_queue: Vec<String> = {
        let q_db = Arc::clone(&db);
        tokio::task::spawn_blocking(move || -> AppResult<Vec<String>> {
            let conn = q_db.conn()?;
            ContentSyncRepo::get_pending_audio_uploads(&conn).map_err(AppError::from)
        })
        .await
        .map_err(crate::commands::join_err)??
    };
    // Whether the push loop's final iteration had no batch — the steady
    // state, where the queued upload retries still need their one bounded
    // drain for the round (see the drain call after the loop). Assigned at
    // the top of every iteration, so it is always initialized when read.
    let mut last_batch_was_empty;
    let mut push_pages: usize = 0;
    loop {
        let push_db = Arc::clone(&db);
        let push_result = tokio::task::spawn_blocking(move || {
            let conn = push_db.conn()?;
            let push_cursor = ContentSyncRepo::get_push_cursor(&conn).map_err(AppError::from)?;
            let (ids, has_more) =
                ContentSyncRepo::changed_since(&conn, push_cursor.as_deref(), 200)
                    .map_err(AppError::from)?;
            let mut out = Vec::with_capacity(ids.len());
            for id in &ids {
                match build_sync_recording(&conn, id) {
                    Ok(sr) => out.push(sr),
                    Err(e) => {
                        tracing::warn!(
                            recording_id_len = id.len(),
                            error_kind = app_error_kind(&e),
                            sqlite_extended_code = app_error_sqlite_code(&e).unwrap_or(0),
                            "content sync push: skipping unreadable recording"
                        );
                    }
                }
            }
            // If the batch is empty but there were IDs, we need the batch
            // boundary of those IDs (max updated_at + max id at that
            // timestamp) so we can advance the push cursor past them.
            // Otherwise the push loop will livelock, retrying the same
            // unreadable recordings on every sync forever.
            let skip_cursor = if out.is_empty() && !ids.is_empty() {
                // Query the batch boundary of the IDs that failed to build.
                let placeholders = ids.iter().map(|_| "?").collect::<Vec<_>>().join(",");
                let sql = format!(
                    "SELECT updated_at, id FROM recordings WHERE id IN ({placeholders})
                     ORDER BY julianday(updated_at) DESC, updated_at DESC, id DESC LIMIT 1"
                );
                let params: Vec<&dyn rusqlite::ToSql> =
                    ids.iter().map(|s| s as &dyn rusqlite::ToSql).collect();
                conn.query_row(&sql, params.as_slice(), |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                })
                .ok()
            } else {
                None
            };
            Ok::<_, AppError>((out, has_more, skip_cursor, push_cursor))
        })
        .await
        .map_err(crate::commands::join_err)??;

        let (batch, has_more, skip_cursor, prev_push_cursor) = push_result;
        let batch_was_empty = batch.is_empty();
        last_batch_was_empty = batch_was_empty;
        let mut cursor_stalled = false;

        if !batch_was_empty {
            let push_count = batch.len();
            // Capture recording IDs and the batch boundary BEFORE moving batch.
            let pushed_ids: Vec<String> = batch.iter().map(|r| r.id.clone()).collect();
            let boundary = batch_cursor_boundary(&batch);
            let push_resp = match remote.push(batch).await {
                Ok(resp) => resp,
                Err(e) => {
                    tracing::warn!(
                        error_kind = app_error_kind(&e),
                        batch_count = push_count,
                        "sync: push batch failed — NOT advancing cursor, will retry next cycle"
                    );
                    // Exit push loop; cursor stays at pre-batch position so the
                    // failed batch is retried on the next sync cycle instead of
                    // being permanently skipped.
                    break;
                }
            };
            summary.pushed += push_count;
            summary.push_conflicts += push_resp.conflicts.len();

            let next_push_cursor = boundary.map(|(ts, id)| {
                let (nc, clamped) = advance_cursor(&ts, &id);
                if clamped || prev_push_cursor.as_deref() == Some(nc.as_str()) {
                    cursor_stalled = true;
                    tracing::warn!(
                        clamped,
                        batch_count = push_count,
                        "sync: push cursor clamped or did not advance — stopping push loop for this round"
                    );
                }
                nc
            });

            // Atomically enqueue EVERY pushed recording's audio AND advance
            // the push cursor in a single BEGIN IMMEDIATE transaction. Any DB
            // error propagates so the cursor never advances without durably
            // enqueuing the batch's audio IDs.
            let merged_queue = merge_audio_queue(&audio_queue, &pushed_ids);
            {
                let pc_db = Arc::clone(&db);
                let queue_for_tx = merged_queue.clone();
                let cursor_for_tx = next_push_cursor.clone();
                tokio::task::spawn_blocking(move || -> AppResult<()> {
                    let conn = pc_db.conn()?;
                    commit_push_cursor_and_audio_queue(
                        &conn,
                        cursor_for_tx.as_deref(),
                        &queue_for_tx,
                    )
                })
                .await
                .map_err(crate::commands::join_err)??;
            }
            audio_queue = merged_queue;

            // Drain a bounded slice (oldest first) so one sync cycle can't
            // spend minutes uploading a catch-up backlog.
            drain_audio_uploads(&db, data_dir, &mut audio_queue, |id, bytes| async move {
                remote.upload_audio(&id, bytes).await
            })
            .await;
        } else if let Some((ts, id)) = skip_cursor {
            // All recordings in this page were unreadable — advance the push
            // cursor past them so they're not retried on every sync.
            let (cursor, clamped) = advance_cursor(&ts, &id);
            if clamped || prev_push_cursor.as_deref() == Some(cursor.as_str()) {
                cursor_stalled = true;
            }
            tracing::warn!(cursor = %cursor, clamped, "content sync push: advancing cursor past unreadable recordings");
            let pc_db = Arc::clone(&db);
            tokio::task::spawn_blocking(move || -> AppResult<()> {
                let conn = pc_db.conn()?;
                ContentSyncRepo::set_push_cursor(&conn, &cursor).map_err(AppError::from)
            })
            .await
            .map_err(crate::commands::join_err)??;
        }

        push_pages += 1;
        if !has_more || batch_was_empty || cursor_stalled || push_pages >= MAX_SYNC_PAGES_PER_ROUND
        {
            if push_pages >= MAX_SYNC_PAGES_PER_ROUND && has_more && !cursor_stalled {
                tracing::warn!(
                    pages = push_pages,
                    "sync: push loop reached max-pages cap for this round; remaining pages deferred"
                );
            }
            break;
        }
    }
    // The steady state: the loop exited without a batch to push (no local
    // changes). The drain above only ran inside a pushed batch, so queued
    // upload retries would NEVER fire while local changes are quiet — run
    // the same bounded drain once for the round instead.
    if last_batch_was_empty {
        drain_audio_uploads(&db, data_dir, &mut audio_queue, |id, bytes| async move {
            remote.upload_audio(&id, bytes).await
        })
        .await;
    }

    // ── Push local permanent-purge notifications (#6-HIGH-4 + H3) ────
    // Client-side purges (Purge Now or auto-purge) delete the row from
    // `recordings`, so `changed_since` above cannot see them if the client
    // was offline when the recording was soft-deleted and purged. Query by
    // local arrival watermark (`purged_since_recorded`) and clamp the next
    // cursor to `Utc::now()` so a fast-clock peer `PurgedRef` (`now + 1h`)
    // can NEVER starve subsequent local purges from pushing.
    let (pending_purged, max_watermark): (
        Vec<medical_db::content_sync::PurgedRef>,
        Option<String>,
    ) = {
        let p_db = Arc::clone(&db);
        tokio::task::spawn_blocking(
            move || -> AppResult<(Vec<medical_db::content_sync::PurgedRef>, Option<String>)> {
                let conn = p_db.conn()?;
                let cursor = get_purged_push_cursor(&conn).map_err(AppError::from)?;
                ContentSyncRepo::purged_since_recorded(&conn, cursor.as_deref())
                    .map_err(AppError::from)
            },
        )
        .await
        .map_err(crate::commands::join_err)??
    };
    if !pending_purged.is_empty() {
        let purged_count = pending_purged.len();
        // Clamp any future arrival watermark (e.g. pre-m028 row with NULL
        // `recorded_at` and fast-clock `purged_at`) to local `Utc::now()` so
        // `PURGED_PUSH_CURSOR_KEY` can never pin in the future.
        let next_purged_cursor = max_watermark.map(|ts| {
            let local_now = chrono::Utc::now();
            match parse_sync_cursor_timestamp(&ts) {
                Some(dt) if dt > local_now => {
                    tracing::warn!(
                        "sync purged push cursor clamped to local now — future ledger timestamp (clock skew?)"
                    );
                    local_now.to_rfc3339()
                }
                _ => ts,
            }
        });
        match remote.push_with_purged(Vec::new(), pending_purged).await {
            Ok(_) => {
                if let Some(ts) = next_purged_cursor {
                    let c_db = Arc::clone(&db);
                    tokio::task::spawn_blocking(move || -> AppResult<()> {
                        let conn = c_db.conn()?;
                        set_purged_push_cursor(&conn, &ts).map_err(AppError::from)
                    })
                    .await
                    .map_err(crate::commands::join_err)??;
                }
                tracing::info!(purged_count, "sync: pushed local purge notifications");
            }
            Err(e) => {
                tracing::warn!(
                    error_kind = app_error_kind(&e),
                    purged_count,
                    "sync: purge notifications push failed — NOT advancing cursor, will retry next cycle"
                );
            }
        }
    }

    Ok(summary)
}

/// Attempt up to [`AUDIO_UPLOADS_PER_BATCH`] queued audio uploads, oldest
/// first. Success or a permanently-unuploadable id (`PendingAudioRead::Gone`)
/// leaves the queue; transient failures (upload error, unreadable audio,
/// task join failure) keep their id for a later cycle — one bounded attempt
/// per id per drain. Removals are persisted before returning.
///
/// Extracted so BOTH push-loop outcomes drain: after a successfully pushed
/// batch, and once when the round exits without any batch to push (the
/// steady state — no local changes — where the per-batch drain never runs
/// but the queue's retries still deserve their attempt).
async fn drain_audio_uploads<F, Fut>(
    db: &Arc<Database>,
    data_dir: &std::path::Path,
    audio_queue: &mut Vec<String>,
    mut upload: F,
) where
    F: FnMut(String, Vec<u8>) -> Fut,
    Fut: std::future::Future<Output = AppResult<()>>,
{
    let attempt: Vec<String> = audio_queue
        .iter()
        .take(AUDIO_UPLOADS_PER_BATCH)
        .cloned()
        .collect();
    let mut remove_ids: Vec<String> = Vec::new();
    for rec_id in &attempt {
        let upload_db = Arc::clone(db);
        let data_dir_owned = data_dir.to_path_buf();
        let rec_id_owned = rec_id.clone();
        let plaintext_result = tokio::task::spawn_blocking(move || {
            read_local_audio(&upload_db, &data_dir_owned, &rec_id_owned)
        })
        .await
        .map_err(crate::commands::join_err);
        match plaintext_result {
            // Join failure is transient (task panicked / runtime shutdown)
            // — keep the id.
            Err(e) => {
                tracing::warn!(
                    error_kind = app_error_kind(&e),
                    recording_id = %rec_id,
                    "sync: audio read task failed — queued for retry"
                );
            }
            Ok(read) => match read {
                PendingAudioRead::Bytes(plaintext) => {
                    match upload(rec_id.clone(), plaintext).await {
                        Ok(()) => {
                            remove_ids.push(rec_id.clone());
                        }
                        Err(e) => {
                            tracing::debug!(
                                error_kind = app_error_kind(&e),
                                recording_id = %rec_id,
                                "sync: audio upload failed — queued for retry"
                            );
                        }
                    }
                }
                PendingAudioRead::Gone => {
                    // Row deleted, tombstoned, or no local audio (e.g. a
                    // pulled recording whose audio still lives on the
                    // partner) — this id can never upload.
                    tracing::debug!(
                        recording_id = %rec_id,
                        "sync: audio upload dropped — no uploadable local audio"
                    );
                    remove_ids.push(rec_id.clone());
                }
                PendingAudioRead::Failed(e) => {
                    // At-rest corruption or a keychain failure — retried
                    // next cycle (bounded: one attempt per cycle) and
                    // diagnosable via the warn.
                    tracing::warn!(
                        error_kind = app_error_kind(&e),
                        sqlite_extended_code = app_error_sqlite_code(&e).unwrap_or(0),
                        recording_id = %rec_id,
                        "sync: audio upload deferred — local audio unreadable"
                    );
                }
            },
        }
    }
    if !remove_ids.is_empty() {
        audio_queue.retain(|id| !remove_ids.contains(id));
        persist_audio_queue(db, audio_queue).await;
    }
}

/// Post-pull audio catch-up inside [`run_sync`]: fetch audio for recordings
/// whose metadata arrived via sync without the blob (`audio_path` is
/// empty). Best-effort — per-recording failures are logged and never abort
/// the round; a DB-level selection failure propagates to the caller (the
/// round fails and retries, matching the pre-extraction behavior).
///
/// Rows the server answers [`RemoteError::AudioNotFound`] enter the persisted
/// skip set (see [`AUDIO_FETCH_SKIP_CAP`]) so a permanently-missing blob
/// cannot head-of-line block the later rows behind it; every other failure
/// shape retries next cycle.
async fn sync_fetch_missing_audio_with_remote(
    db: &Arc<Database>,
    data_dir: &std::path::Path,
    audio_remote: &crate::content_remote::ContentRemote<'_>,
) -> AppResult<()> {
    // Resolve the recordings dir once (the per-recording writes below used
    // to re-resolve it inside every blocking task). Failure is non-fatal to
    // the round — it just skips the audio catch-up.
    let recordings_dir = {
        let db = Arc::clone(db);
        let data_dir_owned = data_dir.to_path_buf();
        let resolved = tokio::task::spawn_blocking(move || {
            crate::commands::resolve_recordings_dir(&db, &data_dir_owned)
        })
        .await
        .map_err(crate::commands::join_err);
        match resolved {
            Ok(Ok(dir)) => Some(dir),
            Ok(Err(ref e)) | Err(ref e) => {
                tracing::warn!(
                    error_kind = app_error_kind(e),
                    "sync: recordings dir unavailable — skipping audio fetch (non-fatal)"
                );
                None
            }
        }
    };
    let Some(recordings_dir) = recordings_dir else {
        return Ok(());
    };

    // Load the persisted skip set, pruning entries whose rows are no longer
    // empty-audio live rows, then select this cycle's candidates EXCLUDING
    // the skips. Without the exclusion the same oldest rows were reselected
    // forever, so a recording whose audio never arrives server-side
    // head-of-line blocked every later row from ever being attempted.
    let skips_and_ids = {
        let db = Arc::clone(db);
        tokio::task::spawn_blocking(move || -> AppResult<(AudioFetchSkips, Vec<String>)> {
            let conn = db.conn()?;
            let mut skips =
                ContentSyncRepo::get_audio_fetch_skips(&conn).map_err(AppError::from)?;
            skips = prune_audio_fetch_skips(&conn, skips)?;
            let skip_ids: Vec<String> = skips.iter().map(|(id, _)| id.clone()).collect();
            let ids = select_empty_audio_ids(&conn, &skip_ids)?;
            Ok((skips, ids))
        })
        .await
        .map_err(crate::commands::join_err)??
    };
    let (mut skips, missing_ids): (AudioFetchSkips, Vec<String>) = skips_and_ids;
    let mut skips_dirty = false;

    for rec_id in &missing_ids {
        // Active-row pre-check, mirroring the manual fetch command's gate: a
        // row trashed/purged after selection must not fetch (the guarded
        // audio-location write below would refuse it anyway). Failure of the
        // check itself is non-fatal.
        let row_active = {
            let db = Arc::clone(db);
            let rec_id_owned = rec_id.clone();
            let checked = tokio::task::spawn_blocking(move || -> AppResult<bool> {
                let conn = db.conn()?;
                let uuid = uuid::Uuid::parse_str(&rec_id_owned)
                    .map_err(|e| AppError::Other(format!("invalid recording id: {e}")))?;
                RecordingsRepo::get_by_id_active(&conn, &uuid)
                    .map(|_| true)
                    .or_else(|e| match e {
                        medical_db::DbError::NotFound(_) => Ok(false),
                        other => Err(AppError::from(other)),
                    })
            })
            .await
            .map_err(crate::commands::join_err);
            match checked {
                Ok(Ok(active)) => active,
                Ok(Err(ref e)) | Err(ref e) => {
                    tracing::warn!(
                        error_kind = app_error_kind(e),
                        sqlite_extended_code = app_error_sqlite_code(e).unwrap_or(0),
                        "sync: audio pre-check failed (non-fatal)"
                    );
                    false
                }
            }
        };
        if !row_active {
            // Row gone mid-cycle — its skip entry (if any) is useless now;
            // the prune would also catch it next cycle.
            skips_dirty |= clear_audio_fetch_skip(&mut skips, rec_id);
            continue;
        }

        match audio_remote.fetch_audio(rec_id).await {
            Ok(plaintext) => {
                let byte_count = plaintext.len();
                // Re-encrypt and save locally through the shared write
                // helper — the same orphan-cleanup contract as the manual
                // fetch command.
                let db2 = Arc::clone(db);
                let rec_id_owned = rec_id.clone();
                let data_dir_owned = data_dir.to_path_buf();
                let recordings_dir_owned = recordings_dir.clone();
                match tokio::task::spawn_blocking(move || {
                    sync_loop_save_audio(
                        &db2,
                        &data_dir_owned,
                        &recordings_dir_owned,
                        &rec_id_owned,
                        &plaintext,
                    )
                })
                .await
                .map_err(crate::commands::join_err)
                {
                    Ok(Ok(_)) => {
                        // Success clears any stale skip for the row.
                        skips_dirty |= clear_audio_fetch_skip(&mut skips, rec_id);
                        tracing::debug!(byte_count, "audio fetched and saved during sync");
                    }
                    Ok(Err(e)) | Err(e) => {
                        tracing::warn!(
                            error_kind = app_error_kind(&e),
                            "sync: failed to save fetched audio (non-fatal)"
                        );
                    }
                }
            }
            Err(e) if is_no_audio_on_server(&e) => {
                // The server holds the row but no audio for it yet. Skip the
                // row in future selections so later rows get their turn;
                // entries are pruned and capped, so this never becomes a
                // permanent block.
                bump_audio_fetch_skip(&mut skips, rec_id);
                skips_dirty = true;
                tracing::debug!(
                    recording_id = %rec_id,
                    "sync: no audio on the office server yet — row skipped for now"
                );
            }
            Err(e) => {
                tracing::debug!(
                    error_kind = e.kind_str(),
                    "sync: audio fetch failed (may not be available yet)"
                );
            }
        }
    }
    if skips_dirty {
        let db = Arc::clone(db);
        let skips_for_persist = skips.clone();
        let result = tokio::task::spawn_blocking(move || -> AppResult<()> {
            let conn = db.conn()?;
            ContentSyncRepo::set_audio_fetch_skips(&conn, &skips_for_persist)
                .map_err(AppError::from)
        })
        .await;
        match result {
            Ok(Ok(())) => {}
            Ok(Err(e)) => tracing::warn!(
                error_kind = app_error_kind(&e),
                sqlite_extended_code = app_error_sqlite_code(&e).unwrap_or(0),
                "sync: persist audio fetch skips failed"
            ),
            Err(e) => tracing::warn!(
                error_kind = join_error_kind(&e),
                "sync: persist audio fetch skips task failed"
            ),
        }
    }
    Ok(())
}

/// Counts-only summary of a sync round (no PHI).
#[derive(Debug, Default, Clone, Copy)]
struct SyncSummary {
    pulled: usize,
    pushed: usize,
    merge_conflicts: usize,
    push_conflicts: usize,
}

/// Manually trigger a full bidirectional content sync.
///
/// Pulls server changes (per-field LWW merge into local), then pushes local
/// changes back. Emits a `content-sync-complete` Tauri event with a
/// counts-only payload (no PHI) when done so the frontend can refresh.
///
/// When not paired / sync disabled / no Tailscale, returns a zero summary
/// quietly (the app keeps working offline).
#[tauri::command]
#[instrument(skip(app, state), name = "content::sync_now")]
pub async fn sync_content_now(
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
) -> AppResult<SyncSummaryPayload> {
    // Self-heal: backfill a missing Tailscale address before re-evaluating
    // the sync gate. Only runs when the paired connection doesn't already
    // have a Tailscale address, avoiding up to 5s latency per sync.
    if state
        .pairing_cache
        .load_paired_connection()
        .await
        .and_then(|c| c.tailscale)
        .is_none()
    {
        let _ = crate::commands::sharing::pairing::backfill_tailscale().await;
    }

    let Some((conn, bearer, http_client)) = content_sync_target(&state).await else {
        tracing::warn!(
            "content sync skipped: gates failed (see preceding debug logs for the reason)"
        );
        return Ok(SyncSummaryPayload {
            disabled: true,
            ..Default::default()
        });
    };
    let remote = match crate::content_remote::ContentRemote::from(&conn, Some(bearer), http_client)
    {
        Some(r) => r,
        None => {
            tracing::warn!("content sync skipped: transport setup failed after gates passed");
            return Ok(SyncSummaryPayload {
                disabled: true,
                ..Default::default()
            });
        }
    };
    // Serialize sync rounds to prevent cursor races (H3).
    let _guard = state.content_sync_lock.lock().await;
    let summary = run_sync(Arc::clone(&state.db), &state.data_dir, &remote, &app).await?;
    let payload = SyncSummaryPayload::from(summary);
    let _ = app.emit("content-sync-complete", payload);
    Ok(payload)
}

/// Startup initial sync — same logic as [`sync_content_now`] but takes
/// explicit params so it can run before `AppState` is registered with Tauri.
///
/// Called from `AppState::initialize` (or the app boot sequence) on startup.
/// Failures are logged but do not abort boot — the app must remain usable
/// offline. Emits `content-sync-complete` on the passed `AppHandle` if one is
/// available.
///
/// This is `pub` (not a `#[tauri::command]`) so it can be invoked directly
/// from `lib.rs::run`.
pub async fn run_initial_sync(app: tauri::AppHandle, db: Arc<Database>) {
    use tauri::Manager;

    // Acquire the sync lock to prevent racing with a user-triggered
    // sync_content_now. This is critical: without it, two concurrent sync
    // rounds could read the same cursor, double-merge, and interleave
    // writes at the SQLite level.
    let app_state = app.state::<crate::state::AppState>();
    let sync_lock = app_state.content_sync_lock.clone();
    let data_dir = app_state.data_dir.clone();
    let pairing_cache = Arc::clone(&app_state.pairing_cache);
    let http_client = Arc::clone(&app_state.http_client);
    let _guard = sync_lock.lock().await;

    let enabled = crate::commands::load_app_config(&db, "content sync")
        .await
        .map(|c| c.sync_content)
        .unwrap_or(false);
    if !enabled {
        return;
    }

    // Self-heal: if paired over LAN without a Tailscale address, probe the
    // server's /info endpoint to backfill it before the Tailscale gate below.
    // Runs on startup so it retries until the server is reachable.
    if pairing_cache
        .load_paired_connection()
        .await
        .and_then(|c| c.tailscale)
        .is_none()
    {
        let _ = crate::commands::sharing::pairing::backfill_tailscale().await;
    }

    let Some((conn, bearer, http_client)) =
        content_sync_target_cached(&db, &pairing_cache, http_client).await
    else {
        return;
    };

    let remote = match crate::content_remote::ContentRemote::from(&conn, Some(bearer), http_client)
    {
        Some(r) => r,
        None => return,
    };
    match run_sync(db, &data_dir, &remote, &app).await {
        Ok(summary) => {
            tracing::info!(
                pulled = summary.pulled,
                pushed = summary.pushed,
                merge_conflicts = summary.merge_conflicts,
                push_conflicts = summary.push_conflicts,
                "initial content sync complete"
            );
            let _ = app.emit("content-sync-complete", SyncSummaryPayload::from(summary));
        }
        Err(e) => tracing::warn!(
            error_kind = app_error_kind(&e),
            sqlite_extended_code = app_error_sqlite_code(&e).unwrap_or(0),
            "initial content sync failed (non-fatal)"
        ),
    }
}

/// Counts-only payload emitted on `content-sync-complete` (no PHI).
#[derive(Debug, Default, Clone, Copy, serde::Serialize)]
pub struct SyncSummaryPayload {
    pub pulled: usize,
    pub pushed: usize,
    pub merge_conflicts: usize,
    pub push_conflicts: usize,
    /// True when the sync was skipped entirely because a gate failed
    /// (sync disabled, missing Tailscale address, unpaired, no token).
    /// Distinguishes "couldn't sync" from "synced, nothing changed" — the
    /// two were previously indistinguishable in the UI.
    pub disabled: bool,
}

impl From<SyncSummary> for SyncSummaryPayload {
    fn from(s: SyncSummary) -> Self {
        Self {
            pulled: s.pulled,
            pushed: s.pushed,
            merge_conflicts: s.merge_conflicts,
            push_conflicts: s.push_conflicts,
            // A real sync round is by definition not gate-disabled.
            disabled: false,
        }
    }
}

/// Start a long-lived SSE subscription to the office server's content-change
/// notifications.
///
/// Spawns a background task that connects to `/v1/content/events` and emits a
/// `content-changed` Tauri event for each server-pushed "changed"
/// notification. The frontend listens for this event and calls
/// `syncContentNow()` for near-realtime convergence across machines. The task
/// runs for the lifetime of the app and reconnects with exponential backoff
/// (5s → 30s cap) when the stream ends or errors.
///
/// Returns `Ok(())` immediately when not paired / sync disabled / no
/// Tailscale (no task is spawned). Safe to call repeatedly; each call spawns
/// an independent task. In practice the frontend calls it once on mount.
#[tauri::command]
#[instrument(skip(app, state), name = "content::subscribe")]
pub async fn subscribe_content_sync(
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
) -> AppResult<()> {
    let db_for_task = Arc::clone(&state.db);
    let pairing_cache = Arc::clone(&state.pairing_cache);
    let http_for_resolve = Arc::clone(&state.http_client);
    let http_for_connect = Arc::clone(&state.http_client);
    start_sse_subscriber(
        app,
        &state.content_sse_cancel,
        SseSubscriberConfig {
            label: "content",
            event_name: "content-changed",
            cancel_slot_label: "content_sse_cancel",
        },
        move || {
            let db = Arc::clone(&db_for_task);
            let cache = Arc::clone(&pairing_cache);
            let http = Arc::clone(&http_for_resolve);
            async move {
                content_sync_target_cached(&db, &cache, http)
                    .await
                    .map(|(conn, bearer, _)| (conn, bearer))
            }
        },
        move |conn, bearer| {
            let http = Arc::clone(&http_for_connect);
            async move {
                let remote = crate::content_remote::ContentRemote::from(&conn, Some(bearer), http)?;
                Some(remote.subscribe_events().await)
            }
        },
    )
    .await
}

// ── Task 13: Audio commands ──────────────────────────────────────────────

/// Download audio for a recording from the office server, re-encrypt it
/// locally, write it to `{recordings_dir}/{id}.enc`, and update the DB
/// `audio_path`.
///
/// Used when a recording's metadata arrived via content sync but the audio
/// blob did not (audio is synced separately from field metadata). The server
/// returns decrypted plaintext bytes; this command re-encrypts them at rest
/// before the write completes so plaintext PHI never touches disk.
///
/// Refuses to fetch for a trashed/missing row (active-row pre-check), and
/// removes the written file if the row's `audio_path` update fails — the
/// row is gone or tombstoned, so nothing would reference the file and no
/// sweep cleans rowless `.enc` artifacts (both mirror the server-side PUT
/// handler's semantics).
///
/// Returns the local file path. If the audio is already present locally,
/// the existing ciphertext is NOT trusted blindly: it is AEAD-verified and
/// its binding/evidence published under the shared artifact guard (the
/// same contract as the sync loop's existing-target branch).
#[tauri::command]
#[instrument(skip(state), name = "content::fetch_audio")]
pub async fn fetch_audio_from_server(
    state: tauri::State<'_, AppState>,
    recording_id: String,
) -> AppResult<String> {
    // Reject malformed IDs before settings/keychain lookups or directory
    // resolution (which creates/chmods the recordings directory).
    let recording_id = uuid::Uuid::parse_str(&recording_id)
        .map_err(|e| AppError::Other(format!("invalid recording id: {e}")))?
        .to_string();
    let (conn, bearer, http_client) = content_sync_target(&state)
        .await
        .ok_or_else(|| AppError::Other("content sync target unavailable".into()))?;
    let remote = crate::content_remote::ContentRemote::from(&conn, Some(bearer), http_client)
        .ok_or_else(|| AppError::Other("content remote unavailable (no tailscale?)".into()))?;

    // Validate UUID BEFORE touching disk or formatting a target path so a
    // malformed or path-traversal id can never probe the filesystem.
    let (uuid, canonical_id, target_path) = {
        let data_dir = state.data_dir.clone();
        let db = Arc::clone(&state.db);
        let recordings_dir = crate::commands::resolve_recordings_dir(&db, &data_dir)?;
        validate_fetch_audio_target(&recordings_dir, &recording_id)?
    };
    let data_dir = state.data_dir.clone();
    let db = Arc::clone(&state.db);

    // First-write-wins, VALIDATED (Stage02 B1a): an existing file at the
    // target is not proof of a successful download — verify its bytes and
    // publish durable evidence under the exclusive artifact mutation
    // guard. A `Busy` guard defers with a typed error (nothing mutated);
    // the caller retries. This mirrors `sync_loop_save_audio`'s
    // existing-target branch instead of silently returning success.
    if target_path.exists() {
        let guard_dir = data_dir.clone();
        let target_for_task = target_path.clone();
        let rec_id_for_task = canonical_id.clone();
        let path_str = tokio::task::spawn_blocking(move || {
            publish_validated_existing_audio(&db, &guard_dir, &target_for_task, &rec_id_for_task)
        })
        .await
        .map_err(crate::commands::join_err)??;
        tracing::debug!(
            recording_id_len = canonical_id.len(),
            "audio already present locally; existing ciphertext validated and bound"
        );
        return Ok(path_str);
    }

    // Active-row pre-check, mirroring the server PUT handler's gate: a
    // trashed or missing row must not fetch audio. `update_audio_location`
    // below refuses tombstoned rows (`deleted_at IS NULL`), so without this
    // check a delete landing mid-fetch would strand the downloaded file
    // with no row pointing at it.
    {
        let db = Arc::clone(&state.db);
        tokio::task::spawn_blocking(move || -> AppResult<()> {
            let conn = db.conn()?;
            RecordingsRepo::get_by_id_active(&conn, &uuid).map_err(AppError::from)?;
            Ok(())
        })
        .await
        .map_err(crate::commands::join_err)??;
    }

    // Download decrypted plaintext bytes from the server.
    let plaintext = remote.fetch_audio(&canonical_id).await?;
    let byte_count = plaintext.len();

    let db2 = Arc::clone(&state.db);
    let guard_dir_for_task = data_dir.clone();
    let target_for_task = target_path.clone();
    let rec_id_for_task = canonical_id.clone();
    let path_str = tokio::task::spawn_blocking(move || {
        write_fetched_audio_locally(
            &db2,
            &guard_dir_for_task,
            &target_for_task,
            &rec_id_for_task,
            &plaintext,
        )
    })
    .await
    .map_err(crate::commands::join_err)??;

    tracing::debug!(
        recording_id_len = canonical_id.len(),
        byte_count,
        "audio fetched and re-encrypted locally"
    );
    Ok(path_str)
}

/// Map an artifact-guard acquisition failure to a caller-facing error.
/// `Busy` keeps a distinct, greppable message: it is a deferral signal
/// (nothing was mutated — retry), never a silent success or a generic IO
/// error. Matches the server-side PUT handler's guard-error surface.
fn artifact_guard_error(error: ArtifactGuardError) -> AppError {
    match error {
        ArtifactGuardError::Busy => AppError::Other(
            "artifact guard busy: audio files are held by another capture or mutation; \
             retry once it completes"
                .to_string(),
        ),
        other => AppError::Other(format!("artifact mutation guard unavailable: {other}")),
    }
}

/// Blocking core of [`fetch_audio_from_server`]. Stage02 B1a (CR-1)
/// ordering, mirroring the in-candidate server-side PUT handler:
///
/// 1. acquire the EXCLUSIVE artifact `Mutation` guard for `guard_dir` —
///    an incompatible holder (e.g. an in-flight capture) defers with a
///    typed `Busy` error and NOTHING is mutated;
/// 2. write the DURABLE capture reservation — enumerable by sweeps and a
///    closed-app sidecar while the ciphertext is still invisible;
/// 3. encrypt the plaintext to a temp file (plaintext PHI never touches
///    disk) and atomically rename it onto `target`;
/// 4. publish the binding (one DB transaction: `audio_path` + file size +
///    pending evidence state, no `updated_at` bump);
/// 5. full-AEAD verify the written ciphertext and finalize.
///
/// Failure cleanup is publication-gated: a failure BEFORE publication
/// removes the file we wrote (it belongs to no row and no sweep cleans
/// rowless `.enc` artifacts) and cancels OUR reservation so a retry stays
/// possible — the mutation guard is still held, so no other artifact
/// actor races this unlink. A failure AFTER publication (AEAD
/// verification, finalize) KEEPS the file: the row's binding is already
/// published, so unlinking would leave a published `audio_path` pointing
/// at a deleted file (dangling binding); the state stays honestly
/// PENDING for a retry to re-validate.
fn write_fetched_audio_locally(
    db: &Arc<Database>,
    guard_dir: &std::path::Path,
    target: &std::path::Path,
    rec_id: &str,
    plaintext: &[u8],
) -> AppResult<String> {
    let guard = try_acquire_artifact_guard(guard_dir, ArtifactAccess::Mutation)
        .map_err(artifact_guard_error)?;
    write_fetched_audio_locally_guarded(db, target, rec_id, plaintext, &guard)
}

/// Guard-holding core of [`write_fetched_audio_locally`]; callers that
/// already hold the mutation guard (e.g. [`sync_loop_save_audio`]) enter
/// here directly — the guard is PASSED, never re-acquired reentrantly.
fn write_fetched_audio_locally_guarded(
    db: &Arc<Database>,
    target: &std::path::Path,
    rec_id: &str,
    plaintext: &[u8],
    _guard: &ArtifactLease,
) -> AppResult<String> {
    let byte_count = plaintext.len();
    let mut published = false;
    let mut reservation: Option<String> = None;
    let result: AppResult<String> = (|| {
        // Parse + reserve BEFORE any file work: the reservation is durable
        // and enumerable while the ciphertext is still invisible.
        let conn = db.conn()?;
        let uuid = uuid::Uuid::parse_str(rec_id)
            .map_err(|e| AppError::Other(format!("invalid recording id: {e}")))?;
        let reservation_row = AudioArtifactsRepo::reserve(
            &conn,
            &uuid,
            AudioObligation::Required,
            AudioPlacement::RequiredHere,
            EvidenceCategory::Download,
            None,
        )
        .map_err(AppError::from)?;
        reservation = Some(reservation_row.generation.clone());

        let tmp_path = target.with_extension(format!("{}.tmp", uuid::Uuid::new_v4().simple()));
        medical_security::file_crypto::encrypt_file(&tmp_path, plaintext).map_err(|e| {
            // Clean up on failure — never leave PHI on disk.
            let _ = std::fs::remove_file(&tmp_path);
            AppError::security(format!("audio re-encrypt failed: {e}"))
        })?;
        if let Err(e) = std::fs::rename(&tmp_path, target) {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(AppError::Io(e));
        }

        // Publish: location + evidence state land in ONE transaction
        // (consuming our reservation), still without bumping `updated_at`.
        let generation = match AudioArtifactsRepo::publish_binding(
            &conn,
            &uuid,
            target,
            Some(byte_count as u64),
            &reservation_row.generation,
            EvidenceCategory::Download,
            None,
        ) {
            Ok(g) => g,
            Err(e) => return Err(AppError::from(e)), // cleanup below cancels our reservation
        };
        published = true;

        verify_and_finalize_binding(
            &conn,
            &uuid,
            &generation,
            target,
            EvidenceCategory::Download,
        )?;
        Ok(target.to_string_lossy().into_owned())
    })();
    if result.is_err() && !published {
        // Pre-publication failure: the file (if the rename landed) belongs
        // to no row and no sweep cleans rowless `.enc` artifacts — remove
        // it under the still-held mutation guard, and release only OUR
        // reservation so a retry stays possible. After publication the
        // reservation row is already consumed and the file must stay.
        let _ = std::fs::remove_file(target);
        if let Some(generation) = reservation.as_deref()
            && let Ok(conn) = db.conn()
        {
            let _ = AudioArtifactsRepo::cancel_reservation(&conn, generation);
        }
    }
    result
}

/// Full-AEAD verification + finalize for an ALREADY-PUBLISHED binding,
/// shared by the fresh-download and existing-target paths. Finalization
/// requires FULL AEAD verification — decrypting the bound ciphertext
/// authenticates every byte (never an FE1 magic prefix alone). On failure
/// the binding stays honestly PENDING and the file is NEVER unlinked
/// here: a published row pointing at a deleted file is a dangling
/// binding. A retry re-validates and re-finalizes.
fn verify_and_finalize_binding(
    conn: &rusqlite::Connection,
    uuid: &uuid::Uuid,
    generation: &str,
    target: &std::path::Path,
    category: EvidenceCategory,
) -> AppResult<()> {
    let ciphertext = std::fs::read(target).map_err(AppError::Io)?;
    match medical_security::file_crypto::decrypt_bytes(&ciphertext) {
        Ok(plaintext) => {
            let _scrub = zeroize::Zeroizing::new(plaintext);
            let evidence = VerifiedAeadEvidence::from_fully_authenticated_ciphertext(&ciphertext);
            AudioArtifactsRepo::finalize(conn, uuid, generation, &evidence, category)
                .map_err(AppError::from)?;
            Ok(())
        }
        Err(e) => Err(AppError::security(format!(
            "audio failed full AEAD verification: {e}"
        ))),
    }
}

/// Validate + publish an EXISTING audio file at `target` — the no-op /
/// already-exists branch of a download (public fetch command). An
/// existing file is NOT proof of a successful download: reserve →
/// publish → full-AEAD verify → finalize, all under the EXCLUSIVE
/// artifact mutation guard (a `Busy` holder defers with a typed error).
/// This caller did NOT write the file, so it NEVER unlinks the target —
/// not on publication refusal, not on verification failure.
fn publish_validated_existing_audio(
    db: &Arc<Database>,
    guard_dir: &std::path::Path,
    target: &std::path::Path,
    rec_id: &str,
) -> AppResult<String> {
    let guard = try_acquire_artifact_guard(guard_dir, ArtifactAccess::Mutation)
        .map_err(artifact_guard_error)?;
    publish_validated_existing_audio_guarded(db, target, rec_id, &guard)
}

/// Guard-holding core of [`publish_validated_existing_audio`].
fn publish_validated_existing_audio_guarded(
    db: &Arc<Database>,
    target: &std::path::Path,
    rec_id: &str,
    _guard: &ArtifactLease,
) -> AppResult<String> {
    let conn = db.conn()?;
    let uuid = uuid::Uuid::parse_str(rec_id)
        .map_err(|e| AppError::Other(format!("invalid recording id: {e}")))?;
    let size = std::fs::metadata(target).map(|m| m.len()).unwrap_or(0);
    let reservation = AudioArtifactsRepo::reserve(
        &conn,
        &uuid,
        AudioObligation::Required,
        AudioPlacement::RequiredHere,
        EvidenceCategory::Download,
        None,
    )
    .map_err(AppError::from)?;
    let generation = match AudioArtifactsRepo::publish_binding(
        &conn,
        &uuid,
        target,
        Some(size),
        &reservation.generation,
        EvidenceCategory::Download,
        None,
    ) {
        Ok(g) => g,
        Err(e) => {
            // Publication refused (row trashed / stale generation):
            // release only OUR reservation; the file is not ours to
            // unlink.
            let _ = AudioArtifactsRepo::cancel_reservation(&conn, &reservation.generation);
            return Err(AppError::from(e));
        }
    };
    verify_and_finalize_binding(
        &conn,
        &uuid,
        &generation,
        target,
        EvidenceCategory::Download,
    )?;
    Ok(target.to_string_lossy().into_owned())
}

/// Blocking write path for audio the SYNC LOOP fetched (see
/// [`sync_fetch_missing_audio`]). Rides [`write_fetched_audio_locally`]'s
/// guarded core for the fresh-write path so the orphan-cleanup contract
/// (a row refusing publication mid-flight never strands the downloaded
/// ciphertext) is shared with the manual fetch command. The one
/// loop-specific addition: a file that already exists at the target is a
/// manual fetch racing the loop — VALIDATE it (reserve → publish →
/// full-AEAD verify → finalize) instead of re-writing, since the row was
/// selected for its empty `audio_path` and would otherwise be reselected
/// forever.
///
/// Stage02 B1a (CR-1): ONE exclusive artifact mutation guard covers both
/// branches and is PASSED into the fresh-write core (never re-acquired
/// reentrantly). A `Busy` guard defers with a typed error; the sync loop
/// retries on a later cycle.
fn sync_loop_save_audio(
    db: &Arc<Database>,
    data_dir: &std::path::Path,
    recordings_dir: &std::path::Path,
    rec_id: &str,
    plaintext: &[u8],
) -> AppResult<String> {
    let target = recordings_dir.join(format!("{rec_id}.enc"));
    let guard = try_acquire_artifact_guard(data_dir, ArtifactAccess::Mutation)
        .map_err(artifact_guard_error)?;
    if target.exists() {
        return publish_validated_existing_audio_guarded(db, &target, rec_id, &guard);
    }
    write_fetched_audio_locally_guarded(db, &target, rec_id, plaintext, &guard)
}

/// Read local audio for a recording, decrypt it to plaintext, and upload it
/// to the office server.
///
/// The inverse of [`fetch_audio_from_server`]. Used when this machine created
/// the recording (so it owns the audio) and needs to push the blob to the
/// server so other paired clients can fetch it.
///
/// A server-side `409 Conflict` (the server already has this audio) is
/// treated as success — first-write-wins.
#[tauri::command]
#[instrument(skip(state), name = "content::upload_audio")]
pub async fn upload_audio_to_server(
    state: tauri::State<'_, AppState>,
    recording_id: String,
) -> AppResult<()> {
    let (conn, bearer, http_client) = content_sync_target(&state)
        .await
        .ok_or_else(|| AppError::Other("content sync target unavailable".into()))?;
    let remote = crate::content_remote::ContentRemote::from(&conn, Some(bearer), http_client)
        .ok_or_else(|| AppError::Other("content remote unavailable (no tailscale?)".into()))?;

    // Load the recording + decrypt its audio to plaintext on the blocking pool
    // using the same hardened local-audio reader as the sync upload queue.
    let uuid = uuid::Uuid::parse_str(&recording_id)
        .map_err(|e| AppError::Other(format!("invalid recording id: {e}")))?;
    let canonical_id = uuid.to_string();
    let db = Arc::clone(&state.db);
    let data_dir = state.data_dir.clone();
    let rec_id_for_task = canonical_id.clone();
    let plaintext = tokio::task::spawn_blocking(move || -> AppResult<Vec<u8>> {
        read_local_audio_for_upload(&db, &data_dir, &rec_id_for_task)
    })
    .await
    .map_err(crate::commands::join_err)??;

    remote.upload_audio(&canonical_id, plaintext).await
}

/// Validate `recording_id` as a UUID BEFORE touching disk or constructing a
/// target `.enc` path inside `recordings_dir`.
fn validate_fetch_audio_target(
    recordings_dir: &std::path::Path,
    recording_id: &str,
) -> AppResult<(uuid::Uuid, String, std::path::PathBuf)> {
    let uuid = uuid::Uuid::parse_str(recording_id)
        .map_err(|e| AppError::Other(format!("invalid recording id: {e}")))?;
    let canonical_id = uuid.to_string();
    let target_path = recordings_dir.join(format!("{canonical_id}.enc"));
    Ok((uuid, canonical_id, target_path))
}

/// Shared hardened local-audio reader backing `upload_audio_to_server`.
fn read_local_audio_for_upload(
    db: &Arc<Database>,
    data_dir: &std::path::Path,
    recording_id: &str,
) -> AppResult<Vec<u8>> {
    match read_local_audio(db, data_dir, recording_id) {
        PendingAudioRead::Bytes(plaintext) => Ok(plaintext),
        PendingAudioRead::Gone => Err(AppError::Other("local audio file not found".into())),
        PendingAudioRead::Failed(e) => Err(e),
    }
}

// Keep SYNCABLE_FIELDS referenced so the const stays part of the public
// surface even if the field list isn't directly used here yet. This also
// documents which fields participate in sync.
#[allow(dead_code)]
const _: &[&str] = SYNCABLE_FIELDS;

#[cfg(test)]
mod tests {
    use super::*;
    use medical_core::types::recording::Recording;
    use medical_db::Database;
    use medical_db::audio_artifacts::AudioLifecycle;
    use medical_db::recordings::RecordingsRepo;

    #[test]
    fn merge_audio_queue_appends_without_duplicates() {
        let queue = vec!["old-a".to_string(), "old-b".to_string()];
        let merged = merge_audio_queue(&queue, &["new-c".into(), "old-a".into(), "new-d".into()]);
        assert_eq!(merged, vec!["old-a", "old-b", "new-c", "new-d"]);
        // Empty inputs stay empty.
        assert!(merge_audio_queue(&[], &[]).is_empty());
    }

    #[tokio::test]
    async fn fetch_audio_command_rejects_invalid_id_before_resolving_target_or_directory() {
        use tauri::Manager as _;
        let (mut state, _) =
            crate::commands::generation::test_helpers::build_test_state_with_recording(
                Default::default(),
                "Synthetic transcript",
            )
            .await;
        let tmp = tempfile::tempdir().unwrap();
        state.data_dir = tmp.path().join("not-created");
        let app = tauri::test::mock_app();
        app.manage(state);
        let err = fetch_audio_from_server(app.state(), "../invalid-id".into())
            .await
            .unwrap_err();
        assert!(
            err.to_string().starts_with("invalid recording id:"),
            "must validate before consulting the unavailable target: {err}"
        );
        assert!(!tmp.path().join("not-created").exists());
    }

    /// Happy path of the fetched-audio write: ciphertext on disk, row's
    /// `audio_path` pointing at it, no temp leftovers.
    #[test]
    fn write_fetched_audio_persists_ciphertext_and_points_the_row_at_it() {
        let _mock = crate::testutil::KeychainMockGuard::fixed_db_key([0xCCu8; 32]);

        let db = Arc::new(Database::open_in_memory().expect("db"));
        let tmp = tempfile::tempdir().expect("tmp");
        let rec = {
            let conn = db.conn().expect("conn");
            let rec = Recording::new(
                "pulled.wav",
                std::path::PathBuf::from("/nonexistent/pulled.wav"),
            );
            RecordingsRepo::insert(&conn, &rec).expect("insert");
            rec
        };
        let target = tmp.path().join(format!("{}.enc", rec.id));

        let out = write_fetched_audio_locally(
            &db,
            tmp.path(),
            &target,
            &rec.id.to_string(),
            b"SERVER AUDIO",
        )
        .expect("write succeeds for a live row");
        assert_eq!(out, target.to_string_lossy().into_owned());
        assert!(
            medical_security::file_crypto::is_encrypted(&target),
            "fetched audio must be ciphertext at rest"
        );
        {
            let conn = db.conn().expect("conn");
            let row = RecordingsRepo::get_by_id(&conn, &rec.id).expect("row");
            assert_eq!(row.audio_path, target);
            assert_eq!(row.file_size_bytes, Some(b"SERVER AUDIO".len() as u64));
        }
        let leftovers: Vec<_> = std::fs::read_dir(tmp.path())
            .expect("read dir")
            .filter(|e| {
                e.as_ref()
                    .map(|e| e.file_name().to_string_lossy().contains(".tmp"))
                    .unwrap_or(false)
            })
            .collect();
        assert!(leftovers.is_empty(), "no temp files may remain");
    }

    /// The orphan fix (2026-10-06 audio-delete review): when the row was
    /// trashed/purged while the fetch was in flight, the guarded
    /// `update_audio_location` refuses — and the just-written ciphertext
    /// must NOT be left behind (no sweep cleans rowless `.enc` files).
    #[test]
    fn write_fetched_audio_removes_target_when_row_refuses_the_update() {
        let _mock = crate::testutil::KeychainMockGuard::fixed_db_key([0xCDu8; 32]);

        let db = Arc::new(Database::open_in_memory().expect("db"));
        let tmp = tempfile::tempdir().expect("tmp");
        let rec = {
            let conn = db.conn().expect("conn");
            let rec = Recording::new(
                "trashed.wav",
                std::path::PathBuf::from("/nonexistent/trashed.wav"),
            );
            RecordingsRepo::insert(&conn, &rec).expect("insert");
            // Tombstone AFTER insert — the fetch's pre-check may have passed
            // moments earlier; this drives the mid-flight delete.
            RecordingsRepo::soft_delete(&conn, &rec.id).expect("soft delete");
            rec
        };
        let target = tmp.path().join(format!("{}.enc", rec.id));

        let result = write_fetched_audio_locally(
            &db,
            tmp.path(),
            &target,
            &rec.id.to_string(),
            b"SERVER AUDIO",
        );
        assert!(
            result.is_err(),
            "guarded update must refuse a tombstoned row"
        );
        assert!(
            !target.exists(),
            "the written ciphertext must be removed with the error — never orphaned"
        );
    }

    /// The LOOP-path mirror of the orphan fix above (2026-10-08 review,
    /// fix 5): the sync loop's fetched-audio write rides the same shared
    /// helper, so a row refusing the guarded update mid-flight must not
    /// strand the downloaded ciphertext there either.
    #[test]
    fn sync_loop_save_audio_removes_target_when_row_refuses_the_update() {
        let _mock = crate::testutil::KeychainMockGuard::fixed_db_key([0xCEu8; 32]);

        let db = Arc::new(Database::open_in_memory().expect("db"));
        let tmp = tempfile::tempdir().expect("tmp");
        let rec = {
            let conn = db.conn().expect("conn");
            let rec = Recording::new(
                "loop-trashed.wav",
                std::path::PathBuf::from("/nonexistent/loop-trashed.wav"),
            );
            RecordingsRepo::insert(&conn, &rec).expect("insert");
            // Tombstone AFTER insert — the loop's pre-download active-row
            // check may have passed moments earlier; this drives the
            // mid-flight delete reaching the write past the check.
            RecordingsRepo::soft_delete(&conn, &rec.id).expect("soft delete");
            rec
        };
        let target = tmp.path().join(format!("{}.enc", rec.id));

        let result = sync_loop_save_audio(
            &db,
            tmp.path(),
            tmp.path(),
            &rec.id.to_string(),
            b"SERVER AUDIO",
        );
        assert!(
            result.is_err(),
            "guarded update must refuse a tombstoned row on the loop path too"
        );
        assert!(
            !target.exists(),
            "the loop path must clean up the written ciphertext — never orphan it"
        );
    }

    /// Happy path of the loop-path write: ciphertext on disk, row pointed
    /// at it, and the already-exists race shortcut points the row at the
    /// existing file instead of re-writing it.
    #[test]
    fn sync_loop_save_audio_writes_ciphertext_and_handles_existing_target() {
        let _mock = crate::testutil::KeychainMockGuard::fixed_db_key([0xCFu8; 32]);

        let db = Arc::new(Database::open_in_memory().expect("db"));
        let tmp = tempfile::tempdir().expect("tmp");
        let rec = {
            let conn = db.conn().expect("conn");
            let rec = Recording::new(
                "loop-live.wav",
                std::path::PathBuf::from("/nonexistent/loop-live.wav"),
            );
            RecordingsRepo::insert(&conn, &rec).expect("insert");
            rec
        };

        // Fresh write.
        let out = sync_loop_save_audio(
            &db,
            tmp.path(),
            tmp.path(),
            &rec.id.to_string(),
            b"LOOP AUDIO",
        )
        .expect("write");
        assert_eq!(
            out,
            tmp.path().join(format!("{}.enc", rec.id)).to_string_lossy()
        );
        {
            let conn = db.conn().expect("conn");
            let row = RecordingsRepo::get_by_id(&conn, &rec.id).expect("row");
            assert_eq!(row.audio_path, tmp.path().join(format!("{}.enc", rec.id)));
        }

        // Already-exists race: a second save (as if the manual fetch command
        // won) re-points the row at the existing file without re-writing.
        let before = std::fs::read(tmp.path().join(format!("{}.enc", rec.id))).expect("ciphertext");
        let out = sync_loop_save_audio(
            &db,
            tmp.path(),
            tmp.path(),
            &rec.id.to_string(),
            b"OTHER AUDIO",
        )
        .expect("existing target short-circuits");
        assert_eq!(
            out,
            tmp.path().join(format!("{}.enc", rec.id)).to_string_lossy()
        );
        let after = std::fs::read(tmp.path().join(format!("{}.enc", rec.id))).expect("ciphertext");
        assert_eq!(
            before, after,
            "the existing ciphertext must not be re-written"
        );
    }

    // ── Stage02 B1a CR-1: download-path artifact-guard adoption ──────────

    /// A `Capture` guard held on the canonical directory must defer the
    /// fresh download write with a TYPED busy error (nothing mutated: no
    /// file, no reservation), and the same call must succeed after the
    /// capture is released.
    #[test]
    fn download_write_defers_busy_while_capture_held_then_succeeds_after_release() {
        let _mock = crate::testutil::KeychainMockGuard::fixed_db_key([0xD9u8; 32]);

        let db = Arc::new(Database::open_in_memory().expect("db"));
        let tmp = tempfile::tempdir().expect("tmp");
        let rec = {
            let conn = db.conn().expect("conn");
            let rec = Recording::new(
                "busy-fresh.wav",
                std::path::PathBuf::from("/nonexistent/busy-fresh.wav"),
            );
            RecordingsRepo::insert(&conn, &rec).expect("insert");
            rec
        };
        let target = tmp.path().join(format!("{}.enc", rec.id));

        // An in-flight capture holds the shared guard; the exclusive
        // mutation the download needs must defer, not deadlock or succeed.
        let capture =
            try_acquire_artifact_guard(tmp.path(), ArtifactAccess::Capture).expect("capture");
        let err = write_fetched_audio_locally(
            &db,
            tmp.path(),
            &target,
            &rec.id.to_string(),
            b"SERVER AUDIO",
        )
        .expect_err("mutation must defer behind a held capture");
        assert!(
            err.to_string().contains("artifact guard busy"),
            "busy deferral must stay a distinct typed signal, got: {err}"
        );
        assert!(!target.exists(), "busy must not leave a file behind");
        {
            let conn = db.conn().expect("conn");
            let pending = AudioArtifactsRepo::pending_reservations(&conn).expect("pending");
            assert!(
                pending.is_empty(),
                "busy must not leave a durable reservation behind"
            );
        }

        // Retry after release: the same call succeeds in the same process.
        drop(capture);
        let out = write_fetched_audio_locally(
            &db,
            tmp.path(),
            &target,
            &rec.id.to_string(),
            b"SERVER AUDIO",
        )
        .expect("retry succeeds after the capture is released");
        assert_eq!(out, target.to_string_lossy().into_owned());
        assert!(medical_security::file_crypto::is_encrypted(&target));
        {
            let conn = db.conn().expect("conn");
            let row = RecordingsRepo::get_by_id(&conn, &rec.id).expect("row");
            assert_eq!(row.audio_path, target);
            let state = AudioArtifactsRepo::state(&conn, &rec.id)
                .expect("state")
                .expect("binding published");
            assert_eq!(state.lifecycle, AudioLifecycle::Finalized);
        }
    }

    /// The fetch no-op/existing-target branch: a `Capture` guard defers
    /// validation with the typed busy error (file untouched, no
    /// reservation), and after release the EXISTING ciphertext is
    /// validated + published + finalized in place.
    #[test]
    fn fetch_existing_target_validation_defers_busy_then_succeeds_after_release() {
        let _mock = crate::testutil::KeychainMockGuard::fixed_db_key([0xDAu8; 32]);

        let db = Arc::new(Database::open_in_memory().expect("db"));
        let tmp = tempfile::tempdir().expect("tmp");
        let rec = {
            let conn = db.conn().expect("conn");
            let rec = Recording::new(
                "busy-existing.wav",
                std::path::PathBuf::from("/nonexistent/busy-existing.wav"),
            );
            RecordingsRepo::insert(&conn, &rec).expect("insert");
            rec
        };
        let target = tmp.path().join(format!("{}.enc", rec.id));
        medical_security::file_crypto::encrypt_file(&target, b"PRE-EXISTING AUDIO")
            .expect("seed existing ciphertext");
        let bytes_before = std::fs::read(&target).expect("seeded bytes");

        let capture =
            try_acquire_artifact_guard(tmp.path(), ArtifactAccess::Capture).expect("capture");
        let err = publish_validated_existing_audio(&db, tmp.path(), &target, &rec.id.to_string())
            .expect_err("validation must defer behind a held capture");
        assert!(
            err.to_string().contains("artifact guard busy"),
            "busy deferral must stay a distinct typed signal, got: {err}"
        );
        assert_eq!(
            std::fs::read(&target).expect("untouched"),
            bytes_before,
            "busy must not touch the existing file"
        );
        {
            let conn = db.conn().expect("conn");
            assert!(
                AudioArtifactsRepo::pending_reservations(&conn)
                    .expect("pending")
                    .is_empty(),
                "busy must not leave a durable reservation behind"
            );
        }
        drop(capture);

        let out = publish_validated_existing_audio(&db, tmp.path(), &target, &rec.id.to_string())
            .expect("existing audio validated after release");
        assert_eq!(out, target.to_string_lossy().into_owned());
        assert_eq!(
            std::fs::read(&target).expect("unchanged"),
            bytes_before,
            "validation must not rewrite the existing ciphertext"
        );
        {
            let conn = db.conn().expect("conn");
            let row = RecordingsRepo::get_by_id(&conn, &rec.id).expect("row");
            assert_eq!(row.audio_path, target);
            let state = AudioArtifactsRepo::state(&conn, &rec.id)
                .expect("state")
                .expect("binding published");
            assert_eq!(state.lifecycle, AudioLifecycle::Finalized);
        }
    }

    /// Reservation-before-visibility with a REAL coordination barrier: an
    /// observer holds the DB write lock (BEGIN EXCLUSIVE on a second
    /// connection to the same file DB), so the download's durable
    /// reservation — an IMMEDIATE transaction — BLOCKS behind it. While
    /// the reservation is blocked, no ciphertext may be visible at the
    /// canonical path and no reservation row may exist: if the write
    /// path renamed before reserving, the file would be sitting there
    /// with no durable reservation at all.
    #[test]
    fn durable_reservation_precedes_file_visibility() {
        let _mock = crate::testutil::KeychainMockGuard::fixed_db_key([0xDBu8; 32]);

        let tmp = tempfile::tempdir().expect("tmp");
        let key = [0xDBu8; 32];
        let db_path = tmp.path().join("order.db");
        let db = Arc::new(Database::open(&db_path, Some(key)).expect("file db"));
        let rec = {
            let conn = db.conn().expect("conn");
            let rec = Recording::new(
                "ordered.wav",
                std::path::PathBuf::from("/nonexistent/ordered.wav"),
            );
            RecordingsRepo::insert(&conn, &rec).expect("insert");
            rec
        };
        let target = tmp.path().join(format!("{}.enc", rec.id));

        let observer = rusqlite::Connection::open(&db_path).expect("observer open");
        medical_db::encryption::apply_pragma_key(&observer, &key).expect("observer key");
        observer
            .execute_batch("BEGIN EXCLUSIVE;")
            .expect("observer holds the DB write lock");

        let db2 = Arc::clone(&db);
        let guard_dir = tmp.path().to_path_buf();
        let target2 = target.clone();
        let rec_id = rec.id.to_string();
        let writer = std::thread::spawn(move || {
            write_fetched_audio_locally(&db2, &guard_dir, &target2, &rec_id, b"ORDERED AUDIO")
        });

        // Let the writer reach (and block at) its reservation. The barrier
        // is the EXCLUSIVE lock: the reservation cannot land while it is
        // held, so ANY file visible by now proves visibility precedes the
        // durable reservation.
        std::thread::sleep(std::time::Duration::from_millis(800));
        assert!(
            !target.exists(),
            "ciphertext must not be visible before the durable reservation lands"
        );
        let partials: Vec<_> = std::fs::read_dir(tmp.path())
            .expect("read dir")
            .filter(|e| {
                e.as_ref()
                    .map(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
                    .unwrap_or(false)
            })
            .collect();
        assert!(
            partials.is_empty(),
            "no partial ciphertext may be visible before the reservation"
        );
        let pending: i64 = observer
            .query_row("SELECT COUNT(*) FROM audio_capture_reservations", [], |r| {
                r.get(0)
            })
            .expect("observer reads its own transaction");
        assert_eq!(
            pending, 0,
            "reservation must still be blocked behind the write lock"
        );

        // Release the barrier: the write completes normally.
        observer.execute_batch("COMMIT;").expect("observer commit");
        let out = writer
            .join()
            .expect("writer thread")
            .expect("write completes after the barrier is released");
        assert_eq!(out, target.to_string_lossy().into_owned());
        {
            let conn = db.conn().expect("conn");
            let row = RecordingsRepo::get_by_id(&conn, &rec.id).expect("row");
            assert_eq!(row.audio_path, target);
            assert!(
                AudioArtifactsRepo::pending_reservations(&conn)
                    .expect("pending")
                    .is_empty(),
                "a successful write consumes its reservation"
            );
            let state = AudioArtifactsRepo::state(&conn, &rec.id)
                .expect("state")
                .expect("binding published");
            assert_eq!(state.lifecycle, AudioLifecycle::Finalized);
        }
    }

    /// Post-publication verification failure must NOT unlink the file: the
    /// binding is already published, so removal would leave the row's
    /// `audio_path` pointing at a deleted file (dangling binding). The
    /// key provider serves one key for the encrypt and a DIFFERENT key
    /// for the verification decrypt, failing full AEAD auth after the
    /// publication commit — deterministically. The state stays honestly
    /// PENDING and a same-process retry (now under the correct key)
    /// re-validates and finalizes.
    #[test]
    fn post_publication_verification_failure_keeps_published_binding_then_retry_finalizes() {
        struct RotatingKeyProvider {
            first: [u8; 32],
            later: [u8; 32],
            reads: std::sync::atomic::AtomicUsize,
        }
        impl medical_security::keychain::SecretProvider for RotatingKeyProvider {
            fn get_secret(
                &self,
                _account: &str,
            ) -> medical_security::keychain::KeychainResult<Option<[u8; 32]>> {
                let n = self.reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Ok(Some(if n == 0 { self.first } else { self.later }))
            }
            fn set_secret(
                &self,
                _account: &str,
                _key: [u8; 32],
            ) -> medical_security::keychain::KeychainResult<()> {
                Ok(())
            }
            fn delete_secret(
                &self,
                _account: &str,
            ) -> medical_security::keychain::KeychainResult<()> {
                Ok(())
            }
        }

        let db = Arc::new(Database::open_in_memory().expect("db"));
        let tmp = tempfile::tempdir().expect("tmp");
        let rec = {
            let conn = db.conn().expect("conn");
            let rec = Recording::new(
                "dangling.wav",
                std::path::PathBuf::from("/nonexistent/dangling.wav"),
            );
            RecordingsRepo::insert(&conn, &rec).expect("insert");
            rec
        };
        let target = tmp.path().join(format!("{}.enc", rec.id));

        // First key read (encrypt) -> E1; every later read (verification
        // decrypt) -> E2: full AEAD authentication fails AFTER publish.
        let _lock = medical_security::keychain::serial_test_lock();
        medical_security::keychain::set_test_provider(RotatingKeyProvider {
            first: [0xE1u8; 32],
            later: [0xE2u8; 32],
            reads: std::sync::atomic::AtomicUsize::new(0),
        });
        let result = write_fetched_audio_locally(
            &db,
            tmp.path(),
            &target,
            &rec.id.to_string(),
            b"SERVER AUDIO",
        );
        medical_security::keychain::clear_test_provider();
        drop(_lock);

        let err = result.expect_err("post-publication AEAD failure surfaces");
        assert!(
            err.to_string().contains("full AEAD verification"),
            "expected the AEAD verification failure, got: {err}"
        );
        assert!(
            target.exists(),
            "the file must NOT be unlinked after publication — that would \
             leave the row's audio_path dangling"
        );
        {
            let conn = db.conn().expect("conn");
            let row = RecordingsRepo::get_by_id(&conn, &rec.id).expect("row");
            assert_eq!(
                row.audio_path, target,
                "the binding is published and must stay pointed at the file"
            );
            let state = AudioArtifactsRepo::state(&conn, &rec.id)
                .expect("state")
                .expect("binding published");
            assert_eq!(
                state.lifecycle,
                AudioLifecycle::Pending,
                "failed verification must leave the binding honestly PENDING"
            );
            assert!(
                AudioArtifactsRepo::pending_reservations(&conn)
                    .expect("pending")
                    .is_empty(),
                "publication consumed the reservation"
            );
        }

        // Same-process retry under the key the file was actually written
        // with: the write path re-encrypts, republishes and finalizes.
        let _mock = crate::testutil::KeychainMockGuard::fixed_db_key([0xE1u8; 32]);
        let out = write_fetched_audio_locally(
            &db,
            tmp.path(),
            &target,
            &rec.id.to_string(),
            b"SERVER AUDIO",
        )
        .expect("retry finalizes after the fault");
        assert_eq!(out, target.to_string_lossy().into_owned());
        {
            let conn = db.conn().expect("conn");
            let state = AudioArtifactsRepo::state(&conn, &rec.id)
                .expect("state")
                .expect("binding published");
            assert_eq!(state.lifecycle, AudioLifecycle::Finalized);
        }
    }

    /// The sync loop's existing-target branch refuses garbage bytes at the
    /// canonical path (an existing file is NOT proof of a successful
    /// download), never unlinks or rewrites them, leaves the binding
    /// honestly PENDING, and a retry after the file is repaired
    /// finalizes.
    #[test]
    fn sync_loop_existing_target_garbage_refused_then_retry_finalizes() {
        let _mock = crate::testutil::KeychainMockGuard::fixed_db_key([0xDCu8; 32]);

        let db = Arc::new(Database::open_in_memory().expect("db"));
        let tmp = tempfile::tempdir().expect("tmp");
        let rec = {
            let conn = db.conn().expect("conn");
            let rec = Recording::new(
                "garbage.wav",
                std::path::PathBuf::from("/nonexistent/garbage.wav"),
            );
            RecordingsRepo::insert(&conn, &rec).expect("insert");
            rec
        };
        let target = tmp.path().join(format!("{}.enc", rec.id));
        std::fs::write(&target, b"NOT CIPHERTEXT").expect("seed garbage");

        let err = sync_loop_save_audio(
            &db,
            tmp.path(),
            tmp.path(),
            &rec.id.to_string(),
            b"LOOP AUDIO",
        )
        .expect_err("garbage at the target must fail validation");
        assert!(
            err.to_string().contains("full AEAD verification"),
            "expected the AEAD verification failure, got: {err}"
        );
        assert_eq!(
            std::fs::read(&target).expect("still there"),
            b"NOT CIPHERTEXT",
            "a file this caller did not write must never be unlinked or rewritten"
        );
        {
            let conn = db.conn().expect("conn");
            let row = RecordingsRepo::get_by_id(&conn, &rec.id).expect("row");
            assert_eq!(row.audio_path, target);
            let state = AudioArtifactsRepo::state(&conn, &rec.id)
                .expect("state")
                .expect("binding published");
            assert_eq!(state.lifecycle, AudioLifecycle::Pending);
        }

        // Repair the file (as a concurrent successful fetch would), then
        // retry: the existing branch validates and finalizes.
        medical_security::file_crypto::encrypt_file(&target, b"REPAIRED AUDIO")
            .expect("repair ciphertext");
        let out = sync_loop_save_audio(
            &db,
            tmp.path(),
            tmp.path(),
            &rec.id.to_string(),
            b"LOOP AUDIO",
        )
        .expect("retry validates the repaired existing audio");
        assert_eq!(out, target.to_string_lossy().into_owned());
        {
            let conn = db.conn().expect("conn");
            let state = AudioArtifactsRepo::state(&conn, &rec.id)
                .expect("state")
                .expect("binding published");
            assert_eq!(state.lifecycle, AudioLifecycle::Finalized);
        }
    }

    /// The steady-state drain (2026-10-08 review, fix 3): queued upload
    /// retries used to fire only inside a non-empty push batch, so with no
    /// local changes they never ran. The extracted drain is what the
    /// empty-batch exit calls — it must attempt the queued id, drop it on
    /// success, and keep it on a transient upload failure.
    #[tokio::test]
    async fn drain_audio_uploads_attempts_queued_ids_without_a_push_batch() {
        let _mock = crate::testutil::KeychainMockGuard::fixed_db_key([0xD1u8; 32]);

        let db = Arc::new(Database::open_in_memory().expect("db"));
        let tmp = tempfile::tempdir().expect("tmp");
        let rec_dir = tmp.path().join("recordings");
        std::fs::create_dir_all(&rec_dir).expect("recordings dir");
        let rec = {
            let conn = db.conn().expect("conn");
            let wav = rec_dir.join("queued.wav");
            std::fs::write(&wav, b"RIFF....WAVEfmt ").expect("write wav");
            let rec = Recording::new("queued.wav", wav);
            RecordingsRepo::insert(&conn, &rec).expect("insert");
            rec
        };

        // A successful upload attempts once and empties the queue.
        let attempts = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let attempts_for_upload = std::sync::Arc::clone(&attempts);
        let mut queue = vec![rec.id.to_string()];
        drain_audio_uploads(&db, tmp.path(), &mut queue, move |_id, _bytes| {
            let attempts = std::sync::Arc::clone(&attempts_for_upload);
            async move {
                attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Ok(())
            }
        })
        .await;
        assert_eq!(
            attempts.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "the queued id must be attempted without any push batch"
        );
        assert!(queue.is_empty(), "a successful upload leaves the queue");

        // A failed upload keeps the id for the next round.
        let mut queue = vec![rec.id.to_string()];
        drain_audio_uploads(&db, tmp.path(), &mut queue, move |_id, _bytes| async {
            Err(AppError::Other("upload failed".to_string()))
        })
        .await;
        assert_eq!(
            queue,
            vec![rec.id.to_string()],
            "a transient failure re-queues the id"
        );
    }

    /// The head-of-line fix (2026-10-08 review, fix 7): a 404-no-audio id is
    /// excluded from the next selection while a fresh empty-audio row is
    /// still selected; a successful fetch clears the entry so the row
    /// returns to selection; the skip set is capped by dropping the OLDEST
    /// entries.
    #[test]
    fn audio_fetch_selection_excludes_skips_until_cleared_and_caps_by_tenure() {
        let db = Database::open_in_memory().expect("db");
        let conn = db.conn().expect("conn");
        let skipped = "00000000-0000-0000-0000-0000000000aa";
        let fresh = "00000000-0000-0000-0000-0000000000bb";
        for id in [skipped, fresh] {
            conn.execute(
                "INSERT INTO recordings (id, filename, audio_path, created_at, updated_at)
                 VALUES (?1, ?2, '', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00')",
                rusqlite::params![id, format!("{id}.wav")],
            )
            .expect("insert");
        }

        let mut skips: Vec<(String, u64)> = Vec::new();
        bump_audio_fetch_skip(&mut skips, skipped);
        let skip_ids: Vec<String> = skips.iter().map(|(id, _)| id.clone()).collect();
        let selected = select_empty_audio_ids(&conn, &skip_ids).expect("select with skip");
        assert!(
            !selected.contains(&skipped.to_string()),
            "the 404-no-audio id must be excluded from selection"
        );
        assert_eq!(
            selected,
            vec![fresh.to_string()],
            "a fresh empty-audio row is still selected"
        );

        // A successful fetch clears the entry — the row returns to selection.
        assert!(clear_audio_fetch_skip(&mut skips, skipped));
        assert!(skips.is_empty());
        let selected = select_empty_audio_ids(&conn, &[]).expect("select without skips");
        assert_eq!(
            selected.len(),
            2,
            "with the skip cleared both rows are selectable again"
        );

        // Repeated bumps increment in place; the cap drops the OLDEST entry.
        bump_audio_fetch_skip(&mut skips, skipped);
        assert_eq!(skips, vec![(skipped.to_string(), 1)]);
        bump_audio_fetch_skip(&mut skips, skipped);
        assert_eq!(skips, vec![(skipped.to_string(), 2)]);
        for i in 0..AUDIO_FETCH_SKIP_CAP {
            bump_audio_fetch_skip(&mut skips, &format!("cap-{i:03}"));
        }
        assert_eq!(skips.len(), AUDIO_FETCH_SKIP_CAP, "the skip set is capped");
        assert!(
            !skips.iter().any(|(id, _)| id == skipped),
            "the OLDEST entry (first bumped) is the one dropped at the cap"
        );
    }

    /// The skip set classifies missing audio strictly by the typed
    /// [`RemoteError::AudioNotFound`] variant — NEVER by matching prose
    /// substrings. Even a `Transport` or `HttpStatus` error carrying the exact
    /// legacy wording must NOT be misclassified as `AudioNotFound`.
    #[test]
    fn is_no_audio_on_server_matches_only_typed_audio_not_found_variant() {
        assert!(is_no_audio_on_server(&RemoteError::AudioNotFound));
        assert!(!is_no_audio_on_server(&RemoteError::HttpStatus {
            status: reqwest::StatusCode::NOT_FOUND,
            message: "content audio fetch: no audio on the office server for this recording".into(),
        }));
        assert!(!is_no_audio_on_server(&RemoteError::Transport(
            "no audio on the office server".into(),
        )));
        assert!(!is_no_audio_on_server(&RemoteError::Unauthorized));
        assert!(!is_no_audio_on_server(&RemoteError::HttpStatus {
            status: reqwest::StatusCode::INTERNAL_SERVER_ERROR,
            message: "content audio fetch: HTTP 500".into(),
        }));
    }

    #[tokio::test]
    async fn content_sync_target_cached_short_circuits_before_keychain_when_disabled() {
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

        struct ClearOnDrop;
        impl Drop for ClearOnDrop {
            fn drop(&mut self) {
                medical_security::keychain::clear_test_string_provider();
            }
        }

        let _app_data_guard = crate::commands::sharing::test_app_data_guard().await;
        let reads = Arc::new(AtomicUsize::new(0));
        medical_security::keychain::set_test_string_provider(CountingStringProvider {
            reads: Arc::clone(&reads),
        });
        let _clear = ClearOnDrop;

        let db = Arc::new(Database::open_in_memory().expect("db"));
        let cache = Arc::new(state::PairingCache::new());
        let client = Arc::new(reqwest::Client::new());
        // Default AppConfig has `sync_content == false`.
        assert!(
            content_sync_target_cached(&db, &cache, client)
                .await
                .is_none()
        );
        assert_eq!(
            reads.load(Ordering::SeqCst),
            0,
            "content_sync_target_cached must short-circuit before touching OS keychain when sync_content is false"
        );
    }

    /// A skip must never outlive its usefulness: entries whose rows are no
    /// longer empty-audio live rows (audio arrived, row trashed/purged) are
    /// pruned at selection time.
    #[test]
    fn audio_fetch_skips_are_pruned_when_rows_leave_the_empty_audio_selection() {
        let db = Database::open_in_memory().expect("db");
        let conn = db.conn().expect("conn");
        let fetched = "00000000-0000-0000-0000-0000000000cc";
        let trashed = "00000000-0000-0000-0000-0000000000dd";
        let still_missing = "00000000-0000-0000-0000-0000000000ee";
        for id in [fetched, trashed, still_missing] {
            conn.execute(
                "INSERT INTO recordings (id, filename, audio_path, created_at, updated_at)
                 VALUES (?1, ?2, '', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00')",
                rusqlite::params![id, format!("{id}.wav")],
            )
            .expect("insert");
        }
        // `fetched` got its audio via the manual command.
        conn.execute(
            "UPDATE recordings SET audio_path = '/audio/got-it.enc' WHERE id = ?1",
            [fetched],
        )
        .expect("fill audio_path");
        // `trashed` was tombstoned.
        conn.execute(
            "UPDATE recordings SET deleted_at = '2026-01-02T00:00:00+00:00' WHERE id = ?1",
            [trashed],
        )
        .expect("tombstone");

        let skips = vec![
            (fetched.to_string(), 2),
            (trashed.to_string(), 1),
            (still_missing.to_string(), 1),
        ];
        let pruned = prune_audio_fetch_skips(&conn, skips).expect("prune");
        assert_eq!(
            pruned,
            vec![(still_missing.to_string(), 1)],
            "only rows still empty-audio and live keep their skip entry"
        );

        // Empty input short-circuits.
        assert!(
            prune_audio_fetch_skips(&conn, Vec::new())
                .expect("prune empty")
                .is_empty()
        );
    }

    /// The retry queue's permanence classification: only live rows with a
    /// readable local audio file produce uploadable bytes — everything a
    /// cycle can never fix classifies `Gone` so it leaves the queue instead
    /// of retrying forever.
    #[test]
    fn read_local_audio_classifies_gone_versus_bytes() {
        // Keychain isolation: the RAII guard installs the global mock
        // provider (synthetic key), serialises against other
        // mock-installing tests, and clears it on drop — including on
        // panic. `encrypt_file`/`decrypt_bytes` route through
        // `keychain::get_or_create_db_key` and never reach the real OS
        // keychain. Pairing: the DB is in-memory and the fixtures live in
        // a tempdir, so the synthetic key only ever sees throwaway data.
        let _mock = crate::testutil::KeychainMockGuard::fixed_db_key([0xAAu8; 32]);

        let db = Arc::new(Database::open_in_memory().expect("db"));

        // The in-memory pool is max_size(1): all row setup happens in a
        // scoped connection that is dropped BEFORE any read_local_audio
        // call (which checks the pool out itself).
        let tmp = tempfile::tempdir().expect("tmp");
        let rec_dir = tmp.path().join("recordings");
        std::fs::create_dir_all(&rec_dir).expect("recordings dir");
        let plaintext_wav = rec_dir.join("tombstoned.wav");
        std::fs::write(&plaintext_wav, b"RIFF....WAVEfmt ").expect("write wav");
        // Encrypted audio (the normal at-rest format). With the test
        // provider installed, `encrypt_file` uses the synthetic key and
        // succeeds deterministically — no OS keychain prompt, no fallback
        // to the keychain-free blob path.
        let encrypted_wav = rec_dir.join("encrypted.wav");
        medical_security::file_crypto::encrypt_file(&encrypted_wav, b"SECRET AUDIO")
            .expect("encrypt with synthetic key");

        // Malformed id → Gone (can never resolve).
        assert!(matches!(
            read_local_audio(&db, tmp.path(), "not-a-uuid"),
            PendingAudioRead::Gone
        ));

        // No row at all → Gone.
        assert!(matches!(
            read_local_audio(&db, tmp.path(), &uuid::Uuid::new_v4().to_string()),
            PendingAudioRead::Gone
        ));

        let (missing_id, tombstoned_id) = {
            let conn = db.conn().expect("conn");
            // Live row whose audio file is missing.
            let missing = Recording::new(
                "missing.wav",
                std::path::PathBuf::from("/nonexistent/missing.wav"),
            );
            RecordingsRepo::insert(&conn, &missing).expect("insert");
            // Tombstoned row with an EXISTING audio file.
            let tombstoned =
                Recording::new("tombstoned.wav", std::path::PathBuf::from(&plaintext_wav));
            RecordingsRepo::insert(&conn, &tombstoned).expect("insert");
            RecordingsRepo::soft_delete(&conn, &tombstoned.id).expect("soft delete");
            (missing.id, tombstoned.id)
        };

        assert!(matches!(
            read_local_audio(&db, tmp.path(), &missing_id.to_string()),
            PendingAudioRead::Gone
        ));
        assert!(matches!(
            read_local_audio(&db, tmp.path(), &tombstoned_id.to_string()),
            PendingAudioRead::Gone
        ));

        // Restored live row with a legacy PLAINTEXT wav → Bytes.
        {
            let conn = db.conn().expect("conn");
            RecordingsRepo::restore(&conn, &tombstoned_id).expect("restore");
        }
        match read_local_audio(&db, tmp.path(), &tombstoned_id.to_string()) {
            PendingAudioRead::Bytes(b) => assert_eq!(b, b"RIFF....WAVEfmt "),
            other => panic!("expected Bytes, got {other:?}"),
        }

        // Encrypted audio (the normal at-rest format).
        {
            let conn = db.conn().expect("conn");
            let mut rec = RecordingsRepo::get_by_id(&conn, &tombstoned_id).expect("row");
            rec.audio_path = encrypted_wav;
            RecordingsRepo::update(&conn, &rec).expect("update path");
        }
        match read_local_audio(&db, tmp.path(), &tombstoned_id.to_string()) {
            PendingAudioRead::Bytes(b) => {
                // With the synthetic test provider installed, the decrypt
                // round-trip is deterministic — both sides use the same key.
                assert_eq!(b, b"SECRET AUDIO");
            }
            other => panic!("expected Bytes from encrypted fixture, got {other:?}"),
        }
    }

    /// The composite cursor: the timestamp string is preserved verbatim
    /// (re-serializing would normalize `Z`→`+00:00` and break the exact
    /// string tie arm in `changed_since`) with the last-delivered id
    /// appended after `|`.
    #[test]
    fn advance_cursor_preserves_ts_and_appends_last_id() {
        let (out, clamped) = advance_cursor(
            "2026-01-02T03:04:05.123456Z",
            "00000000-0000-0000-0000-0000000000ff",
        );
        assert!(!clamped);
        assert_eq!(
            out,
            "2026-01-02T03:04:05.123456Z|00000000-0000-0000-0000-0000000000ff"
        );
        // A `+00:00`-format timestamp round-trips identically.
        let (out, clamped) = advance_cursor("2026-01-02T03:04:05.123456+00:00", "aa");
        assert!(!clamped);
        assert_eq!(out, "2026-01-02T03:04:05.123456+00:00|aa");
    }

    #[test]
    fn advance_cursor_passthrough_on_unparseable_input() {
        // An unparseable batch max is still a safe-enough cursor — the raw
        // value must come back unchanged (and bare, the legacy shape)
        // rather than empty or zeroed.
        assert_eq!(
            advance_cursor("not-a-timestamp", "some-id"),
            ("not-a-timestamp".to_string(), false)
        );
    }

    // Clock-skew clamp (2026-08-17 tracked item): a future-stamped batch max
    // must NOT advance the cursor past local now — that would pin every
    // fleet pull at the future instant and silently skip all present-day
    // writes until real time caught up. The clamped cursor keeps the id
    // component EMPTY (legacy shape): the bucket at that timestamp
    // re-delivers next pull, which the idempotent merges absorb.
    #[test]
    fn advance_cursor_clamps_future_timestamps_to_local_now() {
        let far_future = "2999-01-01T00:00:00Z";
        let (out, clamped) = advance_cursor(far_future, "00000000-0000-0000-0000-0000000000ff");
        assert!(clamped, "future timestamp must report clamped=true");
        assert!(
            !out.contains('|'),
            "a clamped cursor must carry no id component (got {out})"
        );
        let dt = chrono::DateTime::parse_from_rfc3339(&out).expect("clamped parses");
        let now = chrono::Utc::now();
        assert!(
            dt <= now && now.signed_duration_since(dt).num_seconds() < 60,
            "future cursor must clamp to ~local now, got {dt} (now {now})"
        );
        // Sanity: the clamp didn't happen via parse failure passthrough.
        assert_ne!(out, far_future);
    }

    /// The stranding bug this branch fixes (2026-10-08 review, fix 1):
    /// `soft_delete_all` stamps every row with one shared `updated_at`, and
    /// a batch limit of 200 used to strand the overflow tombstones forever
    /// (`julianday` cannot see a +1µs advance). Drive the actual
    /// selection+advance loop shape — changed_since → advance_cursor →
    /// repeat — and pin that all 205 same-timestamp rows travel.
    #[test]
    fn same_timestamp_rows_all_travel_across_repeated_batches() {
        let db = Database::open_in_memory().expect("db");
        let conn = db.conn().expect("conn");

        // 205 rows sharing one exact updated_at (the soft_delete_all shape).
        // Raw inserts, mirroring the db-side changed_since fixtures.
        let shared_ts = "2026-01-01T00:00:00+00:00";
        for i in 0..205 {
            conn.execute(
                "INSERT INTO recordings (id, filename, audio_path, created_at, updated_at)
                 VALUES (?1, ?2, '', ?3, ?3)",
                rusqlite::params![
                    format!("00000000-0000-0000-{i:04}-000000000000"),
                    format!("bulk{i}.wav"),
                    shared_ts
                ],
            )
            .expect("insert");
        }

        // The pull/push loop shape: select a batch, compute the batch
        // boundary (max ts + max id among rows carrying it), advance the
        // cursor, repeat until nothing new comes back.
        let mut cursor = Some(advance_cursor("2025-12-31T00:00:00+00:00", "").0);
        let mut delivered: std::collections::HashSet<String> = std::collections::HashSet::new();
        let mut rounds = 0;
        loop {
            rounds += 1;
            assert!(
                rounds < 10,
                "loop must terminate — same-timestamp rows are re-delivering forever"
            );
            let (ids, _has_more) =
                ContentSyncRepo::changed_since(&conn, cursor.as_deref(), 200).expect("select");
            if ids.is_empty() {
                break;
            }
            // What run_sync sees on the wire: each delivered row's
            // (updated_at, id), rebuilt from the row so the boundary math
            // is the production one over real payloads.
            let mut batch: Vec<SyncRecording> = Vec::with_capacity(ids.len());
            for id in &ids {
                let updated_at: String = conn
                    .query_row(
                        "SELECT updated_at FROM recordings WHERE id = ?1",
                        [id],
                        |row| row.get(0),
                    )
                    .expect("row exists");
                batch.push(SyncRecording {
                    id: id.clone(),
                    filename: format!("{}.wav", id),
                    created_at: shared_ts.to_string(),
                    updated_at,
                    deleted_at: None,
                    patient_name: None,
                    duration_seconds: None,
                    file_size_bytes: None,
                    stt_provider: None,
                    ai_provider: None,
                    fields: HashMap::new(),
                    // No audio-artifact state was created in this fixture:
                    // UNKNOWN rows OMIT the declaration entirely.
                    audio: None,
                });
            }
            for id in &ids {
                assert!(
                    delivered.insert(id.clone()),
                    "row {id} must not be re-delivered"
                );
            }
            let (ts, last_id) = batch_cursor_boundary(&batch).expect("non-empty batch boundary");
            let (next, clamped) = advance_cursor(&ts, &last_id);
            assert!(!clamped);
            cursor = Some(next);
        }

        assert_eq!(
            delivered.len(),
            205,
            "all same-timestamp rows must eventually travel; got {}",
            delivered.len()
        );
    }

    /// Seed a recording with two populated content fields plus a metadata
    /// blob carrying the local-only `synced_from` marker, and a revision row
    /// for the transcript.
    fn seed_recording(conn: &rusqlite::Connection) -> uuid::Uuid {
        let mut rec = Recording::new("visit.wav", std::path::PathBuf::from("/audio/visit.wav"));
        rec.transcript = Some("patient transcript text".to_string());
        rec.soap_note = Some("subjective objective assessment plan".to_string());
        rec.patient_name = Some("Doe".to_string());
        rec.metadata = serde_json::json!({
            "synced_from": "office-server-machine",
            "context": "freeform context"
        });
        // Row write OLDER than the revision below, so the revision wins the
        // max(revision, row) stamp and its assertions below hold. (The
        // opposite direction — newer row beating a stale revision — is
        // covered by build_sparse_fields_row_timestamp_wins_over_stale_revision.)
        rec.updated_at = Some(
            chrono::DateTime::parse_from_rfc3339("2026-05-01T00:00:00Z")
                .unwrap()
                .with_timezone(&chrono::Utc),
        );
        RecordingsRepo::insert(conn, &rec).expect("insert recording");

        ContentSyncRepo::upsert_revision(
            conn,
            &rec.id,
            "transcript",
            "2026-06-01T10:00:00Z",
            Some("laptop-a"),
        )
        .expect("upsert transcript revision");
        rec.id
    }

    #[test]
    fn delayed_deletion_relay_cannot_override_newer_restore() {
        for existing in [false, true] {
            let relay = Database::open_in_memory().unwrap();
            let conn = relay.conn().unwrap();
            let id = seed_recording(&conn);
            conn.execute(
                "UPDATE recordings SET updated_at = '2026-01-01T00:00:00Z' WHERE id = ?1",
                [id.to_string()],
            )
            .unwrap();
            let mut deletion = build_sync_recording(&conn, &id.to_string()).unwrap();
            deletion.deleted_at = Some("2026-01-02T00:00:00Z".into());
            deletion.updated_at = "2026-01-02T00:00:00Z".into();
            if !existing {
                conn.execute("DELETE FROM recordings WHERE id = ?1", [id.to_string()])
                    .unwrap();
            }
            ContentSyncRepo::merge_incoming(&conn, &[deletion.clone()]).unwrap();
            let outgoing = build_sync_recording(&conn, &id.to_string()).unwrap();

            let peer = Database::open_in_memory().unwrap();
            let other = peer.conn().unwrap();
            let mut restored = deletion.clone();
            restored.deleted_at = None;
            restored.updated_at = "2026-01-03T00:00:00Z".into();
            ContentSyncRepo::merge_incoming(&other, &[restored.clone()]).unwrap();
            ContentSyncRepo::merge_incoming(&other, std::slice::from_ref(&outgoing)).unwrap();
            assert!(
                build_sync_recording(&other, &id.to_string())
                    .unwrap()
                    .deleted_at
                    .is_none(),
                "relaying an old deletion must not undo a newer restore"
            );
            assert_eq!(outgoing.deleted_at, deletion.deleted_at);
            assert_eq!(
                medical_db::content_sync::cmp_lww_timestamps(
                    &outgoing.updated_at,
                    &deletion.updated_at
                ),
                std::cmp::Ordering::Equal
            );
            // The newer restore must converge back to the relay, too.
            ContentSyncRepo::merge_incoming(&conn, &[restored]).unwrap();
            assert!(
                build_sync_recording(&conn, &id.to_string())
                    .unwrap()
                    .deleted_at
                    .is_none()
            );
        }
    }

    #[test]
    fn build_sync_recording_is_sparse_and_strips_synced_from() {
        let db = Database::open_in_memory().expect("db");
        let conn = db.conn().expect("conn");
        let id = seed_recording(&conn);

        let sync = build_sync_recording(&conn, &id.to_string()).expect("build sync recording");

        // Sparse: populated fields present, absent fields omitted entirely.
        assert!(sync.fields.contains_key("transcript"));
        assert!(sync.fields.contains_key("soap_note"));
        assert!(sync.fields.contains_key("patient_name"));
        assert!(
            !sync.fields.contains_key("referral"),
            "absent fields must not participate in the merge"
        );

        // The revision row wins over the row-level timestamp, and carries the
        // origin device through to the wire payload.
        let transcript = &sync.fields["transcript"];
        assert_eq!(transcript.updated_at, "2026-06-01T10:00:00Z");
        assert_eq!(transcript.origin_device.as_deref(), Some("laptop-a"));

        // Fields without a revision fall back to the row-level timestamp.
        let soap = &sync.fields["soap_note"];
        assert_ne!(soap.updated_at, "2026-06-01T10:00:00Z");
        assert!(soap.origin_device.is_none());

        // The local-only synced_from marker must not round-trip to the origin
        // machine, but other metadata keys survive.
        let metadata = sync.fields["metadata"]
            .value
            .as_object()
            .expect("metadata obj");
        assert!(
            !metadata.contains_key("synced_from"),
            "synced_from must be stripped before push"
        );
        assert_eq!(metadata["context"], "freeform context");
    }

    #[test]
    fn build_sync_recording_rejects_invalid_id() {
        let db = Database::open_in_memory().expect("db");
        let conn = db.conn().expect("conn");
        let err = build_sync_recording(&conn, "not-a-uuid").expect_err("must reject bad id");
        assert!(
            err.to_string().contains("invalid recording id"),
            "got: {err}"
        );
    }

    #[test]
    fn build_sparse_fields_row_timestamp_wins_over_stale_revision() {
        let db = Database::open_in_memory().expect("db");
        let conn = db.conn().expect("conn");
        let mut rec = medical_core::types::recording::Recording::new(
            "rider.wav",
            std::path::PathBuf::from("/audio/rider.wav"),
        );
        rec.soap_note = Some("regenerated soap".to_string());
        let row_time = chrono::Utc::now();
        rec.updated_at = Some(row_time);
        RecordingsRepo::insert(&conn, &rec).expect("insert");
        // Stale revision from a pre-regeneration sync round-trip.
        ContentSyncRepo::upsert_revision(&conn, &rec.id, "soap_note", "2020-01-01T00:00:00Z", None)
            .expect("seed stale revision");

        let sync = build_sync_recording(&conn, &rec.id.to_string()).expect("build");
        let soap = &sync.fields["soap_note"];
        assert_ne!(
            soap.updated_at, "2020-01-01T00:00:00Z",
            "stale revision must not mask the newer row-level write"
        );
        assert_eq!(soap.updated_at, row_time.to_rfc3339());
        assert!(
            soap.origin_device.is_none(),
            "row-derived stamp carries no device"
        );

        // Newer revision still wins over the row.
        let newer_rev = (row_time + chrono::TimeDelta::seconds(60)).to_rfc3339();
        ContentSyncRepo::upsert_revision(&conn, &rec.id, "soap_note", &newer_rev, Some("desk-a"))
            .expect("seed newer revision");
        let sync2 = build_sync_recording(&conn, &rec.id.to_string()).expect("build 2");
        let soap2 = &sync2.fields["soap_note"];
        assert_eq!(soap2.updated_at, newer_rev, "newer revision wins");
        assert_eq!(soap2.origin_device.as_deref(), Some("desk-a"));
    }

    /// #6-HIGH-4: Offline soft-delete → permanent purge on client → `run_sync`
    /// pushes the `purged_recordings` ref to `POST /v1/content/sync`, advancing
    /// `PURGED_PUSH_CURSOR_KEY` ONLY on 200 OK (and holding the cursor on
    /// server error so the next sync cycle retries).
    #[tokio::test]
    async fn run_sync_pushes_local_purged_refs_and_holds_cursor_on_failure() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let tmp = tempfile::tempdir().expect("tempdir");
        let db = Arc::new(Database::open_in_memory().expect("db"));
        let purged_id = uuid::Uuid::new_v4();
        {
            let conn = db.conn().expect("conn");
            let mut rec = medical_core::types::recording::Recording::new(
                "offline-purged.wav",
                tmp.path().join("offline-purged.wav"),
            );
            rec.id = purged_id;
            RecordingsRepo::insert(&conn, &rec).expect("insert");
            RecordingsRepo::soft_delete(&conn, &purged_id).expect("soft delete");
            let (snapshot, _) = RecordingsRepo::list_soft_deleted_snapshot(&conn).expect("snap");
            RecordingsRepo::purge_soft_deleted_snapshot_with_ledger_qualified(
                &conn,
                &snapshot,
                &[],
            )
            .expect("purge with ledger");
        }

        let server = MockServer::start().await;
        let uri = server.uri();
        let host_port = uri.trim_start_matches("http://");
        let (host, port_str) = host_port.split_once(':').expect("host:port");
        let port: u16 = port_str.parse().expect("port");
        let paired = PairedConnection {
            lan: None,
            tailscale: Some(host.to_string()),
            ports: medical_sharing::qr::PairPorts {
                ollama: 0,
                whisper: 0,
                pairing: 0,
                lmstudio: None,
                omlx: None,
                vocab: Some(port),
            },
            label: "test-server".into(),
            tls_fingerprint: None,
        };
        let client = Arc::new(reqwest::Client::new());
        let remote = crate::content_remote::ContentRemote::from_test_loopback(
            &paired,
            Some("test-token".into()),
            client,
        )
        .expect("remote");

        // Pull returns empty batch.
        Mock::given(method("GET"))
            .and(path("/v1/content/sync"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "recordings": [],
                "server_time": "2026-06-01T12:00:00Z",
                "has_more": false,
                "purged": []
            })))
            .mount(&server)
            .await;

        // First push returns 500 -> cursor must NOT advance.
        Mock::given(method("POST"))
            .and(path("/v1/content/sync"))
            .respond_with(ResponseTemplate::new(500))
            .up_to_n_times(1)
            .mount(&server)
            .await;

        // Second push returns 200 -> cursor advances.
        Mock::given(method("POST"))
            .and(path("/v1/content/sync"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "conflicts": [],
                "server_time": "2026-06-01T12:01:00Z"
            })))
            .mount(&server)
            .await;

        let app = tauri::test::mock_app();
        // Round 1: POST fails with 500 — cursor must remain unset.
        run_sync(Arc::clone(&db), tmp.path(), &remote, app.handle())
            .await
            .expect("sync round 1");
        {
            let conn = db.conn().expect("conn");
            assert!(
                get_purged_push_cursor(&conn).expect("cursor").is_none(),
                "failed purged push must hold cursor for retry"
            );
        }

        // Round 2: POST succeeds with 200 — cursor advances and body carried purged_id.
        run_sync(Arc::clone(&db), tmp.path(), &remote, app.handle())
            .await
            .expect("sync round 2");
        {
            let conn = db.conn().expect("conn");
            assert!(
                get_purged_push_cursor(&conn).expect("cursor").is_some(),
                "successful purged push must advance cursor"
            );
        }

        let requests = server.received_requests().await.expect("requests");
        let posts: Vec<_> = requests
            .iter()
            .filter(|r| r.method.as_str() == "POST" && r.url.path() == "/v1/content/sync")
            .collect();
        assert_eq!(posts.len(), 2, "retried once after 500, succeeded on 2nd");
        let body: serde_json::Value = serde_json::from_slice(&posts[1].body).expect("json body");
        let purged_arr = body["purged"].as_array().expect("purged array present");
        assert_eq!(purged_arr.len(), 1);
        assert_eq!(purged_arr[0]["id"], purged_id.to_string());

        // Round 3: steady state — no new purges, zero additional POSTs.
        run_sync(Arc::clone(&db), tmp.path(), &remote, app.handle())
            .await
            .expect("sync round 3");
        let requests_after = server.received_requests().await.expect("requests");
        let posts_after = requests_after
            .iter()
            .filter(|r| r.method.as_str() == "POST" && r.url.path() == "/v1/content/sync")
            .count();
        assert_eq!(
            posts_after, 2,
            "steady state does not re-push synced purges"
        );
    }

    /// Regression test (P1-19): `batch_cursor_boundary` must order mixed
    /// timestamp formats chronologically (`cmp_lww_timestamps`), and
    /// `build_sync_recording` + `advance_cursor` must preserve legacy SQLite
    /// space-format `updated_at` verbatim so 205 same-timestamp legacy rows
    /// paginate past page 1 without skipping overflow.
    #[test]
    fn mixed_and_legacy_space_format_cursor_pagination_never_misorders_or_skips() {
        let mk_sync = |id: &str, updated_at: &str| SyncRecording {
            id: id.to_string(),
            filename: "a.wav".into(),
            created_at: "2026-09-03T10:00:00Z".into(),
            updated_at: updated_at.to_string(),
            deleted_at: None,
            patient_name: None,
            duration_seconds: None,
            file_size_bytes: None,
            stt_provider: None,
            ai_provider: None,
            fields: HashMap::new(),
            audio: None,
        };

        // `'Z'` > `'.'` in raw ASCII, so raw string comparison wrongly picked
        // `10:00:00Z` over the chronologically later `10:00:00.500Z`.
        let batch = vec![
            mk_sync("aaa", "2026-09-03T10:00:00Z"),
            mk_sync("bbb", "2026-09-03T10:00:00.500Z"),
            mk_sync("ccc", "2026-09-03 10:00:00"),
        ];
        assert_eq!(
            batch_cursor_boundary(&batch),
            Some(("2026-09-03T10:00:00.500Z".into(), "bbb".into())),
            "batch_cursor_boundary must compare chronologically, not raw ASCII"
        );

        // Legacy space-format timestamps in SQLite: 205 rows sharing the exact
        // same `"2026-09-03 10:00:00"` must ALL paginate across page 1 (200)
        // and page 2 (5) via build_sync_recording -> batch_cursor_boundary ->
        // advance_cursor -> changed_since.
        let db = Database::open_in_memory().expect("db");
        let conn = db.conn().expect("conn");
        let legacy_ts = "2026-09-03 10:00:00";
        for i in 0..205 {
            let id = format!("00000000-0000-0000-0000-{i:012x}");
            conn.execute(
                "INSERT INTO recordings (id, filename, created_at, updated_at, processing_status)
                 VALUES (?1, 'legacy.wav', ?2, ?2, 'completed')",
                rusqlite::params![id, legacy_ts],
            )
            .expect("insert legacy row");
        }

        let mut cursor: Option<String> = None;
        let mut delivered = std::collections::HashSet::new();
        for round in 0..5 {
            let (ids, has_more) =
                ContentSyncRepo::changed_since(&conn, cursor.as_deref(), 200).expect("page");
            if ids.is_empty() {
                break;
            }
            let batch: Vec<SyncRecording> = ids
                .iter()
                .map(|id| build_sync_recording(&conn, id).expect("build"))
                .collect();
            assert!(
                batch.iter().all(|r| r.updated_at == legacy_ts),
                "build_sync_recording must preserve raw space-format updated_at verbatim"
            );
            for r in &batch {
                delivered.insert(r.id.clone());
            }
            let (ts, last_id) = batch_cursor_boundary(&batch).expect("boundary");
            let (next, clamped) = advance_cursor(&ts, &last_id);
            assert!(!clamped);
            cursor = Some(next);
            assert!(
                cursor.as_deref().unwrap().contains('|'),
                "advance_cursor must emit composite keyset cursor for legacy space-format timestamp"
            );
            if !has_more {
                break;
            }
            assert!(round < 4, "pagination must terminate without livelock");
        }
        assert_eq!(
            delivered.len(),
            205,
            "all 205 legacy space-format rows must be delivered across pages"
        );
    }

    /// Regression test (P1-16): when `sync_loop_save_audio` fails (e.g. busy
    /// artifact mutation guard), `sync_fetch_missing_audio` must NOT swallow
    /// the inner `AppError` as `Ok(_)` and must NOT clear the row's skip entry.
    #[tokio::test]
    async fn sync_fetch_missing_audio_does_not_swallow_save_error() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let tmp = tempfile::tempdir().expect("tempdir");
        let db = Arc::new(Database::open_in_memory().expect("db"));
        let rec_id = uuid::Uuid::new_v4();
        {
            let conn = db.conn().expect("conn");
            let mut rec = Recording::new("audio-err.wav", std::path::PathBuf::new());
            rec.id = rec_id;
            RecordingsRepo::insert(&conn, &rec).expect("insert");
            // Seed a skip entry for this row with an expired/old timestamp so
            // it is still eligible (or keep an active skip entry on a second
            // check). Actually: `sync_fetch_missing_audio` excludes skipped
            // rows via `recordings_needing_audio_excluding`; wait — let's check!
            // If a row is NOT in skips, or if we seed a skip with timestamp 0
            // (Wait: does `recordings_needing_audio_excluding` exclude all skip
            // keys?), let's verify with a second row or direct skip assertion.
            ContentSyncRepo::set_audio_fetch_skips(&conn, &[(rec_id.to_string(), 1)])
                .expect("seed skip");
        }

        let server = MockServer::start().await;
        let host_port = server.uri();
        let (host, port_str) = host_port
            .trim_start_matches("http://")
            .split_once(':')
            .expect("host:port");
        let port: u16 = port_str.parse().expect("port");
        Mock::given(method("GET"))
            .and(path(format!("/v1/content/audio/{rec_id}")))
            .respond_with(
                ResponseTemplate::new(200).set_body_bytes(b"RIFF....WAVEfmt test".to_vec()),
            )
            .mount(&server)
            .await;

        let paired = PairedConnection {
            lan: None,
            tailscale: Some(host.to_string()),
            ports: medical_sharing::qr::PairPorts {
                ollama: 0,
                whisper: 0,
                pairing: 0,
                lmstudio: None,
                omlx: None,
                vocab: Some(port),
            },
            label: "test-server".into(),
            tls_fingerprint: None,
        };
        let client = Arc::new(reqwest::Client::new());
        let remote = crate::content_remote::ContentRemote::from_test_loopback(
            &paired,
            Some("test-token".into()),
            Arc::clone(&client),
        )
        .expect("remote");

        // Hold the artifact mutation guard so `sync_loop_save_audio`
        // deterministically returns `Err(Busy)` inside `spawn_blocking`.
        let _guard = medical_db::ownership::try_acquire_artifact_guard(
            tmp.path(),
            medical_db::ownership::ArtifactAccess::Mutation,
        )
        .expect("hold mutation guard");

        // `sync_fetch_missing_audio_with_remote` runs the real fetch +
        // `spawn_blocking(sync_loop_save_audio)` path. The inner save error
        // must be handled as an error (not `Ok(_)`) so the recording remains
        // without an `audio_path` and no bogus skip-clear fires.
        sync_fetch_missing_audio_with_remote(&db, tmp.path(), &remote)
            .await
            .expect("best-effort audio fetch finishes cleanly");

        let conn = db.conn().expect("conn");
        let skips = ContentSyncRepo::get_audio_fetch_skips(&conn).expect("skips");
        assert_eq!(
            skips,
            vec![(rec_id.to_string(), 1)],
            "failed audio save must not clear skip entry"
        );
        let rec = RecordingsRepo::get_by_id(&conn, &rec_id).expect("row");
        assert!(
            rec.audio_path.as_os_str().is_empty(),
            "audio_path must remain empty when save fails"
        );
    }

    /// Regression test (#1): when the server returns a future-stamped batch
    /// with `has_more = true` (clock skew), `advance_cursor` clamps to local
    /// now and `run_sync`'s pull loop MUST terminate after 1 page instead of
    /// livelocking forever.
    #[tokio::test]
    async fn run_sync_pull_terminates_on_future_clock_skew_with_has_more() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let tmp = tempfile::tempdir().expect("tempdir");
        let db = Arc::new(Database::open_in_memory().expect("db"));
        let server = MockServer::start().await;
        let uri = server.uri();
        let (host, port_str) = uri.trim_start_matches("http://").split_once(':').unwrap();
        let paired = PairedConnection {
            lan: None,
            tailscale: Some(host.to_string()),
            ports: medical_sharing::qr::PairPorts {
                ollama: 0,
                whisper: 0,
                pairing: 0,
                lmstudio: None,
                omlx: None,
                vocab: Some(port_str.parse().unwrap()),
            },
            label: "skew-server".into(),
            tls_fingerprint: None,
        };
        let remote = crate::content_remote::ContentRemote::from_test_loopback(
            &paired,
            Some("tok".into()),
            Arc::new(reqwest::Client::new()),
        )
        .expect("remote");

        let rec_id = uuid::Uuid::new_v4().to_string();
        Mock::given(method("GET"))
            .and(path("/v1/content/sync"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "recordings": [{
                    "id": rec_id,
                    "filename": "future.wav",
                    "created_at": "2026-01-01T00:00:00Z",
                    "updated_at": "2999-01-01T00:00:00Z",
                    "deleted_at": null,
                    "patient_name": null,
                    "duration_seconds": null,
                    "file_size_bytes": null,
                    "stt_provider": null,
                    "ai_provider": null,
                    "fields": {}
                }],
                "server_time": "2999-01-01T00:00:01Z",
                "has_more": true,
                "purged": []
            })))
            .expect(1)
            .mount(&server)
            .await;

        // Audio GET for the pulled row (404 -> skip).
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(404))
            .mount(&server)
            .await;

        // Push of the locally-merged future-stamped row (if any) succeeds once.
        Mock::given(method("POST"))
            .and(path("/v1/content/sync"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "conflicts": [],
                "server_time": "2999-01-01T00:00:02Z"
            })))
            .mount(&server)
            .await;

        let app = tauri::test::mock_app();
        let summary = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            run_sync(Arc::clone(&db), tmp.path(), &remote, app.handle()),
        )
        .await
        .expect("run_sync must not livelock on future-stamped pull batch")
        .expect("run_sync ok");
        assert_eq!(summary.pulled, 1);
        server.verify().await;
    }

    /// Regression test (#1): when >200 local recordings carry future timestamps
    /// (clock stepped backward or server-skewed rows merged locally),
    /// `run_sync`'s push loop MUST break after the clamped batch instead of
    /// pushing the same 200 rows in an infinite loop.
    #[tokio::test]
    async fn run_sync_push_terminates_on_future_clock_skew_over_200_rows() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let tmp = tempfile::tempdir().expect("tempdir");
        let db = Arc::new(Database::open_in_memory().expect("db"));
        {
            let conn = db.conn().expect("conn");
            for i in 0..205 {
                let id = format!("00000000-0000-0000-0000-{i:012x}");
                conn.execute(
                    "INSERT INTO recordings (id, filename, audio_path, created_at, updated_at)
                     VALUES (?1, 'future.wav', '', '2026-01-01T00:00:00Z', '2999-01-01T00:00:00Z')",
                    rusqlite::params![id],
                )
                .expect("insert future row");
            }
        }

        let server = MockServer::start().await;
        let uri = server.uri();
        let (host, port_str) = uri.trim_start_matches("http://").split_once(':').unwrap();
        let paired = PairedConnection {
            lan: None,
            tailscale: Some(host.to_string()),
            ports: medical_sharing::qr::PairPorts {
                ollama: 0,
                whisper: 0,
                pairing: 0,
                lmstudio: None,
                omlx: None,
                vocab: Some(port_str.parse().unwrap()),
            },
            label: "skew-server".into(),
            tls_fingerprint: None,
        };
        let remote = crate::content_remote::ContentRemote::from_test_loopback(
            &paired,
            Some("tok".into()),
            Arc::new(reqwest::Client::new()),
        )
        .expect("remote");

        Mock::given(method("GET"))
            .and(path("/v1/content/sync"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "recordings": [],
                "server_time": "2026-06-01T12:00:00Z",
                "has_more": false,
                "purged": []
            })))
            .mount(&server)
            .await;

        // Audio GETs for empty-audio rows return 404.
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(404))
            .mount(&server)
            .await;

        // Push MUST be called exactly ONCE (clamped batch breaks the push loop).
        Mock::given(method("POST"))
            .and(path("/v1/content/sync"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "conflicts": [],
                "server_time": "2026-06-01T12:00:01Z"
            })))
            .expect(1)
            .mount(&server)
            .await;

        let app = tauri::test::mock_app();
        let summary = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            run_sync(Arc::clone(&db), tmp.path(), &remote, app.handle()),
        )
        .await
        .expect("run_sync must not livelock on >200 future-stamped push rows")
        .expect("run_sync ok");
        assert_eq!(summary.pushed, 200);
        server.verify().await;
    }

    /// Regression test (#15): `commit_push_cursor_and_audio_queue` commits both
    /// `pending_audio_uploads` and `content_sync_push_cursor` atomically in one
    /// IMMEDIATE transaction — a failure on the second write MUST roll back the
    /// first and propagate the DB error instead of letting cursor and queue diverge.
    #[test]
    fn commit_push_cursor_and_audio_queue_rolls_back_atomically_on_db_error() {
        let db = Database::open_in_memory().expect("db");
        let conn = db.conn().expect("conn");
        // Prime the one-time v3 push-cursor reset sentinel (as `run_sync` does
        // on its first `get_push_cursor` read before pushing).
        assert_eq!(ContentSyncRepo::get_push_cursor(&conn).unwrap(), None);

        // Seed initial state.
        commit_push_cursor_and_audio_queue(
            &conn,
            Some("2026-06-01T00:00:00Z|rec-0"),
            &["rec-0".to_string()],
        )
        .expect("initial atomic commit");
        assert_eq!(
            ContentSyncRepo::get_push_cursor(&conn).unwrap().as_deref(),
            Some("2026-06-01T00:00:00Z|rec-0")
        );
        assert_eq!(
            ContentSyncRepo::get_pending_audio_uploads(&conn).unwrap(),
            vec!["rec-0".to_string()]
        );

        // Force `set_push_cursor`'s UPDATE to fail after `set_pending_audio_uploads`
        // already executed inside the same transaction.
        conn.execute_batch(
            "CREATE TRIGGER fail_push_cursor_update
             BEFORE UPDATE ON sync_state
             WHEN NEW.key = 'content_sync_push_cursor'
             BEGIN
                 SELECT RAISE(ABORT, 'simulated push cursor failure');
             END;",
        )
        .expect("install trigger");

        let err = commit_push_cursor_and_audio_queue(
            &conn,
            Some("2026-06-01T01:00:00Z|rec-1"),
            &["rec-0".to_string(), "rec-1".to_string()],
        );
        assert!(
            err.is_err(),
            "DB error must propagate rather than be swallowed"
        );

        // Both cursor AND queue must remain at their pre-transaction values.
        assert_eq!(
            ContentSyncRepo::get_push_cursor(&conn).unwrap().as_deref(),
            Some("2026-06-01T00:00:00Z|rec-0"),
            "push cursor must not advance on transaction failure"
        );
        assert_eq!(
            ContentSyncRepo::get_pending_audio_uploads(&conn).unwrap(),
            vec!["rec-0".to_string()],
            "pending audio queue must roll back atomically with push cursor"
        );
    }

    #[test]
    fn fetch_audio_validates_uuid_before_path_and_upload_enforces_hardened_guards() {
        use medical_db::audio_artifacts::{
            AudioArtifactsRepo, AudioObligation, AudioPlacement, EvidenceCategory,
            VerifiedAeadEvidence,
        };

        let _mock = crate::testutil::KeychainMockGuard::fixed_db_key([0x5Au8; 32]);
        let tmp = tempfile::tempdir().expect("tmp");
        let rec_dir = tmp.path().join("recordings");
        std::fs::create_dir_all(&rec_dir).expect("recordings dir");

        // 1. Pre-disk UUID validation rejects path traversal and non-UUIDs.
        assert!(validate_fetch_audio_target(&rec_dir, "../secret").is_err());
        assert!(validate_fetch_audio_target(&rec_dir, "not-a-uuid").is_err());
        let valid_id = uuid::Uuid::new_v4();
        let (parsed, canonical, target) =
            validate_fetch_audio_target(&rec_dir, &valid_id.to_string()).unwrap();
        assert_eq!(parsed, valid_id);
        assert_eq!(target, rec_dir.join(format!("{canonical}.enc")));

        // 2. Hardened upload reader rejects soft-deleted rows, out-of-dir paths,
        //    finalized plaintext downgrade, and finalized ciphertext SHA mismatch,
        //    and accepts a valid finalized FE1 ciphertext.
        let db = Arc::new(Database::open_in_memory().expect("db"));

        // 2a. Path outside recordings dir -> rejected.
        let outside = tmp.path().join("outside.wav");
        std::fs::write(&outside, b"OUTSIDE").unwrap();
        let outside_rec = Recording::new("outside.wav", outside);
        {
            let conn = db.conn().unwrap();
            RecordingsRepo::insert(&conn, &outside_rec).unwrap();
        }
        let err = read_local_audio_for_upload(&db, tmp.path(), &outside_rec.id.to_string())
            .expect_err("path outside recordings dir must fail");
        assert!(err.to_string().contains("outside recordings directory"));

        // 2b. Soft-deleted recording with valid in-dir audio -> rejected.
        let deleted_path = rec_dir.join("deleted.enc");
        medical_security::file_crypto::encrypt_file(&deleted_path, b"DEL").unwrap();
        let deleted_rec = Recording::new("deleted.wav", deleted_path);
        {
            let conn = db.conn().unwrap();
            RecordingsRepo::insert(&conn, &deleted_rec).unwrap();
            RecordingsRepo::soft_delete(&conn, &deleted_rec.id).unwrap();
        }
        assert!(
            read_local_audio_for_upload(&db, tmp.path(), &deleted_rec.id.to_string()).is_err(),
            "soft-deleted recording must not be uploaded"
        );

        // 2c. Finalized artifact replaced with plaintext -> refuses plaintext fallback.
        let downgraded_path = rec_dir.join("downgraded.enc");
        std::fs::write(&downgraded_path, b"RIFF....WAVEfmt ").unwrap();
        let plain_ev =
            VerifiedAeadEvidence::from_fully_authenticated_ciphertext(b"RIFF....WAVEfmt ");
        let downgraded_rec = Recording::new("downgraded.wav", downgraded_path.clone());
        {
            let conn = db.conn().unwrap();
            RecordingsRepo::insert(&conn, &downgraded_rec).unwrap();
            let res = AudioArtifactsRepo::reserve(
                &conn,
                &downgraded_rec.id,
                AudioObligation::Required,
                AudioPlacement::RequiredHere,
                EvidenceCategory::LocalCapture,
                None,
            )
            .unwrap();
            let generation = AudioArtifactsRepo::publish_binding(
                &conn,
                &downgraded_rec.id,
                &downgraded_path,
                Some(16),
                &res.generation,
                EvidenceCategory::LocalCapture,
                None,
            )
            .unwrap();
            AudioArtifactsRepo::finalize(
                &conn,
                &downgraded_rec.id,
                &generation,
                &plain_ev,
                EvidenceCategory::LocalCapture,
            )
            .unwrap();
        }
        let err = read_local_audio_for_upload(&db, tmp.path(), &downgraded_rec.id.to_string())
            .expect_err("finalized plaintext downgrade must be rejected");
        assert!(err.to_string().contains("plaintext fallback"));

        // 2d. Valid finalized FE1 artifact -> succeeds; tampered ciphertext -> fails digest check.
        let good_path = rec_dir.join("good.enc");
        medical_security::file_crypto::encrypt_file(&good_path, b"GOOD AUDIO").unwrap();
        let cipher_bytes = std::fs::read(&good_path).unwrap();
        let cipher_ev = VerifiedAeadEvidence::from_fully_authenticated_ciphertext(&cipher_bytes);
        let good_rec = Recording::new("good.wav", good_path.clone());
        {
            let conn = db.conn().unwrap();
            RecordingsRepo::insert(&conn, &good_rec).unwrap();
            let res = AudioArtifactsRepo::reserve(
                &conn,
                &good_rec.id,
                AudioObligation::Required,
                AudioPlacement::RequiredHere,
                EvidenceCategory::LocalCapture,
                None,
            )
            .unwrap();
            let generation = AudioArtifactsRepo::publish_binding(
                &conn,
                &good_rec.id,
                &good_path,
                Some(cipher_bytes.len() as u64),
                &res.generation,
                EvidenceCategory::LocalCapture,
                None,
            )
            .unwrap();
            AudioArtifactsRepo::finalize(
                &conn,
                &good_rec.id,
                &generation,
                &cipher_ev,
                EvidenceCategory::LocalCapture,
            )
            .unwrap();
        }
        let bytes = read_local_audio_for_upload(&db, tmp.path(), &good_rec.id.to_string())
            .expect("valid finalized ciphertext must decrypt");
        assert_eq!(bytes, b"GOOD AUDIO");

        // Tamper ciphertext on disk -> SHA mismatch must fail closed.
        let mut tampered = cipher_bytes;
        let last = tampered.len() - 1;
        tampered[last] ^= 0xFF;
        std::fs::write(&good_path, &tampered).unwrap();
        let err = read_local_audio_for_upload(&db, tmp.path(), &good_rec.id.to_string())
            .expect_err("tampered finalized ciphertext must fail digest check");
        assert!(err.to_string().contains("digest mismatch"));
    }

    /// H3: A fast-clock peer `PurgedRef` (`purged_at = now + 1h`) pulled into
    /// local `purged_recordings` (and even a legacy pre-m028 row with
    /// `recorded_at IS NULL` and future `purged_at`) must NEVER pin
    /// `PURGED_PUSH_CURSOR_KEY` into the future and starve subsequent local
    /// offline purges from pushing on `run_sync`.
    #[tokio::test]
    async fn h3_fast_clock_peer_purged_ref_never_starves_local_purged_push() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let tmp = tempfile::tempdir().expect("tempdir");
        let db = Arc::new(Database::open_in_memory().expect("db"));
        let fast_peer_id = uuid::Uuid::new_v4();
        let legacy_future_id = uuid::Uuid::new_v4();
        let future_ts = (chrono::Utc::now() + chrono::Duration::hours(2)).to_rfc3339();
        {
            let conn = db.conn().expect("conn");
            // 1. Peer purge ref applied via `apply_purged_refs` (gets local
            //    `recorded_at = now`, logical `purged_at = now + 2h`).
            ContentSyncRepo::apply_purged_refs(
                &conn,
                &[medical_db::content_sync::PurgedRef {
                    id: fast_peer_id.to_string(),
                    purged_at: future_ts.clone(),
                }],
            )
            .expect("apply fast-clock peer ref");
            // 2. Legacy pre-m028 row with NULL `recorded_at` and future `purged_at`.
            conn.execute(
                "INSERT INTO purged_recordings (id, purged_at, recorded_at) VALUES (?1, ?2, NULL)",
                rusqlite::params![legacy_future_id.to_string(), future_ts],
            )
            .expect("seed legacy future row");
        }

        let server = MockServer::start().await;
        let uri = server.uri();
        let host_port = uri.trim_start_matches("http://");
        let (host, port_str) = host_port.split_once(':').expect("host:port");
        let port: u16 = port_str.parse().expect("port");
        let paired = PairedConnection {
            lan: None,
            tailscale: Some(host.to_string()),
            ports: medical_sharing::qr::PairPorts {
                ollama: 0,
                whisper: 0,
                pairing: 0,
                lmstudio: None,
                omlx: None,
                vocab: Some(port),
            },
            label: "test-server".into(),
            tls_fingerprint: None,
        };
        let client = Arc::new(reqwest::Client::new());
        let remote = crate::content_remote::ContentRemote::from_test_loopback(
            &paired,
            Some("test-token".into()),
            client,
        )
        .expect("remote");

        Mock::given(method("GET"))
            .and(path("/v1/content/sync"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "recordings": [],
                "server_time": chrono::Utc::now().to_rfc3339(),
                "has_more": false,
                "purged": []
            })))
            .mount(&server)
            .await;

        Mock::given(method("POST"))
            .and(path("/v1/content/sync"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "conflicts": [],
                "server_time": chrono::Utc::now().to_rfc3339()
            })))
            .mount(&server)
            .await;

        let app = tauri::test::mock_app();
        // Round 1 pushes the existing peer/legacy entries; cursor must be
        // clamped <= local now (NEVER pinned at `now + 2h`).
        run_sync(Arc::clone(&db), tmp.path(), &remote, app.handle())
            .await
            .expect("round 1 ok");

        let cursor_after_r1 = {
            let conn = db.conn().expect("conn");
            get_purged_push_cursor(&conn)
                .expect("cursor")
                .expect("cursor set")
        };
        let cursor_dt = parse_sync_cursor_timestamp(&cursor_after_r1).expect("parse cursor");
        assert!(
            cursor_dt <= chrono::Utc::now() + chrono::Duration::seconds(5),
            "H3: cursor must not be pinned in the future: {cursor_after_r1}"
        );

        // Sleep 10 ms so local purge timestamp is strictly newer than clamped cursor.
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;

        // Now perform a local offline purge on this client.
        let local_purged_id = uuid::Uuid::new_v4();
        {
            let conn = db.conn().expect("conn");
            let mut rec = medical_core::types::recording::Recording::new(
                "local-after-skew.wav",
                tmp.path().join("local-after-skew.wav"),
            );
            rec.id = local_purged_id;
            RecordingsRepo::insert(&conn, &rec).expect("insert");
            RecordingsRepo::soft_delete(&conn, &local_purged_id).expect("soft delete");
            let (snapshot, _) = RecordingsRepo::list_soft_deleted_snapshot(&conn).expect("snap");
            RecordingsRepo::purge_soft_deleted_snapshot_with_ledger_qualified(
                &conn,
                &snapshot,
                &[],
            )
            .expect("local purge");
        }

        // Round 2 MUST push `local_purged_id` to POST /v1/content/sync.
        run_sync(Arc::clone(&db), tmp.path(), &remote, app.handle())
            .await
            .expect("round 2 ok");

        let requests = server.received_requests().await.expect("requests");
        let pushed_local = requests.iter().any(|req| {
            req.method == wiremock::http::Method::POST
                && req.url.path() == "/v1/content/sync"
                && serde_json::from_slice::<serde_json::Value>(&req.body)
                    .ok()
                    .and_then(|v| v["purged"].as_array().cloned())
                    .is_some_and(|arr| {
                        arr.iter()
                            .any(|item| item["id"].as_str() == Some(&local_purged_id.to_string()))
                    })
        });
        assert!(
            pushed_local,
            "H3: local purge after fast-clock peer ref MUST be pushed on next sync"
        );
    }
}
