//! Mobile-client API surface: recording ingestion, processing-job status,
//! per-doc-type generation triggers, document read/write, document export,
//! and device self-revocation.
//!
//! Routes (all bearer-gated against the same `TokenStore` as the rest of
//! the :11437 data API):
//!   POST   /v1/recordings                                — create a recording row
//!   GET    /v1/jobs/{recording_id}                       — current job snapshot (JSON)
//!   GET    /v1/jobs/{recording_id}/events                — SSE stage stream
//!   GET    /v1/recordings/{id}/documents/{doc_type}      — fetch one document field
//!   PUT    /v1/recordings/{id}/documents/{doc_type}      — save an edited document
//!   GET    /v1/recordings/{id}/export?format&doc_type    — PDF/DOCX bytes
//!   POST   /v1/devices/self                              — revoke the calling token
//!   POST   /v1/recordings/{id}/generate/{doc_type}       — Wry-only (see below)
//!
//! Audio ingestion intentionally reuses the existing
//! `PUT /v1/content/audio/{recording_id}` endpoint (plaintext bytes,
//! server-side FE1 at-rest encryption, first-write-wins 409) rather than
//! adding a multipart path — one battle-tested audio path, no duplication
//! of the encrypt-in-memory/atomic-rename machinery.
//!
//! Job model: an in-memory registry keyed by recording ID, fed by the SAME
//! `pipeline-progress` / `generation-progress` Tauri events the desktop
//! frontend consumes (attached via [`attach_event_forwarders`]). Stage
//! vocabulary: `queued → transcribing → generating_soap → completed|failed`
//! for the base pipeline; `generating_{referral|letter|synopsis|
//! peer_discussion}` for per-doc-type triggers. Snapshots are ephemeral —
//! they describe in-flight work only; durable state lives on the recording
//! row (and travels via content sync).
//!
//! PHI discipline: SSE payloads carry recording_id/stage/updated_at ONLY —
//! no error text, no names, no content (the mobile client refetches content
//! through the authenticated document endpoints). GET job snapshots include
//! the technical error string (authenticated request, aids debugging).
//! Logs carry IDs, doc types, stages, and byte counts only.

use std::collections::HashMap;
use std::convert::Infallible;
use std::sync::Arc;

use axum::Extension;
use axum::Json;
use axum::extract::Path;
use axum::extract::Query;
use axum::extract::State as AxumState;
use axum::http::StatusCode;
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use chrono::Utc;
use futures_util::Stream;
use medical_core::error::AppError;
use medical_core::types::PatientContext;
use medical_core::types::recording::Recording;
use medical_db::audio_artifacts::{
    AudioArtifactsRepo, AudioObligation, AudioPlacement, EvidenceCategory,
};
use medical_db::recordings::RecordingsRepo;
use serde::Deserialize;
use serde::Serialize;
use tracing::{info, warn};
use uuid::Uuid;

use super::{ApiState, AuthenticatedClient, with_conn};

// ---------------------------------------------------------------------------
// Doc types
// ---------------------------------------------------------------------------

/// The five document types the mobile app can read, write, generate, and
/// export. Mirrors the generation commands + exporters.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum DocType {
    Soap,
    Referral,
    Letter,
    Synopsis,
    PeerDiscussion,
}

impl DocType {
    pub(super) fn as_str(self) -> &'static str {
        match self {
            DocType::Soap => "soap",
            DocType::Referral => "referral",
            DocType::Letter => "letter",
            DocType::Synopsis => "synopsis",
            DocType::PeerDiscussion => "peer_discussion",
        }
    }

    /// The recordings-table column (or metadata key for synopsis) this doc
    /// type persists to.
    fn field_name(self) -> &'static str {
        match self {
            DocType::Soap => "soap_note",
            DocType::Referral => "referral",
            DocType::Letter => "letter",
            DocType::Synopsis => "metadata", // synopsis rides metadata
            DocType::PeerDiscussion => "peer_discussion",
        }
    }
}

/// Accepted `doc_type` path-segment values.
pub(super) fn parse_doc_type(s: &str) -> Option<DocType> {
    match s {
        "soap" => Some(DocType::Soap),
        "referral" => Some(DocType::Referral),
        "letter" => Some(DocType::Letter),
        "synopsis" => Some(DocType::Synopsis),
        "peer_discussion" => Some(DocType::PeerDiscussion),
        _ => None,
    }
}

/// Character cap for document PUT bodies — the desktop editor's own
/// per-field cap function (`commands::recordings_edit::max_chars_for_field`)
/// for the column-backed doc types, so a future desktop cap change cannot
/// silently diverge from the mobile PUT limit. Synopsis rides the metadata
/// patch path, not a desktop editable column, and keeps the historical
/// blanket document cap (routing it through `field_name()` would land on
/// the forward-compat `"metadata"` fallback — 50_000 — and reject
/// legitimately long synopses; pinned by `document_put_caps_per_doc_type`).
fn max_doc_chars(doc: DocType) -> usize {
    match doc {
        DocType::Synopsis => 500_000,
        other => crate::commands::recordings_edit::max_chars_for_field(other.field_name()),
    }
}
/// Character cap for a recording filename on create.
const MAX_FILENAME_CHARS: usize = 255;
/// Character cap for `patient_name` on mobile recording creation.
const MAX_PATIENT_NAME_CHARS: usize = 256;
/// Character cap for `GenerateRequest.context` (matches `MAX_CONTEXT_CHARS`).
const MAX_GENERATE_CONTEXT_CHARS: usize = 50_000;
/// Serialized byte cap for `GenerateRequest.patient_context`.
const MAX_GENERATE_PATIENT_CONTEXT_BYTES: usize = 50_000;
/// Character cap for short text fields on `GenerateRequest`
/// (`physician_name`, `specialty`, `reason`, `template`, `recipient_type`,
/// `urgency`, `letter_type`).
const MAX_GENERATE_SHORT_FIELD_CHARS: usize = 1_000;

/// Read the stored synopsis off a recording's metadata — the
/// medical-export crate's own reader (the synopsis has no dedicated column;
/// `generate_synopsis` persists it as a plain string under
/// `metadata.synopsis`, and an empty string counts as absent).
fn synopsis_of(rec: &Recording) -> Option<&str> {
    medical_export::synopsis_text(rec)
}

/// Whether the recording row exists and is NOT soft-deleted.
///
/// `RecordingsRepo::get_by_id` projects no `deleted_at` column, so a
/// tombstoned row reads as a normal one. Every mobile handler that touches
/// recording content must gate on this — a soft-deleted recording's
/// documents must not be readable, writable, or exportable from a paired
/// device, and a PUT must not resurrect tombstoned fields (the create
/// handler already refuses tombstoned ids with 409 for the same reason).
fn recording_is_active(conn: &medical_db::Connection, uuid: &Uuid) -> bool {
    conn.query_row(
        "SELECT COUNT(*) FROM recordings WHERE id = ?1 AND deleted_at IS NULL",
        [uuid.to_string()],
        |row| row.get::<_, i64>(0),
    )
    .map(|n| n > 0)
    .unwrap_or(false)
}

// ---------------------------------------------------------------------------
// Shared handler scaffolding — the recording-visibility/fan-out steps every
// mobile DB handler repeats (DB blocking offload lives in `super::with_conn`).
// ----------------------------------------------------------------------------

/// The tombstone gate: 404 unless the recording exists and is active.
/// `what` names the rejecting handler for the log line (ids only, no PHI).
fn require_active_recording(
    conn: &medical_db::Connection,
    uuid: &Uuid,
    what: &str,
) -> Result<(), StatusCode> {
    if !recording_is_active(conn, uuid) {
        warn!("{what} rejected, recording not active (404)");
        return Err(StatusCode::NOT_FOUND);
    }
    Ok(())
}

/// Load an active recording for a content-touching handler: tombstone gate
/// first, then the row. A `Database` error maps to 404 (the row was just
/// verified active, so NotFound is the expected shape; anything else is
/// surfaced as the same code the handlers have always used).
fn get_active_recording(
    conn: &medical_db::Connection,
    uuid: &Uuid,
    what: &str,
) -> Result<Recording, StatusCode> {
    require_active_recording(conn, uuid, what)?;
    RecordingsRepo::get_by_id_active(conn, uuid).map_err(|e| match e {
        // A missing or trashed row is a 404; any other DB failure is a 500.
        medical_db::DbError::NotFound(_) => StatusCode::NOT_FOUND,
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    })
}

/// Notify other clients (SSE `content_changed`) and this server's own
/// Recordings/Editor views (`recording-updated` Tauri event) — the same
/// fan-out the audio PUT and the sync push perform.
fn fan_out_recording_changed<R: tauri::Runtime>(state: &ApiState<R>, recording_id: &str) {
    let _ = state.content_changed_tx.send(recording_id.to_string());
    use tauri::Emitter as _;
    let _ = state.app_handle.emit(
        "recording-updated",
        serde_json::json!({ "id": recording_id }),
    );
}

/// Extract the current content for a doc type from a recording row.
fn document_content(rec: &Recording, doc: DocType) -> Option<&str> {
    match doc {
        DocType::Soap => rec.soap_note.as_deref(),
        DocType::Referral => rec.referral.as_deref(),
        DocType::Letter => rec.letter.as_deref(),
        DocType::Synopsis => synopsis_of(rec),
        DocType::PeerDiscussion => rec.peer_discussion.as_deref(),
    }
}

// ---------------------------------------------------------------------------
// Job registry
// ---------------------------------------------------------------------------

/// A single job's current state. `stage` uses the fixed vocabulary described
/// in the module docs; `error` carries the technical failure text (GET only,
/// never SSE).
#[derive(Debug, Clone, Serialize)]
pub(super) struct JobSnapshot {
    pub(super) recording_id: String,
    pub(super) stage: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) error: Option<String>,
    pub(super) updated_at: String,
}

/// Terminal stages — a job in one of these states will never change again
/// (except by a NEW job for the same recording), so its registry entry is
/// safe to evict once stale.
fn stage_is_terminal(stage: &str) -> bool {
    crate::job_stages::is_terminal(stage) || stage == crate::commands::generation::STATUS_CANCELLED
}

/// Evict terminal snapshots older than `max_age`. RFC 3339 stamps compare
/// correctly as strings for identical UTC formats (`to_rfc3339` always
/// emits `+00:00` suffix here, and the stamps are only ever produced by
/// `Utc::now().to_rfc3339()` in this module). Returns entries removed.
///
/// `pub(super)` is a visibility-only test seam (route_tests drives it
/// directly — same precedent as `ocr_image_bytes`).
pub(super) fn prune_terminal(
    jobs: &mut HashMap<String, (u64, JobSnapshot)>,
    max_age: chrono::Duration,
) -> usize {
    let cutoff = (Utc::now() - max_age).to_rfc3339();
    let before = jobs.len();
    jobs.retain(|_, (_, snap)| {
        !(stage_is_terminal(&snap.stage) && snap.updated_at.as_str() < cutoff.as_str())
    });
    before - jobs.len()
}

/// Wire shape of a `pipeline-progress` event (see `commands::pipeline`).
/// In-memory job registry keyed by recording ID.
///
/// Updated from two sources:
/// 1. Live Tauri events (pipeline-progress / generation-progress) via
///    [`attach_event_forwarders`] — authoritative while a command runs.
/// 2. The generation HTTP handler: `queued` on accept, plus a terminal
///    safety net if dispatch returns without emitting a terminal event.
///
/// A request claim outlives intermediate progress and terminal events until
/// dispatch returns, so a nested command cannot admit duplicate requests by
/// announcing completion while its enclosing pipeline is still running.
pub(crate) struct JobRegistry {
    /// `pub(super)` is a visibility-only test seam: route_tests poisons the
    /// lock to pin the recovery contract in [`Self::store`].
    pub(super) inner: std::sync::Mutex<HashMap<String, (u64, JobSnapshot)>>,
    // A nested generation can emit `completed` before its pipeline returns.
    // Lock order, when both are needed: in_flight, then inner.
    in_flight: std::sync::Mutex<HashMap<String, u64>>,
    next_seq: std::sync::atomic::AtomicU64,
    changed: tokio::sync::broadcast::Sender<String>,
}

impl JobRegistry {
    pub(super) fn new() -> Self {
        let (changed, _) = tokio::sync::broadcast::channel::<String>(64);
        Self {
            inner: std::sync::Mutex::new(HashMap::new()),
            in_flight: std::sync::Mutex::new(HashMap::new()),
            next_seq: std::sync::atomic::AtomicU64::new(1),
            changed,
        }
    }

    /// Record a stage transition unconditionally and return its sequence.
    pub(super) fn mark(&self, recording_id: &str, stage: &str, error: Option<String>) -> u64 {
        let seq = self
            .next_seq
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.store(recording_id, stage, error, None, seq);
        seq
    }

    /// Apply a terminal update only when nothing newer was recorded since
    /// `seq` — i.e. the live events stayed silent and the queued snapshot is
    /// still the latest word on this job.
    #[cfg(test)]
    pub(super) fn mark_if_current(
        &self,
        recording_id: &str,
        seq: u64,
        stage: &str,
        error: Option<String>,
    ) {
        self.store(recording_id, stage, error, Some(seq), seq);
    }

    /// Single-lock insert. `expect = Some(seq)` gates on the current entry's
    /// sequence; `None` inserts unconditionally. A poisoned lock is
    /// recovered rather than dropped — progress events must not vanish.
    fn store(
        &self,
        recording_id: &str,
        stage: &str,
        error: Option<String>,
        expect: Option<u64>,
        seq: u64,
    ) {
        let mut guard = match self.inner.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        if let Some(expect) = expect
            && match guard.get(recording_id) {
                Some((current, _)) => *current != expect,
                None => true,
            }
        {
            return; // superseded by a newer mark
        }
        // Amortized prune: every 64th insert sweeps terminal snapshots
        // older than 24h. Keeps the registry bounded over the server's
        // lifetime without a dedicated sweeper task (review note).
        if seq.is_multiple_of(64) {
            let _ = prune_terminal(&mut guard, chrono::Duration::hours(24));
        }
        guard.insert(
            recording_id.to_string(),
            (
                seq,
                JobSnapshot {
                    recording_id: recording_id.to_string(),
                    stage: stage.to_string(),
                    error,
                    updated_at: Utc::now().to_rfc3339(),
                },
            ),
        );
        drop(guard);
        // Best-effort: no SSE subscribers is not an error.
        let _ = self.changed.send(recording_id.to_string());
    }

    /// Atomically claim a `QUEUED` slot for `recording_id` only when no
    /// non-terminal job is currently active for that recording. Returns
    /// `Some(seq)` if claimed, or `None` if an active job is already in flight.
    pub(super) fn try_claim_queued(&self, recording_id: &str) -> Option<u64> {
        let mut in_flight = self.in_flight.lock().unwrap_or_else(|e| e.into_inner());
        if in_flight.contains_key(recording_id) {
            return None;
        }
        let mut guard = match self.inner.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        if let Some((_, snap)) = guard.get(recording_id)
            && !stage_is_terminal(&snap.stage)
        {
            return None;
        }
        let seq = self
            .next_seq
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if seq.is_multiple_of(64) {
            let _ = prune_terminal(&mut guard, chrono::Duration::hours(24));
        }
        guard.insert(
            recording_id.to_string(),
            (
                seq,
                JobSnapshot {
                    recording_id: recording_id.to_string(),
                    stage: crate::job_stages::QUEUED.to_string(),
                    error: None,
                    updated_at: Utc::now().to_rfc3339(),
                },
            ),
        );
        drop(guard);
        let _ = self.changed.send(recording_id.to_string());
        in_flight.insert(recording_id.to_string(), seq);
        Some(seq)
    }

    fn finish_claim(&self, recording_id: &str, seq: u64, stage: &str, error: Option<String>) {
        let mut in_flight = self.in_flight.lock().unwrap_or_else(|e| e.into_inner());
        if in_flight.get(recording_id) != Some(&seq) {
            return;
        }
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        // Preserve authoritative terminal events, but settle partial progress
        // even when it advanced the snapshot sequence. EndpointOffline, for
        // example, intentionally emits no final event from the command.
        let changed = guard
            .get(recording_id)
            .is_none_or(|(_, snap)| !stage_is_terminal(&snap.stage));
        if changed {
            let seq = self
                .next_seq
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            guard.insert(
                recording_id.to_string(),
                (
                    seq,
                    JobSnapshot {
                        recording_id: recording_id.to_string(),
                        stage: stage.to_string(),
                        error,
                        updated_at: Utc::now().to_rfc3339(),
                    },
                ),
            );
        }
        in_flight.remove(recording_id);
        drop(guard);
        drop(in_flight);
        if changed {
            let _ = self.changed.send(recording_id.to_string());
        }
    }

    pub(super) fn get(&self, recording_id: &str) -> Option<JobSnapshot> {
        // Poison recovery mirrors `store`: `.ok()?` here made every lookup
        // return None after a panic-while-locked elsewhere, even as marks
        // kept landing — the SSE/GET surfaces would report "unknown" for a
        // live job (found by registry_internals_tests).
        let guard = match self.inner.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        guard.get(recording_id).map(|(_, snap)| snap.clone())
    }

    pub(super) fn subscribe(&self) -> tokio::sync::broadcast::Receiver<String> {
        self.changed.subscribe()
    }
}

/// Own the request claim through dispatch, including panic/cancellation exits.
struct GenerationClaim {
    jobs: Arc<JobRegistry>,
    recording_id: String,
    seq: Option<u64>,
}

impl GenerationClaim {
    fn finish(mut self, stage: &str, error: Option<String>) {
        if let Some(seq) = self.seq.take() {
            self.jobs
                .finish_claim(&self.recording_id, seq, stage, error);
        }
    }
}

impl Drop for GenerationClaim {
    fn drop(&mut self) {
        if let Some(seq) = self.seq.take() {
            self.jobs.finish_claim(
                &self.recording_id,
                seq,
                crate::job_stages::FAILED,
                Some("Processing was interrupted on the host device.".into()),
            );
        }
    }
}

/// Translate a `generation-progress` status into a job stage.
///
/// `started` maps to `generating_{doc_type}` (matching the pipeline's
/// `generating_soap` vocabulary); `completed`, `cancelled`, `draft_retained`,
/// and `preservation_failed` pass through; `failed: …` (from
/// `format_progress_error`) becomes stage `failed` with the message detached.
/// Any other status (live streaming stats) is ignored.
fn map_generation_event(
    wire: &crate::commands::generation::GenerationProgress,
) -> Option<(String, Option<String>)> {
    use crate::commands::generation::STATUS_CANCELLED;
    use crate::job_stages as stage;
    match wire.status.as_str() {
        stage::STATUS_STARTED => Some((stage::generating(&wire.doc_type), None)),
        stage::COMPLETED => Some((stage::COMPLETED.to_string(), None)),
        stage::DRAFT_RETAINED => Some((stage::DRAFT_RETAINED.to_string(), None)),
        stage::PRESERVATION_FAILED => Some((stage::PRESERVATION_FAILED.to_string(), None)),
        STATUS_CANCELLED => Some((STATUS_CANCELLED.to_string(), None)),
        s if s.starts_with(stage::FAILED) => {
            let prefix = format!("{}:", stage::FAILED);
            let msg = s.strip_prefix(&prefix).unwrap_or(s).trim();
            Some((
                stage::FAILED.to_string(),
                (!msg.is_empty()).then(|| msg.to_string()),
            ))
        }
        _ => None,
    }
}

/// Listener ids for the two event forwarders, returned by
/// [`attach_event_forwarders`] and consumed by [`detach_event_forwarders`]
/// when sharing stops.
#[must_use = "keep these and call detach_event_forwarders on stop, or the listeners leak"]
pub(super) struct EventForwarders {
    pipeline: tauri::EventId,
    generation: tauri::EventId,
}

/// Defense-in-depth sanitizer for error strings stored in [`JobRegistry`] and
/// served over the LAN mobile API (`/v1/jobs/{id}`) (#9.7 / IPC-7).
///
/// Raw provider/event messages can contain arbitrary clinical text and paths.
/// Pattern redaction cannot make these safe: names and free-form diagnoses
/// have no reliable marker. Publish only a fixed failure label; detailed
/// errors stay in the host's existing desktop error flow.
fn sanitize_job_error(raw: Option<String>) -> Option<String> {
    let raw = raw?;
    if raw.trim().is_empty() {
        return None;
    }
    Some("Processing failed on the host device.".to_string())
}

/// Bridge the desktop's Tauri progress events into the job registry.
///
/// Registered once per vocab-API lifetime (server start) and mirrored in
/// route tests. Listening to the same events the desktop frontend consumes
/// means HTTP-triggered and desktop-triggered work are indistinguishable to
/// the registry — one job vocabulary, both entry points. Returns the
/// listener ids so the server owner can [`detach_event_forwarders`] them on
/// stop.
pub(super) fn attach_event_forwarders<R: tauri::Runtime>(
    app_handle: &tauri::AppHandle<R>,
    jobs: &Arc<JobRegistry>,
) -> EventForwarders {
    use tauri::Listener as _;

    let j = Arc::clone(jobs);
    let pipeline = app_handle.listen_any("pipeline-progress", move |event| {
        let Ok(wire) =
            serde_json::from_str::<crate::commands::pipeline::PipelineProgress>(event.payload())
        else {
            return;
        };
        j.mark(
            &wire.recording_id,
            &wire.stage,
            sanitize_job_error(wire.error),
        );
    });

    let j = Arc::clone(jobs);
    let generation = app_handle.listen_any("generation-progress", move |event| {
        let Ok(wire) = serde_json::from_str::<crate::commands::generation::GenerationProgress>(
            event.payload(),
        ) else {
            return;
        };
        if let Some((stage, error)) = map_generation_event(&wire) {
            j.mark(&wire.recording_id, &stage, sanitize_job_error(error));
        }
    });

    EventForwarders {
        pipeline,
        generation,
    }
}

/// Remove the forwarders registered by [`attach_event_forwarders`].
///
/// Without this, every sharing stop→start cycle within one app session
/// permanently leaks two listeners holding an `Arc` to the dead registry —
/// they keep firing (and deserializing) on every pipeline/generation event
/// until the app exits, and the cycles accumulate.
pub(super) fn detach_event_forwarders<R: tauri::Runtime>(
    app_handle: &tauri::AppHandle<R>,
    ids: EventForwarders,
) {
    use tauri::Listener as _;
    app_handle.unlisten(ids.pipeline);
    app_handle.unlisten(ids.generation);
}

// ---------------------------------------------------------------------------
// GET /v1/recordings — newest-first paged list (cursor, by created_at)
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
pub(super) struct ListRecordingsQuery {
    /// Opaque cursor from a previous page's `next_cursor` (omit for page 1).
    #[serde(default)]
    cursor: Option<String>,
    /// Page size, clamped to 1..=100 (default 20).
    #[serde(default)]
    limit: Option<u32>,
}

#[derive(serde::Serialize)]
pub(super) struct ListRecordingsResponse {
    recordings: Vec<medical_db::content_sync::SyncRecording>,
    /// Cursor for the next page; `null` when this is the last page.
    #[serde(skip_serializing_if = "Option::is_none")]
    next_cursor: Option<String>,
    /// DEPRECATED-ish convenience: clients should rely on `next_cursor`,
    /// but `has_more` saves a length check. Always consistent with cursor.
    has_more: bool,
}

/// Cursor payload: `(created_at, id)` of the LAST row of the previous
/// page, base64url(JSON). Composite key prevents the same-timestamp skip:
/// rows sharing `created_at` with the cursor row are ordered by `id`,
/// and the WHERE advances strictly past the pair, never past the timestamp
/// alone.
#[derive(serde::Serialize, serde::Deserialize)]
struct ListCursor {
    /// RFC 3339 `created_at` of the boundary row.
    c: String,
    /// UUID of the boundary row (tiebreak).
    i: String,
}

fn encode_cursor(row: &medical_db::content_sync::SyncRecording) -> String {
    let payload = serde_json::to_string(&ListCursor {
        c: row.created_at.clone(),
        i: row.id.clone(),
    })
    .unwrap_or_default();
    use base64::Engine as _;
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(payload)
}

fn decode_cursor(raw: &str) -> Option<ListCursor> {
    use base64::Engine as _;
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(raw)
        .ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// GET /v1/recordings — newest-first by consultation date (`created_at`
/// DESC), tombstoned rows excluded, composite-cursor paging.
///
/// Ordering AND the cursor predicate both use `julianday`-parsed
/// comparison — `created_at` mixes RFC 3339 (T-format) and legacy SQLite
/// space-format stamps; a plain string ORDER BY disagrees with a parsed
/// cursor predicate on mixed populations and skips/duplicates rows at
/// page boundaries (the bug class `changed_since` fixed for `updated_at`).
/// Unparseable stamps are EXCLUDED (`julianday(created_at) IS NOT
/// NULL`): such rows cannot be hydrated anyway — row_to_recording's
/// parse_db_timestamp fails and load_sync_recordings drops them (the
/// sync pull path's established behavior for corrupt rows) — so serving
/// their id would produce a phantom page slot. Exclusion keeps the list
/// and the sync view consistent: corrupt-stamp rows are invisible to
/// both, visible only in the error log. The cursor's boundary value is
/// always a hydrated row's stamp, so it always parses.
pub(super) async fn list_recordings_handler<R: tauri::Runtime>(
    AxumState(state): AxumState<ApiState<R>>,
    Query(q): Query<ListRecordingsQuery>,
) -> Result<Json<ListRecordingsResponse>, StatusCode> {
    let limit = q.limit.unwrap_or(20).clamp(1, 100);
    let cursor = match q.cursor.as_deref() {
        None => None,
        Some(raw) => match decode_cursor(raw) {
            Some(c) => Some(c),
            None => {
                warn!("mobile: recordings list rejected, malformed cursor");
                return Err(StatusCode::BAD_REQUEST);
            }
        },
    };

    // ONE pooled connection for both the id query and hydration:
    // in-memory test pools are max_size=1, and a second spawn_blocking's
    // db.conn() would block on the pool until the first releases — a
    // self-deadlock surfaced as 500s.
    let (recordings, has_more) = with_conn(
        &state,
        move |_,
              conn|
              -> Result<(Vec<medical_db::content_sync::SyncRecording>, bool), StatusCode> {
            // Fetch limit+1 to detect has_more without a COUNT.
            let fetch = limit as i64 + 1;

            let ids: Vec<String> = match &cursor {
                Some(cur) => {
                    let mut stmt = conn
                        .prepare(
                            "SELECT id FROM recordings
                             WHERE deleted_at IS NULL
                               AND julianday(created_at) IS NOT NULL
                               AND (julianday(created_at), id) < (julianday(?1), ?2)
                             ORDER BY julianday(created_at) DESC, id DESC
                             LIMIT ?3",
                        )
                        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
                    stmt.query_map(rusqlite::params![cur.c, cur.i, fetch], |row| {
                        row.get::<_, String>(0)
                    })
                    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
                    .collect::<rusqlite::Result<Vec<_>>>()
                    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
                }
                None => {
                    let mut stmt = conn
                        .prepare(
                            "SELECT id FROM recordings
                             WHERE deleted_at IS NULL
                               AND julianday(created_at) IS NOT NULL
                             ORDER BY julianday(created_at) DESC, id DESC
                             LIMIT ?1",
                        )
                        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
                    stmt.query_map(rusqlite::params![fetch], |row| row.get::<_, String>(0))
                        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
                        .collect::<rusqlite::Result<Vec<_>>>()
                        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
                }
            };

            let has_more = ids.len() as u32 > limit;
            let page_ids: Vec<String> = ids.into_iter().take(limit as usize).collect();

            // Hydrate through the SAME wire serializer the sync API uses
            // (client's SyncRecording model unchanged) — same connection.
            // The IN (...) query returns rows in index order, NOT the
            // requested order — re-sort by page_ids to preserve the
            // (created_at, id) pagination order.
            let hydrated = super::content_sync::load_sync_recordings(&conn, &page_ids)
                .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
            let by_id: std::collections::HashMap<String, _> =
                hydrated.into_iter().map(|r| (r.id.clone(), r)).collect();
            let recordings = page_ids
                .iter()
                .filter_map(|id| by_id.get(id).cloned())
                .collect();
            Ok((recordings, has_more))
        },
    )
    .await?;
    let next_cursor = if has_more {
        recordings.last().map(encode_cursor)
    } else {
        None
    };

    info!(
        count = recordings.len(),
        has_more, "mobile: recordings list"
    );
    Ok(Json(ListRecordingsResponse {
        recordings,
        next_cursor,
        has_more,
    }))
}

// ---------------------------------------------------------------------------
// POST /v1/recordings — create a recording row
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
pub(super) struct CreateRecordingRequest {
    /// Optional client-minted UUID (the mobile app creates recordings
    /// offline-first). Server-generated when absent.
    id: Option<String>,
    filename: String,
    duration_seconds: Option<f64>,
    patient_name: Option<String>,
}

#[derive(Serialize)]
pub(super) struct CreateRecordingResponse {
    id: String,
    created_at: String,
}

/// Create a recording metadata row (audio arrives separately via the
/// existing `PUT /v1/content/audio/{id}`).
///
/// 201 with the row's id/created_at on success; 400 on validation failure;
/// 409 when a client-supplied id already exists (including soft-deleted
/// rows — a resurrected id would corrupt sync tombstone semantics).
pub(super) async fn create_recording_handler<R: tauri::Runtime>(
    AxumState(state): AxumState<ApiState<R>>,
    Json(req): Json<CreateRecordingRequest>,
) -> Result<(StatusCode, Json<CreateRecordingResponse>), StatusCode> {
    let filename = req.filename.trim().to_string();
    if filename.is_empty() || filename.chars().count() > MAX_FILENAME_CHARS {
        warn!("mobile: create recording rejected, invalid filename length");
        return Err(StatusCode::BAD_REQUEST);
    }
    if let Some(d) = req.duration_seconds
        && !(d.is_finite() && d >= 0.0)
    {
        warn!("mobile: create recording rejected, invalid duration");
        return Err(StatusCode::BAD_REQUEST);
    }
    let id = match req.id.as_deref() {
        None => Uuid::new_v4(),
        Some(s) => Uuid::parse_str(s).map_err(|_| {
            warn!("mobile: create recording rejected, malformed id");
            StatusCode::BAD_REQUEST
        })?,
    };
    let duration_seconds = req.duration_seconds;
    let patient_name = match req.patient_name {
        Some(raw) => {
            let trimmed = raw.trim().to_string();
            if trimmed.chars().count() > MAX_PATIENT_NAME_CHARS {
                warn!("mobile: create recording rejected, patient_name exceeds cap");
                return Err(StatusCode::BAD_REQUEST);
            }
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed)
            }
        }
        None => None,
    };

    let db_check = with_conn(&state, move |db, conn| -> Result<Recording, StatusCode> {
        // Stage02 B1a (MobileReceive): acquire an IMMEDIATE transaction up
        // front so duplicate-id check, row insert, and `mobile_receive`
        // reservation serialize cleanly without deferred-upgrade busy races.
        let tx = medical_db::unchecked_transaction_immediate(&conn)
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        let existing: i64 = tx
            .query_row(
                "SELECT COUNT(*) FROM recordings WHERE id = ?1",
                [&id.to_string()],
                |row| row.get(0),
            )
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        if existing > 0 {
            return Err(StatusCode::CONFLICT);
        }
        let mut rec = Recording::new(filename, std::path::PathBuf::new());
        rec.id = id;
        rec.duration_seconds = duration_seconds;
        rec.patient_name = patient_name;
        RecordingsRepo::insert(&tx, &rec).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        AudioArtifactsRepo::reserve(
            &tx,
            &id,
            AudioObligation::Required,
            AudioPlacement::RequiredHere,
            EvidenceCategory::MobileReceive,
            None,
        )
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        tx.commit().map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        let _ = db; // insert needs only the connection
        Ok(rec)
    })
    .await?;

    // Let other clients (SSE) and this server's own Recordings view know a
    // row landed — same fan-out the audio PUT performs.
    fan_out_recording_changed(&state, &db_check.id.to_string());

    info!(recording_id = %db_check.id, "mobile: recording created");
    Ok((
        StatusCode::CREATED,
        Json(CreateRecordingResponse {
            id: db_check.id.to_string(),
            created_at: db_check.created_at.to_rfc3339(),
        }),
    ))
}

// ---------------------------------------------------------------------------
// GET /v1/jobs/{recording_id} + /events — job status
// ---------------------------------------------------------------------------

/// Current job snapshot as JSON. 404 when no job is known for the recording
/// (never started, or server restarted — durable state is the recording
/// row, not this registry).
pub(super) async fn job_status_handler<R: tauri::Runtime>(
    AxumState(state): AxumState<ApiState<R>>,
    Path(recording_id): Path<String>,
) -> Result<Json<JobSnapshot>, StatusCode> {
    let recording_id = canonical_job_key(recording_id);
    match state.jobs.get(&recording_id) {
        Some(snap) => {
            info!(recording_id = %recording_id, stage = %snap.stage, "mobile: job status");
            Ok(Json(snap))
        }
        None => Err(StatusCode::NOT_FOUND),
    }
}

fn canonical_job_key(raw: String) -> String {
    Uuid::parse_str(&raw)
        .map(|id| id.to_string())
        .unwrap_or(raw)
}

/// SSE stream of job-stage changes for one recording.
///
/// Payloads are IDs + stage labels + timestamps ONLY — no error text, no
/// content (module PHI discipline). The initial event carries the current
/// snapshot (or `unknown` when nothing is known yet) so a freshly connected
/// client doesn't wait a round-trip for state.
pub(super) async fn job_events_handler<R: tauri::Runtime>(
    AxumState(state): AxumState<ApiState<R>>,
    axum::Extension(super::AuthenticatedClient(client_id)): axum::Extension<
        super::AuthenticatedClient,
    >,
    Path(recording_id): Path<String>,
) -> Result<Sse<impl Stream<Item = Result<Event, Infallible>>>, StatusCode> {
    let recording_id = canonical_job_key(recording_id);
    let mut revoked_rx = state.tokens.subscribe_revocations();
    if !state.tokens.is_client_active(client_id) {
        return Err(StatusCode::UNAUTHORIZED);
    }
    let tokens = Arc::clone(&state.tokens);
    let mut rx = state.jobs.subscribe();
    let jobs = Arc::clone(&state.jobs);
    let rid = recording_id.clone();

    let stream = async_stream::stream! {
        let mut last_emitted: Option<(String, String)> = None;
        match jobs.get(&rid) {
            Some(snap) => {
                last_emitted = Some((snap.stage.clone(), snap.updated_at.clone()));
                yield Ok(job_event(&snap));
            }
            None => yield Ok(Event::default().data(
                serde_json::json!({ "recording_id": rid, "stage": "unknown" }).to_string(),
            )),
        }
        loop {
            tokio::select! {
                biased;
                rev = revoked_rx.recv() => match rev {
                    Ok(revoked_id) if revoked_id == client_id => break,
                    Ok(_) => continue,
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                        if !tokens.is_client_active(client_id) {
                            break;
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                },
                item = rx.recv() => match item {
                    Ok(id) if id == rid => {
                        if let Some(snap) = jobs.get(&rid) {
                            let key = (snap.stage.clone(), snap.updated_at.clone());
                            if last_emitted.as_ref() != Some(&key) {
                                last_emitted = Some(key);
                                yield Ok(job_event(&snap));
                            }
                        }
                    }
                    Ok(_) => continue,
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                        // Broadcast channel overflowed; re-read the current snapshot
                        // so terminal `completed`/`failed` states for this recording
                        // are never dropped. Dedup by `(stage, updated_at)` so lag
                        // caused by other recordings doesn't emit duplicates.
                        if let Some(snap) = jobs.get(&rid) {
                            let key = (snap.stage.clone(), snap.updated_at.clone());
                            if last_emitted.as_ref() != Some(&key) {
                                last_emitted = Some(key);
                                yield Ok(job_event(&snap));
                            }
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
        }
    };
    Ok(Sse::new(stream).keep_alive(KeepAlive::default()))
}

/// SSE event payload — recording_id, stage, updated_at only. No error field.
fn job_event(snap: &JobSnapshot) -> Event {
    Event::default().data(
        serde_json::json!({
            "recording_id": snap.recording_id,
            "stage": snap.stage,
            "updated_at": snap.updated_at,
        })
        .to_string(),
    )
}

// ---------------------------------------------------------------------------
// GET/PUT /v1/recordings/{id}/documents/{doc_type}
// ---------------------------------------------------------------------------

#[derive(Serialize)]
pub(super) struct DocumentResponse {
    doc_type: String,
    content: Option<String>,
    updated_at: Option<String>,
}

#[derive(Deserialize)]
pub(super) struct DocumentPutRequest {
    content: String,
}

/// Fetch one document field. 404 for unknown recordings; `content` is null
/// when the document has not been generated yet.
pub(super) async fn document_get_handler<R: tauri::Runtime>(
    AxumState(state): AxumState<ApiState<R>>,
    Path((recording_id, doc_type)): Path<(String, String)>,
) -> Result<Json<DocumentResponse>, StatusCode> {
    let doc = parse_doc_type(&doc_type).ok_or(StatusCode::BAD_REQUEST)?;
    let uuid = Uuid::parse_str(&recording_id).map_err(|_| StatusCode::BAD_REQUEST)?;

    let out = with_conn(
        &state,
        move |_, conn| -> Result<DocumentResponse, StatusCode> {
            let rec = get_active_recording(&conn, &uuid, "mobile: document get")?;
            let content = document_content(&rec, doc).map(|s| s.to_string());
            // Field revision when one exists (per-field LWW stamp), else the
            // row stamp — same precedence the sync wire builder uses.
            let updated_at = medical_db::ContentSyncRepo::revisions_for(&conn, &uuid)
                .ok()
                .and_then(|revs| {
                    revs.iter()
                        .find(|r| r.field == doc.field_name())
                        .map(|r| r.updated_at.clone())
                })
                .or_else(|| rec.updated_at.map(|dt| dt.to_rfc3339()));
            Ok(DocumentResponse {
                doc_type: doc.as_str().to_string(),
                content,
                updated_at,
            })
        },
    )
    .await?;

    info!(recording_id = %recording_id, doc_type = doc.as_str(), "mobile: document get");
    Ok(Json(out))
}

/// Save an edited document.
///
/// Column-backed doc types reuse `save_recording_field_inner` — the exact
/// desktop editor path (whitelist, caps, targeted column update, `updated_at`
/// bump, per-field sync revision, training-corpus hook) so mobile edits and
/// desktop edits converge under the same LWW semantics. Synopsis (metadata-
/// backed) persists via a producer patch on `metadata.synopsis` plus a
/// `metadata` field revision.
pub(super) async fn document_put_handler<R: tauri::Runtime>(
    AxumState(state): AxumState<ApiState<R>>,
    Path((recording_id, doc_type)): Path<(String, String)>,
    Json(req): Json<DocumentPutRequest>,
) -> Result<StatusCode, StatusCode> {
    let doc = parse_doc_type(&doc_type).ok_or(StatusCode::BAD_REQUEST)?;
    let uuid = Uuid::parse_str(&recording_id).map_err(|_| StatusCode::BAD_REQUEST)?;
    if !req.content.is_empty() && req.content.chars().count() > max_doc_chars(doc) {
        warn!("mobile: document put rejected, over cap");
        return Err(StatusCode::PAYLOAD_TOO_LARGE);
    }

    let field = doc.field_name().to_string();
    let value = req.content;
    let rid = recording_id.clone();
    let incarnation = with_conn(&state, move |_, conn| {
        require_active_recording(&conn, &uuid, "mobile: document put identity")?;
        medical_db::content_identity::ContentIdentityRepo::snapshot(&conn, &uuid)
            .map(|snapshot| snapshot.incarnation)
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
    })
    .await?;
    let content_field = if doc == DocType::Synopsis {
        medical_db::content_identity::ContentField::Synopsis
    } else {
        medical_db::content_identity::ContentField::from_str_exact(&field)
            .ok_or(StatusCode::INTERNAL_SERVER_ERROR)?
    };
    // An authenticated mobile PUT is still an unconditional user edit, not an
    // E1 replay receipt or an E2 generated result. It must nevertheless join
    // the SAME field admission as editor commits and producer publication.
    #[cfg(feature = "synthetic-native")]
    rust_medical_assistant_lib::synthetic_native::mobile::handler_entered(uuid);
    let admission = state
        .edit_coordinator
        .acquire_producer_admission(uuid, incarnation, content_field)
        .await;
    with_conn(&state, move |db, conn| -> Result<(), StatusCode> {
        // The blocking writer owns the guard. Dropping a disconnected HTTP
        // future must not release admission while its SQL transaction runs.
        let _admission = admission;
        require_active_recording(&conn, &uuid, "mobile: document put")?;
        let current = medical_db::content_identity::ContentIdentityRepo::snapshot(&conn, &uuid)
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        if current.incarnation != incarnation { return Err(StatusCode::CONFLICT); }
        let result = if doc == DocType::Synopsis {
            persist_synopsis(&db, &conn, &rid, &value)
        } else {
            let capture = match medical_db::settings::SettingsRepo::load_config(&conn) {
                Ok(cfg) => cfg.capture_for_training,
                Err(e) => {
                    // Fail CLOSED (no training capture) — the safe default —
                    // but visibly: a transient load failure silently flipping
                    // the preference was invisible before (2026-09-07 item f).
                    tracing::warn!(error = %e, "mobile document put: config load failed; training capture disabled for this edit");
                    false
                }
            };
            crate::commands::recordings_edit::save_recording_field_inner(
                db, &conn, &rid, &field, &value, capture,
            )
        };
        result.map_err(|e| match e {
            AppError::Database { .. } => StatusCode::NOT_FOUND,
            _ => StatusCode::INTERNAL_SERVER_ERROR,
        })
    })
    .await?;

    // Same fan-out the sync push performs: other clients + this server's
    // own Recordings/Editor views.
    fan_out_recording_changed(&state, &recording_id);

    info!(recording_id = %recording_id, doc_type = doc.as_str(), "mobile: document put");
    Ok(StatusCode::NO_CONTENT)
}

/// Persist a synopsis edit: merge `metadata.synopsis` into the row's CURRENT
/// metadata (producer patch — one-level merge preserves sibling keys like
/// generation_stats), then stamp a `metadata` field revision for sync.
fn persist_synopsis(
    db: &Arc<medical_db::Database>,
    conn: &medical_db::Connection,
    recording_id: &str,
    value: &str,
) -> Result<(), AppError> {
    let uuid = Uuid::parse_str(recording_id)
        .map_err(|e| AppError::Other(format!("invalid recording id: {e}")))?;
    let patch = if value.is_empty() {
        serde_json::Value::Null
    } else {
        serde_json::Value::String(value.to_string())
    };
    RecordingsRepo::persist_producer_update(
        conn,
        &uuid,
        &medical_db::recordings::ProducerPersist {
            metadata_patch: vec![("synopsis".to_string(), patch)],
            ..Default::default()
        },
    )
    .map_err(AppError::from)?;
    let now = Utc::now().to_rfc3339();
    // Best-effort like the desktop editor's stamp, but visible: a dropped
    // revision here costs this edit its LWW sync priority with no other
    // signal (tracked 2026-09-07 review item f). Ids/field only — no PHI.
    if let Err(e) =
        medical_db::ContentSyncRepo::upsert_revision(conn, &uuid, "metadata", &now, None)
    {
        tracing::warn!(error = %e, "mobile synopsis edit saved without a metadata revision stamp");
    }
    let _ = db; // reserved for symmetry with save_recording_field_inner
    Ok(())
}

// ---------------------------------------------------------------------------
// GET /v1/recordings/{id}/export — PDF/DOCX bytes
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
pub(super) struct ExportQuery {
    format: String,
    doc_type: String,
}

/// Stream an exported document. `format` ∈ {pdf, docx}; `doc_type` ∈ the
/// five doc types (synopsis + peer_discussion use the net-new exporters).
/// 404 when the recording (or the requested document content) is absent —
/// checked before dispatch so the exporters' internal missing-content
/// errors can't surface as 500s.
pub(super) async fn export_handler<R: tauri::Runtime>(
    AxumState(state): AxumState<ApiState<R>>,
    Path(recording_id): Path<String>,
    Query(q): Query<ExportQuery>,
) -> Result<Response, StatusCode> {
    let doc = parse_doc_type(&q.doc_type).ok_or(StatusCode::BAD_REQUEST)?;
    let pdf = match q.format.as_str() {
        "pdf" => true,
        "docx" => false,
        _ => return Err(StatusCode::BAD_REQUEST),
    };
    let uuid = Uuid::parse_str(&recording_id).map_err(|_| StatusCode::BAD_REQUEST)?;

    let bytes = with_conn(&state, move |_, conn| -> Result<Vec<u8>, StatusCode> {
        let rec = get_active_recording(&conn, &uuid, "mobile: export")?;
        if document_content(&rec, doc).is_none() {
            return Err(StatusCode::NOT_FOUND);
        }
        let res = match (pdf, doc) {
            (true, DocType::Soap) => medical_export::pdf::PdfExporter::export_soap(&rec),
            (true, DocType::Referral) => medical_export::pdf::PdfExporter::export_referral(&rec),
            (true, DocType::Letter) => medical_export::pdf::PdfExporter::export_letter(&rec),
            (true, DocType::Synopsis) => medical_export::pdf::PdfExporter::export_synopsis(&rec),
            (true, DocType::PeerDiscussion) => {
                medical_export::pdf::PdfExporter::export_peer_discussion(&rec)
            }
            (false, DocType::Soap) => medical_export::docx::DocxExporter::export_soap(&rec),
            (false, DocType::Referral) => medical_export::docx::DocxExporter::export_referral(&rec),
            (false, DocType::Letter) => medical_export::docx::DocxExporter::export_letter(&rec),
            (false, DocType::Synopsis) => medical_export::docx::DocxExporter::export_synopsis(&rec),
            (false, DocType::PeerDiscussion) => {
                medical_export::docx::DocxExporter::export_peer_discussion(&rec)
            }
        };
        res.map_err(|e| {
            warn!(error = %e, "mobile: export render failed");
            StatusCode::INTERNAL_SERVER_ERROR
        })
    })
    .await?;

    let byte_count = bytes.len();
    let ext = if pdf { "pdf" } else { "docx" };
    let short_id: String = recording_id.chars().take(8).collect();
    let mut resp = bytes.into_response();
    let headers = resp.headers_mut();
    headers.insert(
        axum::http::header::CONTENT_TYPE,
        axum::http::HeaderValue::from_static(if pdf {
            "application/pdf"
        } else {
            "application/vnd.openxmlformats-officedocument.wordprocessingml.document"
        }),
    );
    let disposition = format!("attachment; filename=\"{}-{short_id}.{ext}\"", doc.as_str());
    if let Ok(v) = axum::http::HeaderValue::from_str(&disposition) {
        headers.insert(axum::http::header::CONTENT_DISPOSITION, v);
    }
    info!(recording_id = %recording_id, doc_type = doc.as_str(), format = ext, byte_count, "mobile: export");
    Ok(resp)
}

// ---------------------------------------------------------------------------
// POST /v1/devices/self — self-revocation
// ---------------------------------------------------------------------------

/// Revoke the calling device's own token.
///
/// `POST /pair/revoke/:id` on :11436 is loopback-gated (desktop-admin only);
/// a lost phone cannot reach loopback. This endpoint lets ANY authenticated
/// client revoke exactly itself — the bearer token identifies the row, no
/// id is trusted from the request. 204 on success; the token 401s on every
/// subsequent request.
pub(super) async fn devices_self_revoke_handler<R: tauri::Runtime>(
    AxumState(state): AxumState<ApiState<R>>,
    Extension(AuthenticatedClient(client_id)): Extension<AuthenticatedClient>,
) -> Result<StatusCode, StatusCode> {
    let tokens = Arc::clone(&state.tokens);
    tokio::task::spawn_blocking(move || tokens.revoke(client_id))
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
        .map_err(|e| {
            warn!(error = %e, "mobile: self-revoke failed");
            StatusCode::INTERNAL_SERVER_ERROR
        })?;
    info!(client_id, "mobile: device self-revoked");
    Ok(StatusCode::NO_CONTENT)
}

// ---------------------------------------------------------------------------
// POST /v1/recordings/{id}/generate/{doc_type} — Wry-only route
// ---------------------------------------------------------------------------

#[derive(Deserialize, Default)]
pub(super) struct GenerateRequest {
    #[serde(default)]
    pub(super) context: Option<String>,
    #[serde(default)]
    pub(super) template: Option<String>,
    #[serde(default)]
    pub(super) patient_context: Option<PatientContext>,
    #[serde(default)]
    pub(super) recipient_type: Option<String>,
    #[serde(default)]
    pub(super) urgency: Option<String>,
    #[serde(default)]
    pub(super) letter_type: Option<String>,
    #[serde(default)]
    pub(super) audience_id: Option<Uuid>,
    #[serde(default)]
    pub(super) physician_name: Option<String>,
    #[serde(default)]
    pub(super) specialty: Option<String>,
    #[serde(default)]
    pub(super) reason: Option<String>,
}

/// Runtime-independent validation for a generate request: doc-type parse,
/// peer-discussion required fields, recording existence/visibility, and
/// (for soap) audio presence. Returns the parsed doc type.
///
/// Factored out of the Wry-typed handler so the checks are testable on
/// MockRuntime (the route itself is Wry-only; see `generate_validation_tests`
/// in route_tests.rs).
pub(super) async fn validate_generate_request<R: tauri::Runtime>(
    state: &ApiState<R>,
    recording_id: &str,
    doc_type: &str,
    req: &GenerateRequest,
) -> Result<DocType, StatusCode> {
    let doc = parse_doc_type(doc_type).ok_or(StatusCode::BAD_REQUEST)?;
    if req
        .context
        .as_deref()
        .is_some_and(|s| s.chars().count() > MAX_GENERATE_CONTEXT_CHARS)
    {
        warn!("mobile: generate rejected, context exceeds cap");
        return Err(StatusCode::BAD_REQUEST);
    }
    if let Some(pc) = &req.patient_context {
        let bytes = serde_json::to_vec(pc).map_err(|_| StatusCode::BAD_REQUEST)?;
        if bytes.len() > MAX_GENERATE_PATIENT_CONTEXT_BYTES {
            warn!("mobile: generate rejected, patient_context exceeds cap");
            return Err(StatusCode::BAD_REQUEST);
        }
    }
    for (name, field) in [
        ("physician_name", &req.physician_name),
        ("specialty", &req.specialty),
        ("reason", &req.reason),
        ("template", &req.template),
        ("recipient_type", &req.recipient_type),
        ("urgency", &req.urgency),
        ("letter_type", &req.letter_type),
    ] {
        if field
            .as_deref()
            .is_some_and(|s| s.chars().count() > MAX_GENERATE_SHORT_FIELD_CHARS)
        {
            warn!(
                field = name,
                "mobile: generate rejected, short field exceeds cap"
            );
            return Err(StatusCode::BAD_REQUEST);
        }
    }
    if doc == DocType::PeerDiscussion {
        let filled =
            |v: &Option<String>| v.as_deref().map(str::trim).is_some_and(|s| !s.is_empty());
        if !(filled(&req.physician_name) && filled(&req.specialty) && filled(&req.reason)) {
            warn!("mobile: peer_discussion generate rejected, missing required fields");
            return Err(StatusCode::BAD_REQUEST);
        }
    }
    let uuid = Uuid::parse_str(recording_id).map_err(|_| StatusCode::BAD_REQUEST)?;
    with_conn(state, move |_, conn| -> Result<(), StatusCode> {
        require_active_recording(&conn, &uuid, "mobile: generate validation")?;
        if doc == DocType::Soap {
            // process_recording transcribes first — without audio it can
            // only fail. Reject with 409 before queueing. Use get_by_id_active
            // so trashed rows cannot slip in between require_active_recording
            // and the row read (#6-LOW-11).
            let rec = RecordingsRepo::get_by_id_active(&conn, &uuid).map_err(|e| match e {
                medical_db::DbError::NotFound(_) => StatusCode::NOT_FOUND,
                _ => StatusCode::INTERNAL_SERVER_ERROR,
            })?;
            if rec.audio_path.as_os_str().is_empty() || !rec.audio_path.exists() {
                warn!("mobile: soap generate rejected, no audio uploaded (409)");
                return Err(StatusCode::CONFLICT);
            }
        }
        Ok(())
    })
    .await?;
    Ok(doc)
}

pub(super) type GenerateDispatchFuture = std::pin::Pin<
    Box<dyn std::future::Future<Output = medical_core::error::AppResult<String>> + Send>,
>;

pub(super) type GenerateDispatchFn<R> = Arc<
    dyn Fn(tauri::AppHandle<R>, String, DocType, GenerateRequest) -> GenerateDispatchFuture
        + Send
        + Sync,
>;

struct GenerateRouteState<R: tauri::Runtime> {
    api: ApiState<R>,
    dispatch: GenerateDispatchFn<R>,
    require_app_state: bool,
}

impl<R: tauri::Runtime> Clone for GenerateRouteState<R> {
    fn clone(&self) -> Self {
        Self {
            api: self.api.clone(),
            dispatch: Arc::clone(&self.dispatch),
            require_app_state: self.require_app_state,
        }
    }
}

/// Register the generate route with an injectable generation-command dispatcher
/// (generic over `tauri::Runtime`) so `MockRuntime` route tests can mount the
/// exact production `/v1/recordings/{id}/generate/{doc_type}` route + middleware
/// stack while faking only the `Wry`-bound command dispatch closure.
#[cfg(test)]
pub(super) fn generate_route_with_dispatch<R: tauri::Runtime>(
    state: ApiState<R>,
    dispatch: GenerateDispatchFn<R>,
) -> axum::Router {
    generate_route_inner(state, dispatch, false)
}

fn generate_route_inner<R: tauri::Runtime>(
    state: ApiState<R>,
    dispatch: GenerateDispatchFn<R>,
    require_app_state: bool,
) -> axum::Router {
    axum::Router::new()
        .route(
            "/v1/recordings/{id}/generate/{doc_type}",
            axum::routing::post(generate_handler::<R>),
        )
        .with_state(GenerateRouteState {
            api: state,
            dispatch,
            require_app_state,
        })
}

/// Register the production generate route on the concrete (`Wry`) runtime.
pub(super) fn generate_route(state: ApiState<tauri::Wry>) -> axum::Router {
    let dispatch: GenerateDispatchFn<tauri::Wry> = Arc::new(|app, rid, doc, req| {
        Box::pin(async move {
            use tauri::Manager as _;
            let st = app.state::<crate::state::AppState>();
            match doc {
                DocType::Soap => crate::commands::pipeline::process_recording(
                    app.clone(),
                    st,
                    rid,
                    req.context,
                    req.template,
                    req.patient_context,
                )
                .await
                .map(|r| r.outcome),
                DocType::Referral => crate::commands::generation::referral::generate_referral(
                    app.clone(),
                    st,
                    rid,
                    req.recipient_type,
                    req.urgency,
                    req.context,
                    req.patient_context,
                )
                .await
                .map(|r| r.outcome),
                DocType::Letter => crate::commands::generation::letter::generate_letter(
                    app.clone(),
                    st,
                    rid,
                    req.letter_type,
                    req.audience_id,
                    req.context,
                    req.patient_context,
                )
                .await
                .map(|r| r.outcome),
                DocType::Synopsis => {
                    crate::commands::generation::synopsis::generate_synopsis(app.clone(), st, rid)
                        .await
                        .map(|r| r.outcome)
                }
                DocType::PeerDiscussion => {
                    let physician = req.physician_name.unwrap_or_default();
                    let specialty = req.specialty.unwrap_or_default();
                    let reason = req.reason.unwrap_or_default();
                    crate::commands::generation::peer_discussion::generate_peer_discussion(
                        app.clone(),
                        st,
                        rid,
                        physician,
                        specialty,
                        reason,
                        req.context,
                        req.patient_context,
                    )
                    .await
                    .map(|r| r.outcome)
                }
            }
        })
    });
    generate_route_inner(state, dispatch, true)
}

/// Queue a generation. 202 immediately; progress via `/v1/jobs`.
///
/// soap runs the full transcribe→SOAP pipeline (`process_recording`); the
/// other four call their generation commands directly. All of them report
/// through the same event-driven job registry.
async fn generate_handler<R: tauri::Runtime>(
    AxumState(route_state): AxumState<GenerateRouteState<R>>,
    Path((recording_id, doc_type)): Path<(String, String)>,
    Json(req): Json<GenerateRequest>,
) -> Result<StatusCode, StatusCode> {
    use tauri::Manager as _;

    let state = &route_state.api;
    // UUID aliases identify the same row and must share a dispatch claim.
    let recording_id = Uuid::parse_str(&recording_id)
        .map_err(|_| StatusCode::BAD_REQUEST)?
        .to_string();
    let doc = validate_generate_request(state, &recording_id, &doc_type, &req).await?;

    // AppState is managed whenever the sharing lifecycle (which owns this
    // API) could have started it; guard anyway so a misordered startup
    // degrades to 503 instead of panicking inside `state()`.
    if route_state.require_app_state
        && state
            .app_handle
            .try_state::<crate::state::AppState>()
            .is_none()
    {
        warn!("mobile: generate rejected, AppState not managed (503)");
        return Err(StatusCode::SERVICE_UNAVAILABLE);
    }

    let Some(seq) = state.jobs.try_claim_queued(&recording_id) else {
        warn!(
            recording_id = %recording_id,
            doc_type = doc.as_str(),
            "mobile: generate rejected, job already in flight (409)"
        );
        return Err(StatusCode::CONFLICT);
    };
    let app = state.app_handle.clone();
    let jobs = Arc::clone(&state.jobs);
    let dispatch = Arc::clone(&route_state.dispatch);
    let rid = recording_id.clone();
    let claim = GenerationClaim {
        jobs,
        recording_id: rid.clone(),
        seq: Some(seq),
    };

    tokio::spawn(async move {
        let result = dispatch(app, rid.clone(), doc, req).await;
        // Keep terminal command events and settle failures after partial
        // progress. The claim remains held until dispatch actually returns.
        match result {
            Ok(outcome) => {
                let stage = match outcome.as_str() {
                    "applied" => crate::job_stages::COMPLETED,
                    "draft_retained" => crate::job_stages::DRAFT_RETAINED,
                    _ => crate::job_stages::PRESERVATION_FAILED,
                };
                claim.finish(stage, None)
            }
            Err(medical_core::error::AppError::Cancelled) => {
                claim.finish(crate::commands::generation::STATUS_CANCELLED, None)
            }
            Err(e) => claim.finish(
                crate::job_stages::FAILED,
                sanitize_job_error(Some(crate::commands::pipeline::sanitize_progress_error(&e))),
            ),
        }
    });

    info!(recording_id = %recording_id, doc_type = doc.as_str(), "mobile: generation queued");
    Ok(StatusCode::ACCEPTED)
}

#[cfg(test)]
mod cancel_tests {
    use super::*;

    #[test]
    fn map_generation_event_maps_cancelled_distinct_from_failed() {
        let wire = crate::commands::generation::GenerationProgress {
            doc_type: "soap".into(),
            status: crate::commands::generation::STATUS_CANCELLED.into(),
            recording_id: "rec-1".into(),
            progress: None,
        };
        assert_eq!(
            map_generation_event(&wire),
            Some(("cancelled".to_string(), None)),
            "cancelled generation-progress must map to stage 'cancelled', not 'failed'"
        );
        assert!(
            stage_is_terminal(crate::commands::generation::STATUS_CANCELLED),
            "'cancelled' must be terminal so JobRegistry prunes stale cancelled jobs"
        );

        let mut jobs = HashMap::new();
        let stale_ts = (Utc::now() - chrono::Duration::hours(25)).to_rfc3339();
        jobs.insert(
            "rec-1".to_string(),
            (
                1,
                JobSnapshot {
                    recording_id: "rec-1".to_string(),
                    stage: crate::commands::generation::STATUS_CANCELLED.to_string(),
                    error: None,
                    updated_at: stale_ts,
                },
            ),
        );
        assert_eq!(
            prune_terminal(&mut jobs, chrono::Duration::hours(24)),
            1,
            "stale cancelled job must be evicted by prune_terminal"
        );
    }

    #[test]
    fn abandoned_generation_claim_finishes_and_releases_the_recording() {
        let jobs = Arc::new(JobRegistry::new());
        let id = Uuid::new_v4().to_string();
        let seq = jobs.try_claim_queued(&id).unwrap();
        let claim = GenerationClaim {
            jobs: Arc::clone(&jobs),
            recording_id: id.clone(),
            seq: Some(seq),
        };
        jobs.mark(&id, crate::job_stages::GENERATING_SOAP, None);
        drop(claim);
        assert_eq!(jobs.get(&id).unwrap().stage, crate::job_stages::FAILED);
        assert!(jobs.try_claim_queued(&id).is_some());
    }

    /// #9.7 / IPC-7: unstructured error text never enters the mobile registry,
    /// including messages with no recognizable path or structured PHI marker.
    #[test]
    fn sanitize_job_error_scrubs_paths_sql_and_phi() {
        assert_eq!(sanitize_job_error(None), None);
        assert_eq!(sanitize_job_error(Some("   ".into())), None);
        assert_eq!(
            sanitize_job_error(Some("PHI-ADJACENT diagnostic".into())),
            Some("Processing failed on the host device.".into())
        );
        let path_err = sanitize_job_error(Some(
            "Failed to open /Users/alice/Patient_Jane_Doe.wav".into(),
        ))
        .unwrap();
        assert!(!path_err.contains("Jane_Doe") && !path_err.contains("/Users/"));

        let sql_err = sanitize_job_error(Some(
            "SQLITE_BUSY: SELECT transcript FROM recordings".into(),
        ))
        .unwrap();
        assert!(!sql_err.contains("SQLITE_BUSY") && !sql_err.contains("SELECT"));

        let ssn_err = sanitize_job_error(Some("Error for SSN: 123-45-6789".into())).unwrap();
        assert!(!ssn_err.contains("123-45-6789"));
    }
}
