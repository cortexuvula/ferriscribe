//! Edit coordinator (Stage15 E1b, selected-e1-runtime-contract §4,
//! selected-edit-contract §3, DB-safety plan 2026-11-05 DB-04).
//!
//! Replaces the unsafe single-slot `pending_edit` model FOR THE NEW
//! protocol (the legacy slot and its flush keep their exact semantics
//! until the Stage16 frontend migration — nothing here claims the old
//! callers are protected yet).
//!
//! What this module owns:
//!
//! - **Sessions** — backend-issued UUIDs bound SERVER-SIDE to the
//!   coordinator's app epoch (fresh per process, memory-only) and to
//!   the actual webview identity taken from the injected Tauri context,
//!   never a caller-controlled owner label. Retired/old-epoch/spoofed
//!   webview requests refuse BEFORE any DB mutation.
//! - **The operation registry** — keyed immutable entries for every
//!   `(session, recording, incarnation, field, sequence, operationId)`,
//!   retaining pending values, in-flight worker handles, exact terminal
//!   outcomes and per-target sequence highwaters. Entries are never
//!   evicted during the epoch; a flush snapshots work instead of taking
//!   the only copy; no `.take()` of the sole copy across an await.
//! - **Admission ordering** — per-target
//!   `(recording, incarnation, field)` admission serializes DB saves so
//!   backend registration order — not worker arrival order — decides
//!   what commits. A newer registered sequence fences any older NOT YET
//!   committed operation in the same session+target; an acknowledged
//!   older operation can never clear or resurrect newer work.
//! - **Cancellation-safe ownership** — every save runs in a backend-
//!   owned task; the awaiting IPC caller may disappear without aborting
//!   the durable worker or discarding retry state. Post-commit/pre-ack
//!   cancellation reconciles via the DURABLE RECEIPT (exact replay),
//!   never a duplicate semantic apply.
//! - **Flush** — an explicit finite report of committed/replayed,
//!   pending, failed/conflicting and uncertain operations with handles
//!   retained. (Callable core only; terminal exit wiring is Stage16.)
//!
//! Lock discipline (selected-edit-contract §1): the registry mutex is a
//! bounded in-memory critical section — it is NEVER held across a DB,
//! UI, network or worker await. Ordering is per-target admission →
//! (field-only saves need no artifact guard) → short DB transaction;
//! the registry is never acquired from inside a DB/artifact lock.
//! Distinct fields/recordings stay independently live; there is no
//! global IO serialization across unrelated targets.

use std::collections::{HashMap, HashSet};

#[path = "edit_frontier.rs"]
mod frontier;
pub use frontier::{FrontierPhase, IdentityRead};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex as StdMutex};

use medical_core::error::AppError;
use medical_db::content_edit::{
    ContentEditError, EditOperation, EditReceipt, EditReceiptRepo, ReceiptOutcome, StoredReceipt,
    parse_canonical_decimal,
};
use medical_db::content_identity::{ContentField, ContentIdentityRepo, FieldMutationIdentity};
use medical_db::generated_drafts::{ConflictReason, GeneratedDraftsRepo, NewGeneratedDraft};
#[cfg(test)]
use tokio::sync::oneshot;
use tokio::sync::{Mutex as AsyncMutex, watch};
use uuid::Uuid;
use zeroize::Zeroize;

use crate::commands::recordings_edit::{
    max_chars_for_field, persist_edited_field_in_tx, persist_synopsis_in_tx,
};

/// The trusted command context, extracted at the Tauri command boundary
/// from the ACTUAL injected webview identity (`Webview::label()`). The
/// coordinator binds every session to the context that began it; a
/// different webview presenting a session id is refused. Tests build an
/// explicit synthetic context — that is a test core seam, not native
/// IPC, and the tests do not pretend otherwise.
#[derive(Debug, Clone)]
pub struct TrustedContext {
    pub webview_label: String,
}

/// Bounded test/boundary hooks at the three protocol boundaries named
/// by the contract: target admission, pre-transaction and
/// post-commit/pre-ack. Production leaves this empty; tests install
/// deterministic gates (no sleeps are used as race proof).
pub type HookFuture = Pin<Box<dyn Future<Output = ()> + Send>>;
pub type HookFn = Arc<dyn Fn(HookPoint, Uuid) -> HookFuture + Send + Sync>;

/// Persistence-layer clock source (Stage15 closure E15-3 seam,
/// FERRISCRIBE-STAGE15-CLOSE-20261112): returns the RFC 3339 stamp the
/// editor primitive writes into `updated_at` and the per-field LWW
/// revision row. Default production is the LIVE wall clock; the test or
/// compile-time `synthetic-native`-only
/// constructor below can inject a fixed clock so the fixed-clock ABA
/// oracle can freeze the persistence layer exactly (equal LWW stamps
/// with advancing generations). The delegate is per-coordinator and
/// IMMUTABLE for the instance's lifetime — no global mutable clock, no
/// override window, nothing that could leak across coordinators, tests,
/// async migrations or recordings; every default production construction is
/// provably on the live clock.
pub type ClockFn = Arc<dyn Fn() -> String + Send + Sync>;

/// The production clock: live `Utc::now`, RFC 3339, same shape the
/// persist arms previously computed inline.
fn live_clock() -> ClockFn {
    Arc::new(|| chrono::Utc::now().to_rfc3339())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HookPoint {
    /// Acquired the per-target admission lock, before the authoritative
    /// re-authentication/fence pass.
    Admission,
    /// Session/epoch re-authenticated (initial pass), before the DB
    /// transaction opens. Fires BEFORE the per-target admission is
    /// acquired (R3 P-2): a save parked here holds nothing, so newer
    /// registrations complete; the authoritative fence re-check under
    /// the admission then fences an older not-yet-committed save.
    PreTransaction,
    /// Transaction committed, before the outcome lands in the registry
    /// (the exact post-commit/pre-ack cancellation window).
    PostCommitPreAck,
}

/// Typed coordinator refusals. Every refusal names its reason; none of
/// them is an ordinary success. (`Display` is implemented by hand —
/// this crate deliberately does not take a `thiserror` dependency.)
#[derive(Debug)]
pub enum CoordinatorError {
    UnknownSession(Uuid),
    SessionRetired(Uuid),
    OldEpoch { op: Uuid, live: Uuid },
    SpoofedWebview { webview: String, session: Uuid },
    UnknownOperation(Uuid),
    SequenceCollision { sequence: i64 },
    DuplicateMismatch(Uuid),
    MalformedEnvelope(String),
    Database(String),
    RetireRefused(Uuid),
}
impl std::fmt::Display for CoordinatorError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UnknownSession(id) => write!(f, "session {id} is unknown in this app epoch"),
            Self::SessionRetired(id) => write!(f, "session {id} is retired"),
            Self::OldEpoch { op, live } => write!(
                f,
                "operation carries app epoch {op} but this process is {live}; refusing before any DB mutation"
            ),
            Self::SpoofedWebview { webview, session } => write!(
                f,
                "webview {webview:?} is not the webview that began session {session}"
            ),
            Self::UnknownOperation(id) => {
                write!(f, "operation {id} is unknown or belongs to another session")
            }
            Self::SequenceCollision { sequence } => write!(
                f,
                "sequence {sequence} for this target is already registered to another operation"
            ),
            Self::DuplicateMismatch(id) => write!(
                f,
                "operation {id} was registered with a different envelope or value; refusing the mismatch"
            ),
            Self::MalformedEnvelope(reason) => write!(f, "malformed operation envelope: {reason}"),
            Self::Database(reason) => write!(f, "database error: {reason}"),
            Self::RetireRefused(id) => write!(
                f,
                "session {id} still has unresolved work (pending/in-flight/failed/conflicting operations)"
            ),
        }
    }
}

impl std::error::Error for CoordinatorError {}

impl From<CoordinatorError> for AppError {
    fn from(e: CoordinatorError) -> Self {
        AppError::Other(e.to_string())
    }
}

/// The wire-shaped registration request as it crosses the IPC boundary
/// (camelCase on the wire; the command layer maps). Decimal fields are
/// STRINGS — checked here, never normalized.
#[derive(Debug, Clone)]
pub struct RegisterRequest {
    pub operation_id: Uuid,
    pub app_epoch: Uuid,
    pub session_id: Uuid,
    pub recording_id: Uuid,
    pub incarnation: Uuid,
    pub field: ContentField,
    pub sequence: String,
    pub expected_generation: String,
    pub value: String,
}

impl RegisterRequest {
    /// Validate + collapse into the typed immutable operation. Refuses
    /// unknown field, malformed/overflowing decimal strings, sequence
    /// below 1, negative expected generation — every one BEFORE any
    /// registry or DB mutation.
    pub fn into_operation(self) -> Result<(EditOperation, String), CoordinatorError> {
        let field_ok = ContentField::ALL.contains(&self.field);
        if !field_ok {
            return Err(CoordinatorError::MalformedEnvelope(format!(
                "field {:?} is outside the closed seven-field vocabulary",
                self.field.as_str()
            )));
        }
        let Some(sequence) = parse_canonical_decimal(&self.sequence, i64::MAX) else {
            return Err(CoordinatorError::MalformedEnvelope(format!(
                "sequence {:?} is not a canonical decimal string in 1..=i64::MAX",
                self.sequence
            )));
        };
        if sequence < 1 {
            return Err(CoordinatorError::MalformedEnvelope(format!(
                "sequence {sequence} is below 1"
            )));
        }
        let Some(expected_generation) =
            parse_canonical_decimal(&self.expected_generation, i64::MAX)
        else {
            return Err(CoordinatorError::MalformedEnvelope(format!(
                "expectedGeneration {:?} is not a canonical decimal string",
                self.expected_generation
            )));
        };
        // Caps: the editor's own per-field cap applies to the new
        // protocol identically (defense in depth; empty = clear bypasses
        // the cap, matching the editor).
        let max_chars = max_chars_for_field(self.field.as_str());
        if !self.value.is_empty() && self.value.chars().count() > max_chars {
            return Err(CoordinatorError::MalformedEnvelope(format!(
                "field '{}' value exceeds {max_chars} character limit",
                self.field.as_str()
            )));
        }
        Ok((
            EditOperation {
                operation_id: self.operation_id,
                app_epoch: self.app_epoch,
                session_id: self.session_id,
                recording_id: self.recording_id,
                incarnation: self.incarnation,
                field: self.field,
                sequence,
                expected_generation,
            },
            self.value,
        ))
    }
}

/// Registration outcome (contract §2): exact accepted/duplicate/stale/
/// refused result plus the operation key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RegisterOutcome {
    Accepted,
    /// Same operation UUID with the exact same envelope and value —
    /// idempotent re-registration; the original entry (and any of its
    /// progress) is retained untouched.
    Duplicate,
    /// An older sequence than one already registered for this
    /// session+target: a delayed older register cannot displace newest
    /// work or resurrect acknowledged obsolete work.
    Stale {
        highwater: i64,
    },
}

/// The save outcome (contract §2): `applied` or `replayed` with the
/// exact durable receipt, or `stale`/`conflict`/`refused`/`failed`
/// with the unsaved/retryable state.
#[derive(Debug, Clone)]
pub enum SaveOutcome {
    Applied(EditReceipt),
    Replayed(EditReceipt),
    Stale {
        highwater: i64,
    },
    /// Another writer changed the expected identity. The operation and
    /// its value are RETAINED in the registry; the holder re-reads,
    /// reconciles, and retries as an explicit NEW operation. The
    /// expected identity is never silently refreshed inside the
    /// comparison.
    Conflict {
        current_generation: i64,
    },
    Refused(String),
    /// The transaction failed and rolled back atomically; the operation
    /// is retained and a same-process retry is possible.
    Failed {
        reason: String,
        retryable: bool,
    },
}

/// Terminal-vs-live view of one registry entry for status reads.
#[derive(Debug, Clone)]
pub enum OperationStatus {
    Pending,
    InFlight,
    Applied {
        receipt: EditReceipt,
        acknowledged: bool,
    },
    Stale,
    Conflict {
        current_generation: i64,
    },
    Failed {
        reason: String,
    },
    Refused {
        reason: String,
    },
}

/// The finite flush report (contract §4): exact keys per bucket,
/// handles retained. `all_settled` is true ONLY when the flush was not
/// refused AND genuinely nothing is pending/failed/conflicting/uncertain
/// — an empty acknowledged registry succeeds; timeout/cancel is not
/// acknowledgment; an authentication-refused flush never claims
/// settled.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[allow(dead_code)]
pub struct FlushReport {
    pub committed: Vec<String>,
    pub replayed: Vec<String>,
    /// Fenced by a newer registered operation in the same
    /// session+target — superseded, never committable.
    pub stale: Vec<String>,
    pub conflicting: Vec<String>,
    pub failed: Vec<String>,
    /// Not resolved at flush return (worker still in flight).
    pub uncertain: Vec<String>,
    /// The flush itself was REFUSED for the calling context
    /// (authentication/session failure) — truthful finite uncertainty,
    /// never a default empty success: `all_settled` is FALSE for a
    /// refused report and NO protected operation keys are leaked to a
    /// context that failed authentication (R3 repair P-3; the pre-R3
    /// code returned `FlushReport::default()`, which reported
    /// all_settled about a session with unresolved pending work).
    pub refused: Option<String>,
}

impl FlushReport {
    /// Count one refused flush even when authentication intentionally hides
    /// protected operation keys. Otherwise count unresolved operations.
    pub fn diagnostic(&self) -> Option<medical_db::diagnostics::DiagnosticRecord> {
        let count = (self.conflicting.len() as u64)
            .saturating_add(self.failed.len() as u64)
            .saturating_add(self.uncertain.len() as u64)
            .max(u64::from(self.refused.is_some()));
        (count > 0).then(|| {
            medical_db::diagnostics::DiagnosticRecord::new(
                medical_db::diagnostics::DiagnosticCategory::EditBarrierRefused,
                count,
            )
        })
    }

    #[allow(dead_code)]
    pub fn all_settled(&self) -> bool {
        self.diagnostic().is_none()
    }
}

#[derive(Debug, Clone)]
struct SessionRecord {
    epoch: Uuid,
    webview_label: String,
    retired: Option<String>,
    /// Ready only after the frontend installs freeze/resume listeners.
    frontier_ready: bool,
}

/// One keyed immutable registry entry. The envelope metadata, value digest,
/// and terminal outcome live here for the whole epoch; the raw plaintext
/// `value` is zeroized and cleared once the operation reaches a terminal
/// state (`Applied`, `Stale`, `Conflict`, `Refused`) so clinical note bodies
/// do not accumulate indefinitely in RAM. Retryable `Failed` and `Pending`
/// entries retain their payload until settled.
#[derive(Debug)]
struct OpEntry {
    operation: EditOperation,
    value: Option<String>,
    value_sha256: String,
    state: OpState,
    acknowledged: bool,
    /// Sticky: this operation reached a durable `Applied` commit at some
    /// point in this epoch. A committed operation is never fenced as
    /// "not yet committed" by a newer registration, and a later re-save
    /// RECONCILES its durable receipt instead of rewriting text.
    committed_in_epoch: bool,
    /// Completion signal for the current worker (owned by the registry,
    /// never aborted by caller cancellation).
    completion: Option<watch::Sender<bool>>,
    /// The backend-owned save worker's join handle while in flight; dropped
    /// on `settle()` once the worker finishes so completed handles do not
    /// accumulate. NEVER aborted — cancellation of an awaiting caller must
    /// not kill the durable worker.
    worker_handle: Option<tokio::task::JoinHandle<()>>,
}

impl Drop for OpEntry {
    fn drop(&mut self) {
        if let Some(mut v) = self.value.take() {
            v.zeroize();
        }
    }
}

#[derive(Debug, Clone)]
enum OpState {
    Pending,
    InFlight,
    Applied(EditReceipt),
    Stale { highwater: i64 },
    Conflict { current_generation: i64 },
    Failed { reason: String },
    Refused { reason: String },
}

impl OpState {
    fn unresolved(&self) -> bool {
        matches!(
            self,
            OpState::Pending
                | OpState::InFlight
                | OpState::Failed { .. }
                | OpState::Conflict { .. }
        )
    }
}

/// Target key: admission and highwater scope. Distinct fields and
/// distinct recordings are independent; a reinserted recording has a
/// new incarnation, so its old target's work can never fence or apply
/// to the new incarnation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct TargetKey {
    session_id: Uuid,
    recording_id: Uuid,
    incarnation: Uuid,
    field: ContentField,
}

/// Internal dispatch for `save_operation`'s registry pass.
enum SettleAction {
    Return(SaveOutcome),
    Join,
    /// Drive (or re-drive) the owned worker. `was_applied` marks an
    /// entry that already reached a terminal `Applied` in this epoch:
    /// its re-drive is a DURABLE RECEIPT recheck (contract §3: replay
    /// reconciles the durable receipt and authenticates the recording
    /// incarnation FIRST — a purged recording must refuse, never replay
    /// from the in-memory registry).
    Start {
        was_applied: bool,
    },
}

#[derive(Default)]
struct Registry {
    sessions: HashMap<Uuid, SessionRecord>,
    frontier: Option<frontier::ClosingFrontier>,
    frontier_flushes: Vec<tokio::task::JoinHandle<()>>,
    ops: HashMap<Uuid, OpEntry>,
    highwater: HashMap<TargetKey, i64>,
    /// Per-target registered sequences for O(1) sequence-collision checks.
    target_sequences: HashMap<TargetKey, HashSet<i64>>,
    /// Highest durably `Applied` sequence per target for O(1) supersede
    /// checks in `has_unsettled`.
    max_applied_seq: HashMap<TargetKey, i64>,
    /// Operations currently not in `Applied` / `Stale` state so
    /// `has_unsettled` avoids scanning every settled op in the epoch.
    non_settled_ops: HashSet<Uuid>,
}

impl Registry {
    /// True when `entry` is still genuinely unresolved for retirement or
    /// producer frontier checks (IPC-4):
    /// - `Pending` / `InFlight` are always unresolved.
    /// - `Applied` / `Stale` / `Refused` are not unresolved.
    /// - Historical `Conflict` / `Failed` entries are resolved once a newer
    ///   sequence on the exact same `(session_id, recording_id, incarnation,
    ///   field)` has durably `Applied` (`max_applied_seq > entry.operation.sequence`),
    ///   matching `edit_frontier::has_unsettled` and frontend `editLedger`.
    fn is_entry_unresolved(&self, entry: &OpEntry) -> bool {
        if !entry.state.unresolved() {
            return false;
        }
        if matches!(entry.state, OpState::Pending | OpState::InFlight) {
            return true;
        }
        let key = TargetKey {
            session_id: entry.operation.session_id,
            recording_id: entry.operation.recording_id,
            incarnation: entry.operation.incarnation,
            field: entry.operation.field,
        };
        !self
            .max_applied_seq
            .get(&key)
            .is_some_and(|&max_seq| max_seq > entry.operation.sequence)
    }
}

/// Shared cross-writer admission key: producer publishes, editor saves,
/// mobile `document_put` and explicit draft apply all contend on the
/// recording target itself — the per-session `TargetKey` orders sequences
/// WITHIN one webview session, not across writers (Stage17 E2 contract
/// §1.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct SharedTargetKey {
    recording_id: Uuid,
    incarnation: Uuid,
    field: ContentField,
}

/// One frontend participant's answer to a producer publication rendezvous.
#[derive(Debug, Clone)]
pub struct RendezvousAck {
    pub session_id: Uuid,
    pub clean: bool,
    pub has_unresolved_local_work: bool,
}

/// Bounded live-editor publication rendezvous window (contract §3.2:
/// 1,500–2,000 ms — never block forever, never overwrite uncertain state).
const PRODUCER_RENDEZVOUS_TIMEOUT_MS: u64 = 1_800;

/// Collector for one rendezvous nonce: which live sessions answered and
/// whether each reported a clean frontier.
#[derive(Debug, Default)]
struct RendezvousCollector {
    /// session_id → reported clean (true = clean).
    answers: HashMap<Uuid, bool>,
}

/// A pending draft that failed to persist to DB, held in process-owned
/// retry memory. These never fall back to plaintext files.
///
/// Implements [`Drop`] to zeroize PHI fields (`body`, `bound_metadata_json`,
/// `captured_inputs_json`, `last_error`) as soon as a retry draft is
/// persisted, evicted, or discarded (#9.9).
#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct RetryDraft {
    pub job_id: Uuid,
    pub recording_id: Uuid,
    pub incarnation: Uuid,
    pub field: ContentField,
    pub doc_type: String,
    pub body: String,
    pub bound_metadata_json: String,
    pub captured_target_generation: i64,
    pub captured_inputs_json: String,
    pub observed_target_generation: i64,
    pub provider_name: String,
    pub model_name: String,
    pub conflict_reason: String,
    pub last_error: String,
    pub created_at: String,
}

impl Drop for RetryDraft {
    fn drop(&mut self) {
        self.body.zeroize();
        self.bound_metadata_json.zeroize();
        self.captured_inputs_json.zeroize();
        self.last_error.zeroize();
    }
}

/// Lightweight per-recording projection of a [`RetryDraft`] for list views
/// (#9.9): avoids cloning full bodies or `bound_metadata_json` across all
/// recordings when rendering one recording's draft banner.
#[derive(Debug, Clone)]
pub struct RetryDraftSummary {
    pub job_id: Uuid,
    pub recording_id: Uuid,
    pub field: ContentField,
    pub doc_type: String,
    pub body_preview: String,
    pub conflict_reason: String,
    pub created_at: String,
    pub captured_target_generation: i64,
    pub observed_target_generation: i64,
    pub provider_name: String,
    pub model_name: String,
}

fn retry_body_preview(body: &str) -> String {
    let trimmed = body.trim();
    let mut preview: String = trimmed.chars().take(160).collect();
    if trimmed.chars().count() > 160 {
        preview.push('…');
    }
    preview
}

/// Maximum number of retry entries in the bounded process-owned memory.
/// When at capacity, new producer starts are refused before inference.
#[allow(dead_code)]
pub const MAX_RETRY_DRAFTS: usize = 64;

/// Unified retry-memory and producer-admission state guarded by a single mutex
/// (#9.4): eliminates TOCTOU races between exit sealing, capacity reservation,
/// stored draft count, and pre-inference sub-counting.
#[derive(Default)]
struct RetryState {
    /// E2: bounded process-owned retry memory for unpersisted drafts.
    drafts: HashMap<Uuid, RetryDraft>,
    /// E2/C2: pre-inference + in-publish capacity reservations. Counted
    /// together with stored entries against `MAX_RETRY_DRAFTS`.
    reservations: usize,
    /// Subset of `reservations` still in cancellable pre-inference work.
    /// Excluded from the exit-barrier retry-draft refusal.
    pre_inference_reservations: usize,
    /// E2/C2 (R4): once set, new producer admission (reservations) is sealed
    /// for the coordinated exit barrier.
    producer_admission_sealed: bool,
}

impl RetryState {
    fn outstanding_publish_reservations(&self) -> usize {
        self.reservations
            .saturating_sub(self.pre_inference_reservations)
    }
}

struct Inner {
    app_epoch: Uuid,
    db: Arc<medical_db::Database>,
    registry: AsyncMutex<Registry>,
    /// Per-target admission locks. The outer map lock is held only to
    /// look up/clone the Arc — never across an await on the admission.
    admissions: StdMutex<HashMap<TargetKey, Arc<AsyncMutex<()>>>>,
    /// Shared CROSS-WRITER admission locks (recording, incarnation, field)
    /// — producer publishes, editor saves, mobile document_put and draft
    /// apply contend here (Stage17 E2 §1.2). Same clone-only map lock rule.
    shared_admissions: StdMutex<HashMap<SharedTargetKey, Arc<AsyncMutex<()>>>>,
    hooks: StdMutex<Vec<HookFn>>,
    /// E15-3 seam: the persistence-layer stamp source.
    clock: ClockFn,
    /// Unified retry drafts + reservation counters + exit admission seal (#9.4).
    retry_state: StdMutex<RetryState>,
    /// E2/C1: live frontend answers to producer publication rendezvous
    /// nonces (removed on completion or timeout).
    rendezvous_collectors: StdMutex<HashMap<Uuid, Arc<StdMutex<RendezvousCollector>>>>,
    /// Optional post-commit callback invoked strictly after a real first-commit
    /// edit transaction succeeds (never on replay, conflict, or rollback).
    /// Used by the Office Server vocab API to notify paired SSE clients.
    on_commit: StdMutex<Option<CommitCallback>>,
    #[cfg(test)]
    publication_transport: StdMutex<Option<PublicationTransport>>,
    #[cfg(test)]
    publication_pause: StdMutex<Option<TestPublicationPause>>,
    #[cfg(test)]
    retry_persist_pause: StdMutex<Option<(RetryPersistPausePoint, TestBlockingPause)>>,
}

#[cfg(test)]
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum RetryPersistPausePoint {
    BeforeCommitLock,
    InsideCommitLockBeforeCommit,
    BeforeTerminalEviction,
}

#[cfg(test)]
struct TestBlockingPause {
    entered: std::sync::mpsc::SyncSender<()>,
    release: std::sync::mpsc::Receiver<()>,
}

/// Callback invoked strictly after a real first-commit edit transaction commits.
pub type CommitCallback = Arc<dyn Fn(&str) + Send + Sync>;

/// The backend edit coordinator. One instance lives in `AppState` for
/// the whole process; `app_epoch` is minted at construction (memory
/// only — a new process is a new epoch and every old-epoch request
/// refuses before the DB).
#[derive(Clone)]
pub struct EditCoordinator {
    inner: Arc<Inner>,
}

pub struct SessionInfo {
    pub session_id: Uuid,
    pub app_epoch: Uuid,
}

impl EditCoordinator {
    pub fn new(db: Arc<medical_db::Database>) -> Self {
        Self {
            inner: Arc::new(Inner {
                app_epoch: Uuid::new_v4(),
                db,
                registry: AsyncMutex::new(Registry::default()),
                admissions: StdMutex::new(HashMap::new()),
                shared_admissions: StdMutex::new(HashMap::new()),
                hooks: StdMutex::new(Vec::new()),
                clock: live_clock(),
                retry_state: StdMutex::new(RetryState::default()),
                rendezvous_collectors: StdMutex::new(HashMap::new()),
                on_commit: StdMutex::new(None),
                #[cfg(test)]
                publication_transport: StdMutex::new(None),
                #[cfg(test)]
                publication_pause: StdMutex::new(None),
                #[cfg(test)]
                retry_persist_pause: StdMutex::new(None),
            }),
        }
    }

    /// Test/synthetic-native construction with an injected persistence-layer
    /// clock (E15-3/Stage19 fixed-clock ABA oracle). Default production builds
    /// do not contain this entry point and keep the live clock. The delegate
    /// is immutable per instance —
    /// concurrency-safe by construction, nothing to restore or leak.
    #[cfg(any(test, feature = "synthetic-native"))]
    pub fn with_clock_for_tests(db: Arc<medical_db::Database>, clock: ClockFn) -> Self {
        Self {
            inner: Arc::new(Inner {
                app_epoch: Uuid::new_v4(),
                db,
                registry: AsyncMutex::new(Registry::default()),
                admissions: StdMutex::new(HashMap::new()),
                shared_admissions: StdMutex::new(HashMap::new()),
                hooks: StdMutex::new(Vec::new()),
                clock,
                retry_state: StdMutex::new(RetryState::default()),
                rendezvous_collectors: StdMutex::new(HashMap::new()),
                on_commit: StdMutex::new(None),
                #[cfg(test)]
                publication_transport: StdMutex::new(None),
                #[cfg(test)]
                publication_pause: StdMutex::new(None),
                #[cfg(test)]
                retry_persist_pause: StdMutex::new(None),
            }),
        }
    }

    #[allow(dead_code)]
    pub fn app_epoch(&self) -> Uuid {
        self.inner.app_epoch
    }

    /// Install or clear the post-commit callback invoked strictly after a real
    /// edit transaction commits (ordinary saves and backend-owned flushes).
    pub fn set_on_commit(&self, cb: Option<CommitCallback>) {
        *self
            .inner
            .on_commit
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = cb;
    }

    /// Notify the installed post-commit callback (if any) after a producer
    /// commit applied cleanly to `recording_id`. Safe no-op when unset.
    pub fn notify_content_committed(&self, recording_id: &str) {
        let cb = self
            .inner
            .on_commit
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if let Some(cb) = cb {
            cb(recording_id);
        }
    }

    /// Install a boundary hook (test seam; production keeps this empty).
    #[allow(dead_code)]
    pub fn add_hook(&self, hook: HookFn) {
        self.inner.hooks.lock().unwrap().push(hook);
    }

    async fn run_hooks(&self, point: HookPoint, operation: Uuid) {
        let hooks: Vec<HookFn> = self.inner.hooks.lock().unwrap().clone();
        for hook in hooks {
            hook(point, operation).await;
        }
    }

    /// Authenticate a session against the trusted context. Fails closed
    /// on unknown session, retired session, spoofed webview, and — for
    /// operations carrying their own epoch — any epoch but the live
    /// one. All BEFORE any DB mutation.
    fn authenticate(
        &self,
        registry: &Registry,
        ctx: &TrustedContext,
        session_id: &Uuid,
        op_epoch: Option<Uuid>,
    ) -> Result<SessionRecord, CoordinatorError> {
        if let Some(op_epoch) = op_epoch
            && op_epoch != self.inner.app_epoch
        {
            return Err(CoordinatorError::OldEpoch {
                op: op_epoch,
                live: self.inner.app_epoch,
            });
        }
        let record = registry
            .sessions
            .get(session_id)
            .ok_or(CoordinatorError::UnknownSession(*session_id))?;
        if record.epoch != self.inner.app_epoch {
            return Err(CoordinatorError::OldEpoch {
                op: record.epoch,
                live: self.inner.app_epoch,
            });
        }
        if record.retired.is_some() {
            return Err(CoordinatorError::SessionRetired(*session_id));
        }
        if record.webview_label != ctx.webview_label {
            return Err(CoordinatorError::SpoofedWebview {
                webview: ctx.webview_label.clone(),
                session: *session_id,
            });
        }
        Ok(record.clone())
    }

    /// Issue a new session bound to the live app epoch and the actual
    /// webview identity from the injected Tauri context. Session
    /// recreation does NOT silently retire unresolved predecessor work
    /// — predecessor sessions keep their entries and their own
    /// retirement checks.
    pub async fn begin_session(
        &self,
        ctx: &TrustedContext,
    ) -> Result<SessionInfo, CoordinatorError> {
        let session_id = Uuid::new_v4();
        let mut registry = self.inner.registry.lock().await;
        if let Some(frontier) = registry.frontier.as_mut() {
            if frontier.committed {
                return Err(frontier::refused("closing admission committed"));
            }
            frontier.invalidated = true;
        }
        // A reload never inherits the old listener readiness or silently
        // retires its operations. Explicit retirement/reconciliation is owed.
        for record in registry
            .sessions
            .values_mut()
            .filter(|s| s.webview_label == ctx.webview_label)
        {
            record.frontier_ready = false;
        }
        registry.sessions.insert(
            session_id,
            SessionRecord {
                epoch: self.inner.app_epoch,
                webview_label: ctx.webview_label.clone(),
                retired: None,
                frontier_ready: false,
            },
        );
        Ok(SessionInfo {
            session_id,
            app_epoch: self.inner.app_epoch,
        })
    }

    /// Retire a session. Refuses while any of its operations is
    /// unresolved (pending / in-flight / failed / conflicting — i.e.
    /// work whose value is not durably settled). On success the
    /// retirement is recorded for this epoch; further requests for the
    /// session refuse.
    pub async fn retire_session(
        &self,
        ctx: &TrustedContext,
        session_id: &Uuid,
    ) -> Result<(), CoordinatorError> {
        let mut registry = self.inner.registry.lock().await;
        self.authenticate(&registry, ctx, session_id, None)?;
        let unresolved = registry.ops.values().any(|entry| {
            entry.operation.session_id == *session_id && registry.is_entry_unresolved(entry)
        });
        if unresolved {
            return Err(CoordinatorError::RetireRefused(*session_id));
        }
        if let Some(frontier) = registry.frontier.as_mut() {
            if frontier.committed {
                return Err(frontier::refused("closing admission committed"));
            }
            frontier.invalidated = true;
        }
        if let Some(record) = registry.sessions.get_mut(session_id) {
            record.retired = Some("retired".into());
        }
        Ok(())
    }

    /// Register an operation. Envelope validation happens first (no
    /// mutation on malformed input); then admission: exact duplicates
    /// are idempotent, sequence collisions with a DIFFERENT operation
    /// refuse, and a sequence below the session+target highwater is
    /// fenced as stale — a delayed older register can never displace
    /// newest work or resurrect acknowledged obsolete work. The
    /// registry critical section runs UNDER the per-target admission
    /// (R3 repair P-2) so the highwater this registration raises is
    /// serialized against any older save's authoritative admission-time
    /// fence check (contract §3).
    pub async fn register_operation(
        &self,
        ctx: &TrustedContext,
        request: RegisterRequest,
    ) -> Result<(EditOperation, RegisterOutcome), CoordinatorError> {
        let (operation, value) = request.into_operation()?;
        let key = TargetKey {
            session_id: operation.session_id,
            recording_id: operation.recording_id,
            incarnation: operation.incarnation,
            field: operation.field,
        };

        // Shared CROSS-WRITER admission (Stage17 E2 §1.2): producer
        // publishes, mobile document_put and draft apply contend with
        // editor registrations on the recording target itself. Acquired
        // BEFORE the per-session admission — the same order every other
        // acquirer uses (shared → per-session → registry).
        let _shared_guard = self
            .acquire_shared_admission(SharedTargetKey {
                recording_id: operation.recording_id,
                incarnation: operation.incarnation,
                field: operation.field,
            })
            .await;

        // Per-target admission around the registry critical section: the
        // map lock is held only to clone the Arc — never across the
        // await — and the registry is acquired only AFTER the admission,
        // the same order `execute_save` uses (never the reverse).
        let admission = {
            let mut map = self.inner.admissions.lock().unwrap();
            Arc::clone(
                map.entry(key)
                    .or_insert_with(|| Arc::new(AsyncMutex::new(()))),
            )
        };
        let _registration_guard = admission.lock().await;

        let mut registry = self.inner.registry.lock().await;
        self.authenticate(
            &registry,
            ctx,
            &operation.session_id,
            Some(operation.app_epoch),
        )?;

        // Envelope coherence: the expected identity's recording/incarnation
        // must match the outer envelope (contract §2).
        // (Field is the outer `field` by construction; recording/incarnation
        // equality is enforced by constructing the expected identity from
        // the envelope at save time — nothing else is trusted.)

        // Same op id: exact duplicate is idempotent; any difference refuses.
        // Compare against `value_sha256` so duplicate detection still works
        // accurately after a terminal `settle()` has zeroized `existing.value`.
        let value_sha256 = EditOperation::value_digest(&value);
        if let Some(existing) = registry.ops.get(&operation.operation_id) {
            if existing.operation == operation && existing.value_sha256 == value_sha256 {
                return Ok((operation, RegisterOutcome::Duplicate));
            }
            return Err(CoordinatorError::DuplicateMismatch(operation.operation_id));
        }

        // Atomic with actual registry acceptance, including registrations
        // delayed on target admission: an ack cannot race a late insertion.
        if let Some(frontier) = &registry.frontier
            && (frontier.committed || frontier.sealed.contains(&operation.session_id))
        {
            return Err(frontier::refused(
                "input registration sealed; resume exact closing attempt",
            ));
        }
        let highwater = registry.highwater.get(&key).copied().unwrap_or(0);
        // Sequence REUSE refuses before the fence: a sequence already
        // owned by another operation in this session+target is a caller
        // protocol violation, not a merely delayed older register. This
        // check must run BEFORE the highwater fence or the `==` case is
        // unreachable (the owning registration already raised the
        // highwater to that sequence).
        if registry
            .target_sequences
            .get(&key)
            .is_some_and(|seqs| seqs.contains(&operation.sequence))
        {
            return Err(CoordinatorError::SequenceCollision {
                sequence: operation.sequence,
            });
        }
        if operation.sequence <= highwater {
            // Fenced by a newer registration in this session+target.
            return Ok((operation, RegisterOutcome::Stale { highwater }));
        }
        registry.highwater.insert(key, operation.sequence);
        registry
            .target_sequences
            .entry(key)
            .or_default()
            .insert(operation.sequence);
        registry.non_settled_ops.insert(operation.operation_id);
        registry.ops.insert(
            operation.operation_id,
            OpEntry {
                operation,
                value: Some(value),
                value_sha256,
                state: OpState::Pending,
                acknowledged: false,
                committed_in_epoch: false,
                completion: None,
                worker_handle: None,
            },
        );
        Ok((operation, RegisterOutcome::Accepted))
    }

    /// Read-only status of one operation (by key, session-scoped).
    pub async fn operation_status(
        &self,
        ctx: &TrustedContext,
        session_id: &Uuid,
        operation_id: &Uuid,
    ) -> Result<OperationStatus, CoordinatorError> {
        let registry = self.inner.registry.lock().await;
        self.authenticate(&registry, ctx, session_id, None)?;
        let entry = registry
            .ops
            .get(operation_id)
            .filter(|e| e.operation.session_id == *session_id)
            .ok_or(CoordinatorError::UnknownOperation(*operation_id))?;
        Ok(match &entry.state {
            OpState::Pending => OperationStatus::Pending,
            OpState::InFlight => OperationStatus::InFlight,
            OpState::Applied(receipt) => OperationStatus::Applied {
                receipt: receipt.clone(),
                acknowledged: entry.acknowledged,
            },
            OpState::Stale { .. } => OperationStatus::Stale,
            OpState::Conflict { current_generation } => OperationStatus::Conflict {
                current_generation: *current_generation,
            },
            OpState::Failed { reason } => OperationStatus::Failed {
                reason: reason.clone(),
            },
            OpState::Refused { reason } => OperationStatus::Refused {
                reason: reason.clone(),
            },
        })
    }

    /// Exact acknowledgment (contract §2): takes the operation UUID AND
    /// the full envelope; never recording/field alone. Only the exact
    /// operation's entry is marked; a newer operation's work is never
    /// cleared or resurrected by an older operation's acknowledgment.
    pub async fn acknowledge_operation(
        &self,
        ctx: &TrustedContext,
        operation: &EditOperation,
    ) -> Result<(), CoordinatorError> {
        let mut registry = self.inner.registry.lock().await;
        self.authenticate(
            &registry,
            ctx,
            &operation.session_id,
            Some(operation.app_epoch),
        )?;
        let entry = registry
            .ops
            .get_mut(&operation.operation_id)
            .ok_or(CoordinatorError::UnknownOperation(operation.operation_id))?;
        if entry.operation != *operation {
            return Err(CoordinatorError::DuplicateMismatch(operation.operation_id));
        }
        if !matches!(entry.state, OpState::Applied(_)) {
            return Err(CoordinatorError::MalformedEnvelope(format!(
                "operation {} is not in the applied state; only an exact durable outcome \
                 may be acknowledged",
                operation.operation_id
            )));
        }
        entry.acknowledged = true;
        Ok(())
    }

    /// Save one operation. The durable work runs in a backend-owned
    /// task; the returned future merely awaits its outcome — dropping
    /// the future (IPC caller cancellation) does NOT abort the worker
    /// or discard the work. Re-saving a settled operation reconciles:
    /// an applied operation replays its exact durable receipt.
    pub async fn save_operation(
        &self,
        ctx: &TrustedContext,
        operation_id: &Uuid,
    ) -> Result<SaveOutcome, CoordinatorError> {
        // Snapshot what we need under the registry lock, start (or join)
        // the owned worker, then await OUTSIDE the lock.
        let (rx, was_applied) = {
            let mut registry = self.inner.registry.lock().await;
            let (session_id, app_epoch, action) = {
                let entry = registry
                    .ops
                    .get(operation_id)
                    .ok_or(CoordinatorError::UnknownOperation(*operation_id))?;
                self.authenticate(
                    &registry,
                    ctx,
                    &entry.operation.session_id,
                    Some(entry.operation.app_epoch),
                )?;
                let action = match &entry.state {
                    // A prior terminal Applied does NOT replay from
                    // memory: re-drive the worker, which reconciles the
                    // DURABLE receipt first (purged recording → refuse)
                    // and replays the exact stored receipt otherwise.
                    OpState::Applied(_) => SettleAction::Start { was_applied: true },
                    OpState::Stale { highwater } => SettleAction::Return(SaveOutcome::Stale {
                        highwater: *highwater,
                    }),
                    OpState::Refused { reason } => {
                        SettleAction::Return(SaveOutcome::Refused(reason.clone()))
                    }
                    OpState::Conflict { current_generation } => {
                        SettleAction::Return(SaveOutcome::Conflict {
                            current_generation: *current_generation,
                        })
                    }
                    OpState::InFlight => SettleAction::Join,
                    OpState::Failed { .. } | OpState::Pending => {
                        SettleAction::Start { was_applied: false }
                    }
                };
                (
                    entry.operation.session_id,
                    entry.operation.app_epoch,
                    action,
                )
            };
            let _ = (session_id, app_epoch);
            match action {
                SettleAction::Return(outcome) => return Ok(outcome),
                SettleAction::Join => {
                    let entry = registry.ops.get(operation_id).expect("just checked");
                    match entry.completion.as_ref() {
                        Some(tx) => {
                            let rx = tx.subscribe();
                            drop(registry);
                            return self.await_completion(rx, *operation_id).await;
                        }
                        // A worker settles by first taking `completion`:
                        // between our two reads the state moved. The
                        // terminal state is already visible — read it.
                        None => return self.current_outcome(*operation_id).await,
                    }
                }
                SettleAction::Start { was_applied } => {
                    let (tx, rx) = watch::channel(false);
                    let entry = registry.ops.get_mut(operation_id).expect("just checked");
                    entry.completion = Some(tx);
                    entry.state = OpState::InFlight;
                    registry.non_settled_ops.insert(*operation_id);
                    (rx, was_applied)
                }
            }
        };

        // Backend-owned worker: spawned on the tokio runtime, survives
        // the caller's future being dropped.
        let worker = {
            let coordinator = self.clone();
            let operation_id = *operation_id;
            tokio::spawn(async move {
                coordinator.execute_save(operation_id).await;
            })
        };
        // Keep the handle only while the worker is still in flight; if it
        // already settled before we re-acquired the lock, drop the handle
        // immediately so finished JoinHandles never accumulate. NEVER abort.
        {
            let mut registry = self.inner.registry.lock().await;
            if let Some(entry) = registry.ops.get_mut(operation_id)
                && matches!(entry.state, OpState::InFlight)
                && !worker.is_finished()
            {
                entry.worker_handle = Some(worker);
            }
        }
        let outcome = self.await_completion(rx, *operation_id).await?;
        // An entry that was ALREADY terminal-Applied re-drove the worker
        // purely to reconcile the durable receipt: a confirmed commit is
        // the exact-replay answer (contract §3), not a second apply. Any
        // other outcome (refused/conflict after a purge, failure) passes
        // through unchanged.
        if was_applied && let SaveOutcome::Applied(receipt) = outcome {
            return Ok(SaveOutcome::Replayed(receipt));
        }
        Ok(outcome)
    }

    /// Read the current terminal outcome of an operation (no waiting).
    async fn current_outcome(&self, operation_id: Uuid) -> Result<SaveOutcome, CoordinatorError> {
        let registry = self.inner.registry.lock().await;
        Self::outcome_of(&registry, operation_id)
    }

    fn outcome_of(
        registry: &Registry,
        operation_id: Uuid,
    ) -> Result<SaveOutcome, CoordinatorError> {
        let entry = registry
            .ops
            .get(&operation_id)
            .ok_or(CoordinatorError::UnknownOperation(operation_id))?;
        Ok(match &entry.state {
            OpState::Applied(receipt) => SaveOutcome::Applied(receipt.clone()),
            OpState::Stale { highwater } => SaveOutcome::Stale {
                highwater: *highwater,
            },
            OpState::Conflict { current_generation } => SaveOutcome::Conflict {
                current_generation: *current_generation,
            },
            OpState::Refused { reason } => SaveOutcome::Refused(reason.clone()),
            OpState::Failed { reason } => SaveOutcome::Failed {
                reason: reason.clone(),
                retryable: true,
            },
            OpState::Pending | OpState::InFlight => SaveOutcome::Failed {
                reason: "worker settled without a terminal outcome".into(),
                retryable: true,
            },
        })
    }

    async fn await_completion(
        &self,
        mut rx: watch::Receiver<bool>,
        operation_id: Uuid,
    ) -> Result<SaveOutcome, CoordinatorError> {
        let _ = rx.wait_for(|&done| done).await;
        let registry = self.inner.registry.lock().await;
        Self::outcome_of(&registry, operation_id)
    }

    /// The durable save worker. Runs to completion regardless of IPC
    /// caller cancellation. Registry holds: bounded, never across an
    /// await. DB work: per-target admission → short transaction.
    async fn execute_save(&self, operation_id: Uuid) {
        // Snapshot under a short hold.
        let (operation, mut value, value_sha256, committed_in_epoch) = {
            let registry = self.inner.registry.lock().await;
            let Some(entry) = registry.ops.get(&operation_id) else {
                return;
            };
            (
                entry.operation,
                entry.value.clone(),
                entry.value_sha256.clone(),
                entry.committed_in_epoch,
            )
        };
        let key = TargetKey {
            session_id: operation.session_id,
            recording_id: operation.recording_id,
            incarnation: operation.incarnation,
            field: operation.field,
        };

        // Initial pass — re-authenticate and check the fence BEFORE the
        // pre-transaction boundary (a cheap early-out for saves that are
        // already fenced; the AUTHORITATIVE check runs under the
        // per-target admission below).
        if let Some(state) = {
            let registry = self.inner.registry.lock().await;
            Self::fence_state(
                &registry,
                &self.inner.app_epoch,
                &operation,
                &key,
                committed_in_epoch,
            )
        } {
            self.settle(operation_id, state, None).await;
            return;
        }

        // Pre-transaction boundary (contract §4 test hook). Reached
        // BEFORE the per-target admission is acquired (R3 repair P-2):
        // a save parked here holds NOTHING, so a newer registration is
        // never blocked by an older save that is past this initial
        // fence but NOT yet committed — and the admission-time re-check
        // below then fences exactly such a save as Stale.
        self.run_hooks(HookPoint::PreTransaction, operation_id)
            .await;

        // Per-target admission. `register_operation` takes the SAME
        // lock around its highwater update, so the authoritative fence
        // below and every registration are serialized (contract §3 —
        // shared per-target admission/transaction serialization; worker
        // arrival order / the DB connection queue is NOT authority):
        // either the newer registration completed first (its highwater
        // is visible → this older NOT-YET-COMMITTED save is fenced
        // Stale), or it waits on this admission until after the commit
        // (this operation was ALREADY committed when the newer one
        // registered — a committed operation is never fenced). The map
        // lock is held only to clone the Arc — never across the await.
        // Shared CROSS-WRITER admission (Stage17 E2 §1.2), acquired before
        // the per-session admission — the same order `register_operation`
        // uses, so editor saves and producer publishes serialize on the
        // recording target.
        let _shared_guard = self
            .acquire_shared_admission(SharedTargetKey {
                recording_id: operation.recording_id,
                incarnation: operation.incarnation,
                field: operation.field,
            })
            .await;

        let admission = {
            let mut map = self.inner.admissions.lock().unwrap();
            Arc::clone(
                map.entry(key)
                    .or_insert_with(|| Arc::new(AsyncMutex::new(()))),
            )
        };
        let _guard = admission.lock().await;
        self.run_hooks(HookPoint::Admission, operation_id).await;

        // Authoritative fence under the admission: a newer REGISTERED
        // sequence fences this older NOT-YET-COMMITTED operation in the
        // same session+recording+incarnation+target.
        let fence = {
            let registry = self.inner.registry.lock().await;
            Self::fence_state(
                &registry,
                &self.inner.app_epoch,
                &operation,
                &key,
                committed_in_epoch,
            )
        };
        if let Some(state) = fence {
            self.settle(operation_id, state, None).await;
            return;
        }

        // Durable work on the blocking pool; the result is a terminal
        // state (or Ok(receipt)). The persistence-layer stamp for THIS
        // save is drawn from the coordinator clock once, on the async
        // side, and threaded through to the in-transaction primitive
        // (E15-3 seam — the persist arms never read a clock themselves).
        let now_rfc3339 = (self.inner.clock)();
        let db = Arc::clone(&self.inner.db);
        let on_commit = self
            .inner
            .on_commit
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let op = operation;
        let mut value_for_db = value.take();
        let sha_for_db = value_sha256;
        let result = tokio::task::spawn_blocking(move || {
            let out = Self::durable_apply(
                &db,
                &op,
                value_for_db.as_deref(),
                &sha_for_db,
                committed_in_epoch,
                &now_rfc3339,
                on_commit.as_deref(),
            );
            if let Some(mut v) = value_for_db.take() {
                v.zeroize();
            }
            out
        })
        .await;

        let state = match result {
            Ok(Ok(outcome)) => outcome,
            Ok(Err(state)) => *state,
            Err(join_err) => OpState::Failed {
                reason: format!("save worker panicked: {join_err}"),
            },
        };

        // Post-commit/pre-ack boundary: if this is an Applied state,
        // the commit is durable but the registry (and any ack) is not
        // yet updated — the exact cancellation window the contract
        // names. A dropped caller here reconciles by replay.
        let is_applied = matches!(state, OpState::Applied(_));
        if is_applied {
            self.run_hooks(HookPoint::PostCommitPreAck, operation_id)
                .await;
        }
        self.settle(operation_id, state, None).await;
    }

    /// Fence/admission state for one save against the CURRENT registry:
    /// `None` = proceed; `Some(state)` = settle with that state.
    ///
    /// ONE shared rule for both the initial pass and the authoritative
    /// admission-time re-check in `execute_save` (R3 repair P-2): a
    /// session that went away mid-flight refuses; an operation that
    /// already committed in this epoch is NEVER fenced as "not yet
    /// committed" (its re-drive reconciles the durable receipt);
    /// otherwise a newer REGISTERED sequence in the same
    /// session+recording+incarnation+target fences this operation as
    /// Stale — a delayed older save can never displace newest work.
    fn fence_state(
        registry: &Registry,
        app_epoch: &Uuid,
        operation: &EditOperation,
        key: &TargetKey,
        committed_in_epoch: bool,
    ) -> Option<OpState> {
        let record = registry.sessions.get(&operation.session_id);
        let live = match record {
            None => None,
            Some(r) if r.retired.is_some() || r.epoch != *app_epoch => None,
            Some(_) => Some(()),
        };
        if live.is_none() {
            // Session went away/retired mid-flight: record refusal.
            return Some(OpState::Refused {
                reason: "session retired or epoch ended before the save".into(),
            });
        }
        if committed_in_epoch {
            // A committed operation is NOT "not yet committed": the
            // fence never applies to it. Its re-drive reconciles the
            // DURABLE receipt (replay, or a precise refusal when the
            // recording was purged/reincarnated or the receipt lost).
            return None;
        }
        let highwater = registry.highwater.get(key).copied().unwrap_or(0);
        if operation.sequence < highwater {
            Some(OpState::Stale { highwater })
        } else {
            None
        }
    }

    /// The synchronous durable core: receipt reconciliation, expected-
    /// identity verification, the production editor primitive and the
    /// receipt INSERT — all in ONE caller-owned IMMEDIATE transaction.
    fn durable_apply(
        db: &Arc<medical_db::Database>,
        operation: &EditOperation,
        value: Option<&str>,
        value_sha256: &str,
        committed_in_epoch: bool,
        now_rfc3339: &str,
        on_commit: Option<&(dyn Fn(&str) + Send + Sync)>,
    ) -> Result<OpState, Box<OpState>> {
        let conn = match db.conn() {
            Ok(c) => c,
            Err(e) => {
                return Err(Box::new(OpState::Failed {
                    reason: format!("pool: {e}"),
                }));
            }
        };
        let tx = match medical_db::unchecked_transaction_immediate(&conn) {
            Ok(tx) => tx,
            Err(e) => {
                return Err(Box::new(OpState::Failed {
                    reason: format!("begin: {e}"),
                }));
            }
        };

        // 1. Durable receipt reconciliation FIRST (after session auth,
        //    which the caller did). An exact prior commit replays its
        //    original receipt with NO second write — using the retained
        //    `value_sha256` even after the plaintext body was zeroized.
        match EditReceiptRepo::find_by_operation_id(&tx, &operation.operation_id) {
            Ok(Some(stored)) => {
                let candidate = EditReceipt {
                    operation: *operation,
                    value_digest: value_sha256.to_owned(),
                    result_generation: stored.result_generation,
                    outcome: ReceiptOutcome::Applied,
                };
                match stored.matches(&candidate) {
                    Ok(()) => {
                        // Exact replay: return the ORIGINAL receipt —
                        // no text rewrite, no identity advance, no
                        // duplicate training, even after later commits.
                        let receipt = EditReceipt {
                            operation: *operation,
                            value_digest: stored.value_digest.clone(),
                            result_generation: stored.result_generation,
                            outcome: stored.outcome,
                        };
                        return Ok(replay_state(&stored, receipt));
                    }
                    Err(ContentEditError::DuplicateMismatch(_, members)) => {
                        return Ok(OpState::Refused {
                            reason: format!(
                                "same operation UUID with a different envelope \
                                 ({members:?}); refusing"
                            ),
                        });
                    }
                    Err(e) => {
                        return Err(Box::new(OpState::Failed {
                            reason: format!("receipt read: {e}"),
                        }));
                    }
                }
            }
            Ok(None) => {}
            Err(e) => {
                return Err(Box::new(OpState::Failed {
                    reason: format!("receipt read: {e}"),
                }));
            }
        }

        // 2. Incarnation + expected-identity verification against the
        //    live identity, INSIDE the transaction. A different writer
        //    having moved the identity is a CONFLICT — the expected
        //    identity is never silently refreshed inside the comparison.
        let expected = FieldMutationIdentity {
            recording_id: operation.recording_id,
            incarnation: operation.incarnation,
            field: operation.field,
            generation: operation.expected_generation,
        };
        match ContentIdentityRepo::verify_in_tx(&tx, &expected) {
            Ok(_) => {
                // A committed operation whose receipt row is GONE while
                // the identity still verifies exactly: the anchor for a
                // replay was lost (manual row removal). NEVER rewrite the
                // text or advance the identity for work that already
                // committed — refuse loudly so an operator can look.
                if committed_in_epoch {
                    return Ok(OpState::Refused {
                        reason: format!(
                            "operation {} committed in this epoch but its durable receipt \
                             is missing while the identity still verifies; refusing rather \
                             than rewriting text or advancing the identity",
                            operation.operation_id
                        ),
                    });
                }
            }
            Err(medical_db::DbError::Identity(
                medical_db::content_identity::ContentIdentityError::Mismatch {
                    expected_incarnation,
                    stored_incarnation,
                    ..
                },
            )) if expected_incarnation != stored_incarnation => {
                // Purged-and-reinserted recording: the stored identity is
                // a DIFFERENT incarnation. The envelope targets a dead
                // object — it can neither conflict-resolve (there is no
                // coherent re-read of the old incarnation) nor apply.
                // Refuse; the receipt is gone with the row, so replay is
                // impossible too.
                return Ok(OpState::Refused {
                    reason: format!(
                        "recording {} was purged and reinserted — a new incarnation \
                         (envelope incarnation {expected_incarnation}, stored \
                         {stored_incarnation}); the old operation can never apply",
                        operation.recording_id
                    ),
                });
            }
            Err(medical_db::DbError::Identity(
                medical_db::content_identity::ContentIdentityError::Mismatch {
                    stored_generation,
                    ..
                },
            )) => {
                return Ok(OpState::Conflict {
                    current_generation: stored_generation,
                });
            }
            Err(medical_db::DbError::Identity(
                medical_db::content_identity::ContentIdentityError::Missing(recording),
            )) => {
                // Purged-and-reinserted (or never-existed) recording:
                // the incarnation in the envelope can never be trusted
                // against this store. Refuse; anti-replay survives the
                // cascade because the receipt is gone with the row and
                // the new incarnation mismatches the envelope.
                return Ok(OpState::Refused {
                    reason: format!(
                        "recording {recording} has no identity in this store; \
                         a reinserted recording is a new incarnation"
                    ),
                });
            }
            Err(e) => {
                return Err(Box::new(OpState::Failed {
                    reason: format!("identity verify: {e}"),
                }));
            }
        }

        // 3. The production editor primitive — the SAME in-transaction
        //    core the legacy wrapper uses (six columns + logical
        //    synopsis with original caps/clear/sibling semantics).
        let Some(value) = value else {
            return Ok(OpState::Refused {
                reason: format!(
                    "operation {} has no retained payload; cannot apply",
                    operation.operation_id
                ),
            });
        };
        let owned_value = if value.is_empty() {
            None
        } else {
            Some(value.to_owned())
        };
        let apply = match operation.field.column() {
            Some(_) => persist_edited_field_in_tx(
                &tx,
                &operation.recording_id,
                operation.field.as_str(),
                owned_value.as_deref(),
                now_rfc3339,
            ),
            None => persist_synopsis_in_tx(
                &tx,
                &operation.recording_id,
                owned_value.as_deref(),
                now_rfc3339,
            ),
        };
        if let Err(e) = apply {
            // Atomic rollback of text+metadata+LWW+identity; retryable.
            return Err(Box::new(OpState::Failed {
                reason: format!("editor primitive: {e}"),
            }));
        }

        // 4. Receipt INSERT in the SAME transaction.
        let receipt = EditReceipt {
            operation: *operation,
            value_digest: value_sha256.to_owned(),
            result_generation: operation.expected_generation + 1,
            outcome: ReceiptOutcome::Applied,
        };
        if let Err(e) = EditReceiptRepo::insert_in_tx(&tx, &receipt) {
            return Err(Box::new(OpState::Failed {
                reason: format!("receipt insert: {e}"),
            }));
        }

        // 5. Commit — text, transcript evidence, LWW, identity and
        //    receipt land together or not at all.
        if let Err(e) = tx.commit() {
            return Err(Box::new(OpState::Failed {
                reason: format!("commit: {e}"),
            }));
        }

        // 5b. Post-commit SSE broadcast for paired Office Server clients.
        //     Fires strictly after tx.commit() succeeds and ONLY on real first
        //     commits (replays returned at step 1, conflicts/refusals earlier).
        if let Some(cb) = on_commit {
            cb(&operation.recording_id.to_string());
        }

        // 6. First-commit-only training capture (opt-in/best-effort,
        //    exactly the legacy hook's shape). The replay path returned
        //    at step 1, so this can never run twice for one operation.
        //    Best-effort: a failure here never fails the durable save.
        if operation.field == ContentField::SoapNote {
            // First-commit-only training capture. Runs on THIS
            // connection (the transaction is committed and the
            // checkout is still held — a second pool checkout would
            // deadlock the size-1 in-memory pools used in tests).
            // Best-effort by contract: failures never fail the save,
            // and the replay path returned at step 1, so this runs
            // exactly once per operation.
            let enabled = medical_db::settings::SettingsRepo::load_config(&conn)
                .unwrap_or_default()
                .capture_for_training;
            if enabled
                && let Ok(Some(g)) = medical_db::generations::GenerationsRepo::update_final_text(
                    &conn,
                    operation.recording_id,
                    "soap",
                    value,
                )
            {
                crate::commands::generation::soap::spawn_edit_distance_task(
                    std::sync::Arc::clone(db),
                    g.id,
                    g.draft_text.clone(),
                    value.to_owned(),
                );
            }
        }

        Ok(OpState::Applied(receipt))
    }

    /// Record a terminal (or retryable `Failed`) state and wake every waiter.
    /// Terminal entries (`Applied`, `Stale`, `Conflict`, `Refused`) zeroize
    /// and clear their plaintext `value` (retaining `value_sha256` for
    /// duplicate checks and receipt replay), and finished `worker_handle`s
    /// are dropped so neither PHI nor task handles accumulate over long
    /// sessions. Retryable `Failed` entries retain `value` for in-process
    /// retry.
    async fn settle(&self, operation_id: Uuid, state: OpState, _keep: Option<()>) {
        let completion = {
            let mut registry = self.inner.registry.lock().await;
            let (key, sequence, is_applied, is_settled_clean) = {
                let Some(entry) = registry.ops.get_mut(&operation_id) else {
                    return;
                };
                if matches!(entry.state, OpState::Applied(_))
                    && !matches!(state, OpState::Applied(_))
                {
                    // Never overwrite a durable outcome with a weaker one
                    // (a duplicate worker raced this entry).
                } else {
                    entry.state = state;
                }
                let is_applied = matches!(entry.state, OpState::Applied(_));
                if is_applied {
                    // Sticky for the whole epoch: later saves of this
                    // operation are durable-receipt reconciliations.
                    entry.committed_in_epoch = true;
                }
                let is_settled_clean =
                    matches!(entry.state, OpState::Applied(_) | OpState::Stale { .. });
                let is_terminal_value = matches!(
                    entry.state,
                    OpState::Applied(_)
                        | OpState::Stale { .. }
                        | OpState::Conflict { .. }
                        | OpState::Refused { .. }
                );
                if is_terminal_value && let Some(mut v) = entry.value.take() {
                    v.zeroize();
                }
                // Drop the finished worker handle on settle (the task calling
                // `settle` is about to exit; dropping a JoinHandle never aborts).
                drop(entry.worker_handle.take());
                let key = TargetKey {
                    session_id: entry.operation.session_id,
                    recording_id: entry.operation.recording_id,
                    incarnation: entry.operation.incarnation,
                    field: entry.operation.field,
                };
                (key, entry.operation.sequence, is_applied, is_settled_clean)
            };
            if is_applied {
                registry
                    .max_applied_seq
                    .entry(key)
                    .and_modify(|max| *max = (*max).max(sequence))
                    .or_insert(sequence);
            }
            if is_settled_clean {
                registry.non_settled_ops.remove(&operation_id);
            } else {
                registry.non_settled_ops.insert(operation_id);
            }
            registry
                .ops
                .get_mut(&operation_id)
                .and_then(|entry| entry.completion.take())
        };
        if let Some(tx) = completion {
            let _ = tx.send(true);
        }
    }

    /// Cancellation-safe flush (callable core; NO terminal exit here).
    /// Drives every unresolved operation of the session (or, with
    /// `None`, the whole epoch) through its owned worker and returns an
    /// exact finite report. Work is snapshotted, never taken: pending
    /// values and worker handles remain in the registry afterwards.
    #[allow(dead_code)]
    pub async fn flush(&self, ctx: &TrustedContext, session: Option<Uuid>) -> FlushReport {
        // Authenticate when session-scoped; the epoch-wide flush is the
        // terminal-path core (Stage16 wires it to close/quit/restart).
        if let Some(session_id) = session {
            let registry = self.inner.registry.lock().await;
            if let Err(e) = self.authenticate(&registry, ctx, &session_id, None) {
                // Truthful finite refusal (contract §4 / E15-5/6, R3
                // repair P-3): a context that failed authentication is
                // told the flush was REFUSED — never a default empty
                // report whose `all_settled` would claim this session's
                // unresolved work settled. No work is driven and no
                // protected operation keys are leaked to the untrusted
                // context; a same-process retry with the authentic
                // context flushes normally (the report carries only the
                // refusal, and the caller already knows its own
                // session id and label).
                return FlushReport {
                    refused: Some(format!("flush refused before any work was driven: {e}")),
                    ..FlushReport::default()
                };
            }
        }

        // Snapshot the work.
        let work: Vec<(Uuid, OpState)> = {
            let registry = self.inner.registry.lock().await;
            registry
                .ops
                .iter()
                .filter(|(_, e)| session.is_none() || e.operation.session_id == session.unwrap())
                .map(|(id, e)| (*id, e.state.clone()))
                .collect()
        };

        let mut report = FlushReport::default();
        let mut to_drive = Vec::new();
        for (id, state) in work {
            match state {
                OpState::Applied(_) => report.committed.push(format!("op:{id}")),
                OpState::Stale { .. } => report.stale.push(format!("op:{id}")),
                OpState::Conflict { .. } => report.conflicting.push(format!("op:{id}")),
                OpState::Failed { .. } => {
                    // Retryable: drive it again through its worker.
                    to_drive.push(id);
                }
                OpState::Refused { .. } => {
                    // Terminal refusal — counted under failed (the work
                    // was refused; it is not uncertain).
                    report.failed.push(format!("op:{id}"));
                }
                OpState::Pending | OpState::InFlight => to_drive.push(id),
            }
        }

        // Drive each unresolved op through the owned save path and
        // await its terminal outcome. A failed retry stays failed in
        // the report — flush never claims success over a failed leg.
        for id in to_drive {
            let outcome = self.save_operation(ctx, &id).await;
            match outcome {
                Ok(SaveOutcome::Applied(_)) => report.committed.push(format!("op:{id}")),
                Ok(SaveOutcome::Replayed(_)) => report.replayed.push(format!("op:{id}")),
                Ok(SaveOutcome::Stale { .. }) => report.stale.push(format!("op:{id}")),
                Ok(SaveOutcome::Conflict { .. }) => report.conflicting.push(format!("op:{id}")),
                Ok(SaveOutcome::Failed { .. }) | Ok(SaveOutcome::Refused(_)) => {
                    report.failed.push(format!("op:{id}"))
                }
                Err(_) => report.uncertain.push(format!("op:{id}")),
            }
        }
        report
    }

    /// Store a failed-to-persist draft in bounded process-owned retry memory.
    /// If the STORED map is full, the new draft is refused. Reservations do
    /// NOT count against this store: the producer already reserved its slot
    /// before inference, and its own reservation guard releases exactly once
    /// on drop. Storing must never release a reservation (which would double-
    /// release with the guard and silently consume another producer's slot).
    #[allow(dead_code)]
    pub fn check_retry_capacity(&self) -> Result<(), String> {
        let state = self.inner.retry_state.lock().unwrap();
        if state.drafts.len() >= MAX_RETRY_DRAFTS {
            return Err(format!(
                "retry memory full ({}/{MAX_RETRY_DRAFTS}); \
                 resolve pending drafts or wait for retry",
                state.drafts.len()
            ));
        }
        Ok(())
    }

    /// Number of unresolved retry drafts.
    #[allow(dead_code)]
    pub fn retry_draft_count(&self) -> usize {
        self.inner.retry_state.lock().unwrap().drafts.len()
    }

    /// Has any unresolved retry draft?
    #[allow(dead_code)]
    pub fn has_retry_drafts(&self) -> bool {
        !self.inner.retry_state.lock().unwrap().drafts.is_empty()
    }

    /// Explicitly discard an unpersisted retry draft by `job_id` (#9.1),
    /// zeroizing its PHI on drop. Returns `true` if an entry was removed.
    pub fn discard_retry_draft(&self, job_id: Uuid) -> bool {
        let removed = self
            .inner
            .retry_state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .drafts
            .remove(&job_id)
            .is_some();
        if removed {
            tracing::info!(
                job_id = %job_id,
                "edit_coordinator: discarded retry draft from process memory"
            );
        }
        removed
    }

    /// Evict any in-memory retry drafts belonging to permanently purged
    /// recordings. Returns the number of evicted entries.
    ///
    /// Called immediately after permanent purge commits (`purge_trash_now`,
    /// `retention_sweep_tick`) so purged PHI is not retained in RAM and
    /// unpersisted drafts for gone recordings cannot deadlock close/quit/restart
    /// barriers. Async callers MUST also invoke
    /// [`Self::evict_purged_edit_operations`] to evict unsettled edit
    /// operations from the async registry.
    pub fn evict_purged_recordings(&self, purged_ids: &[Uuid]) -> usize {
        if purged_ids.is_empty() {
            return 0;
        }
        let mut state = self.inner.retry_state.lock().unwrap();
        let before = state.drafts.len();
        state
            .drafts
            .retain(|_, draft| !purged_ids.contains(&draft.recording_id));
        let evicted = before - state.drafts.len();
        if evicted > 0 {
            tracing::info!(
                evicted,
                "edit_coordinator: evicted retry draft(s) for purged recordings"
            );
        }
        evicted
    }

    /// Evict all in-memory edit operations and per-recording tracking state
    /// belonging to permanently purged recordings from the async registry and
    /// admission maps (#28.1).
    ///
    /// Dropping removed [`OpEntry`] values runs `OpEntry::drop`, zeroizing any
    /// retained plaintext PHI in `Pending`/`Failed` operations and closing any
    /// in-flight completion channel. Removing their IDs from `non_settled_ops`
    /// ensures `has_unsettled` / `prepare_exit` / `commit_frontier` cannot
    /// permanently deadlock Quit, Window Close, or Update Restart after a
    /// recording with unsettled edit operations is permanently purged.
    ///
    /// Called immediately after permanent purge commits from both
    /// `purge_trash_now` and the async post-tick block in `sweeps.rs`,
    /// alongside [`Self::evict_purged_recordings`] and
    /// `clear_pending_edit_for_purged`. Returns the number of evicted edit
    /// operations.
    pub async fn evict_purged_edit_operations(&self, purged_ids: &[Uuid]) -> usize {
        if purged_ids.is_empty() {
            return 0;
        }
        let purged_set: HashSet<Uuid> = purged_ids.iter().copied().collect();

        let evicted_ops = {
            let mut registry = self.inner.registry.lock().await;
            let mut evicted_op_ids = HashSet::new();
            registry.ops.retain(|op_id, entry| {
                if purged_set.contains(&entry.operation.recording_id) {
                    evicted_op_ids.insert(*op_id);
                    false
                } else {
                    true
                }
            });
            if !evicted_op_ids.is_empty() {
                registry
                    .non_settled_ops
                    .retain(|op_id| !evicted_op_ids.contains(op_id));
            }
            registry
                .highwater
                .retain(|key, _| !purged_set.contains(&key.recording_id));
            registry
                .target_sequences
                .retain(|key, _| !purged_set.contains(&key.recording_id));
            registry
                .max_applied_seq
                .retain(|key, _| !purged_set.contains(&key.recording_id));
            evicted_op_ids.len()
        };

        // Prune per-recording admission entries outside the registry lock to
        // preserve lock discipline. Any in-flight worker holding a cloned Arc
        // keeps its mutex alive until completion.
        {
            let mut admissions = self.inner.admissions.lock().unwrap();
            admissions.retain(|key, _| !purged_set.contains(&key.recording_id));
        }
        {
            let mut shared = self.inner.shared_admissions.lock().unwrap();
            shared.retain(|key, _| !purged_set.contains(&key.recording_id));
        }

        if evicted_ops > 0 {
            tracing::info!(
                evicted = evicted_ops,
                "edit_coordinator: evicted edit operation(s) for purged recordings"
            );
        }
        evicted_ops
    }

    /// Retry preservation of an in-memory draft by job_id.
    /// On success, the draft is persisted to the DB and removed from memory.
    /// If the target recording is confirmed permanently purged (absent from
    /// `recordings` and recorded in `purged_recordings`), the draft is evicted
    /// from memory rather than deadlocking close/quit/restart barriers forever.
    /// If the target recording is in Trash (`deleted_at IS NOT NULL`) or has
    /// been purged and reinserted under a superseded incarnation (#9.1), the
    /// draft is refused (never inserted onto a trashed or replacement row) and
    /// evicted from memory so `persist_all_retry_drafts()` cannot deadlock
    /// Quit/Close/Restart.
    /// On any transient DB error, the draft stays in memory and the error is
    /// returned.
    /// C6: NEVER remove the entry before the await — cancellation during
    /// `spawn_blocking` would lose the only copy. Clone for the worker,
    /// remove only after durable commit or confirmed terminal lifecycle state.
    pub async fn retry_preserve_draft(&self, job_id: Uuid) -> Result<(), String> {
        enum RetryPersistOutcome {
            Persisted,
            EvictedDiscarded,
            EvictedPurged,
            EvictedNotActive,
            EvictedSupersededIncarnation(String),
        }

        let draft = {
            let state = self
                .inner
                .retry_state
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            state
                .drafts
                .get(&job_id)
                .cloned()
                .ok_or_else(|| format!("job {job_id} not found in retry memory"))?
        };

        let db = self.inner.db.clone();
        let inner = Arc::clone(&self.inner);
        let draft_for_worker = draft.clone();

        let result = tokio::task::spawn_blocking(move || -> Result<RetryPersistOutcome, String> {
            let conn = db.conn().map_err(|e| format!("DB pool: {e}"))?;
            let cr = ConflictReason::from_str_exact(&draft_for_worker.conflict_reason)
                .unwrap_or(ConflictReason::TargetModifiedSinceStart);

            let new_draft = NewGeneratedDraft {
                job_id: draft_for_worker.job_id,
                recording_id: draft_for_worker.recording_id,
                incarnation: draft_for_worker.incarnation,
                field: draft_for_worker.field,
                doc_type: draft_for_worker.doc_type.clone(),
                body: draft_for_worker.body.clone(),
                bound_metadata_json: draft_for_worker.bound_metadata_json.clone(),
                captured_target_generation: draft_for_worker.captured_target_generation,
                captured_inputs_json: draft_for_worker.captured_inputs_json.clone(),
                observed_target_generation: draft_for_worker.observed_target_generation,
                provider_name: draft_for_worker.provider_name.clone(),
                model_name: draft_for_worker.model_name.clone(),
                conflict_reason: cr,
                created_at: chrono::DateTime::parse_from_rfc3339(&draft_for_worker.created_at)
                    .map(|dt| dt.with_timezone(&chrono::Utc))
                    .unwrap_or_else(|_| chrono::Utc::now()),
            };

            let tx = medical_db::unchecked_transaction_immediate(&conn)
                .map_err(|e| format!("begin: {e}"))?;

            // #9.1: require `deleted_at IS NULL` before inserting a draft.
            // A soft-deleted (Trash) row must never receive a ghost conflict
            // draft, and a permanently purged row must evict cleanly.
            let rec_id = new_draft.recording_id.to_string();
            let active_row: Option<bool> = match tx.query_row(
                "SELECT deleted_at IS NULL FROM recordings WHERE id = ?1",
                [&rec_id],
                |r| r.get(0),
            ) {
                Ok(is_active) => Some(is_active),
                Err(rusqlite::Error::QueryReturnedNoRows) => None,
                Err(e) => return Err(format!("recording active check: {e}")),
            };

            match active_row {
                Some(false) => {
                    let _ = tx.rollback();
                    #[cfg(test)]
                    Self::maybe_pause_retry_persist(
                        &inner,
                        RetryPersistPausePoint::BeforeTerminalEviction,
                    );
                    // #138.2: remove inside `spawn_blocking` so outer timeout
                    // cancellation can never strand a terminally evicted draft.
                    inner
                        .retry_state
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .drafts
                        .remove(&job_id);
                    return Ok(RetryPersistOutcome::EvictedNotActive);
                }
                None => {
                    let exists_in_purged: bool = tx
                        .query_row(
                            "SELECT EXISTS(SELECT 1 FROM purged_recordings WHERE id = ?1)",
                            [&rec_id],
                            |r| r.get(0),
                        )
                        .unwrap_or(false);
                    let _ = tx.rollback();
                    if exists_in_purged {
                        #[cfg(test)]
                        Self::maybe_pause_retry_persist(
                            &inner,
                            RetryPersistPausePoint::BeforeTerminalEviction,
                        );
                        inner
                            .retry_state
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .drafts
                            .remove(&job_id);
                        return Ok(RetryPersistOutcome::EvictedPurged);
                    }
                    return Err(format!("recording {} not found", new_draft.recording_id));
                }
                Some(true) => {}
            }

            // Lifecycle (R4 / #9.1): validate the LIVE incarnation inside the
            // same admitted INSERT transaction. A purged-and-reinserted
            // recording (same UUID, new incarnation) must refuse AND evict the
            // stale candidate rather than attaching stale output or deadlocking
            // Quit/Close/Restart forever.
            let live = ContentIdentityRepo::snapshot(&tx, &new_draft.recording_id)
                .map_err(|e| format!("identity read: {e}"))?;
            if live.incarnation != new_draft.incarnation {
                let _ = tx.rollback();
                #[cfg(test)]
                Self::maybe_pause_retry_persist(
                    &inner,
                    RetryPersistPausePoint::BeforeTerminalEviction,
                );
                inner
                    .retry_state
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .drafts
                    .remove(&job_id);
                return Ok(RetryPersistOutcome::EvictedSupersededIncarnation(format!(
                    "recording {} was purged and reinserted — a new incarnation ({}) \
                     cannot bind this draft (incarnation {}); evicted stale output",
                    new_draft.recording_id, live.incarnation, new_draft.incarnation
                )));
            }

            GeneratedDraftsRepo::insert_in_tx(&tx, &new_draft)
                .map_err(|e| format!("insert: {e}"))?;

            #[cfg(test)]
            Self::maybe_pause_retry_persist(&inner, RetryPersistPausePoint::BeforeCommitLock);

            // Hold the strictly-leaf `retry_state` mutex atomically across the
            // final presence check, `tx.commit()`, and `drafts.remove(&job_id)`:
            // - #138.3: closes the TOCTOU window where a concurrent
            //   `discard_retry_draft(job_id)` could return `true` right before
            //   `tx.commit()` persisted the discarded draft anyway.
            // - #138.2: removes `job_id` inside the un-cancellable blocking task
            //   immediately after `tx.commit()` so outer timeout cancellation
            //   can never leave a committed draft duplicated in `retry_state`.
            // Lock ordering: `retry_state` is strictly a leaf lock (never
            // acquires DB connections or any other mutex), so acquiring it
            // inside the DB transaction cannot deadlock.
            let mut retry_state = inner.retry_state.lock().unwrap_or_else(|e| e.into_inner());
            if !retry_state.drafts.contains_key(&job_id) {
                drop(retry_state);
                let _ = tx.rollback();
                return Ok(RetryPersistOutcome::EvictedDiscarded);
            }

            #[cfg(test)]
            Self::maybe_pause_retry_persist(
                &inner,
                RetryPersistPausePoint::InsideCommitLockBeforeCommit,
            );

            tx.commit().map_err(|e| format!("commit: {e}"))?;
            retry_state.drafts.remove(&job_id);
            drop(retry_state);
            Ok(RetryPersistOutcome::Persisted)
        })
        .await;

        match result {
            Ok(Ok(RetryPersistOutcome::Persisted)) => Ok(()),
            Ok(Ok(RetryPersistOutcome::EvictedDiscarded)) => {
                tracing::info!(
                    recording_id = %draft.recording_id,
                    job_id = %job_id,
                    "edit_coordinator: aborted retry persist because draft was discarded"
                );
                Err(format!("draft for job {job_id} was discarded"))
            }
            Ok(Ok(RetryPersistOutcome::EvictedPurged)) => {
                tracing::info!(
                    recording_id = %draft.recording_id,
                    "edit_coordinator: evicted retry draft for permanently purged recording"
                );
                Ok(())
            }
            Ok(Ok(RetryPersistOutcome::EvictedNotActive)) => {
                tracing::info!(
                    recording_id = %draft.recording_id,
                    job_id = %job_id,
                    "edit_coordinator: evicted retry draft for trashed (non-active) recording"
                );
                Err(format!(
                    "recording {} is in Trash; draft cannot be persisted onto a trashed recording",
                    draft.recording_id
                ))
            }
            Ok(Ok(RetryPersistOutcome::EvictedSupersededIncarnation(reason))) => {
                tracing::info!(
                    recording_id = %draft.recording_id,
                    job_id = %job_id,
                    "edit_coordinator: evicted retry draft with superseded incarnation"
                );
                Err(reason)
            }
            Ok(Err(e)) => {
                // Draft stays in memory on transient failure (never removed).
                Err(e)
            }
            Err(e) => {
                // Draft stays in memory on panic/cancellation (never removed).
                Err(format!("task panicked: {e}"))
            }
        }
    }

    #[cfg(test)]
    fn maybe_pause_retry_persist(inner: &Inner, point: RetryPersistPausePoint) {
        let pause = {
            let mut slot = inner
                .retry_persist_pause
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if slot.as_ref().is_some_and(|(p, _)| *p == point) {
                slot.take().map(|(_, pause)| pause)
            } else {
                None
            }
        };
        if let Some(pause) = pause {
            let _ = pause.entered.send(());
            let _ = pause.release.recv();
        }
    }

    #[cfg(test)]
    pub(crate) fn pause_next_retry_persist(
        &self,
        point: RetryPersistPausePoint,
    ) -> (
        std::sync::mpsc::Receiver<()>,
        std::sync::mpsc::SyncSender<()>,
    ) {
        let (entered_tx, entered_rx) = std::sync::mpsc::sync_channel(1);
        let (release_tx, release_rx) = std::sync::mpsc::sync_channel(1);
        *self
            .inner
            .retry_persist_pause
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some((
            point,
            TestBlockingPause {
                entered: entered_tx,
                release: release_rx,
            },
        ));
        (entered_rx, release_tx)
    }

    /// Store a draft into process-owned retry memory (E2 preservation-failure
    /// recovery). Returns an error if the conflict reason is a terminal
    /// lifecycle refusal (`"not_active"`, `"incarnation"`) or if retry memory
    /// is at capacity.
    #[allow(dead_code, clippy::too_many_arguments)]
    pub fn store_retry_draft(
        &self,
        job_id: Uuid,
        recording_id: Uuid,
        incarnation: Uuid,
        field: ContentField,
        doc_type: &str,
        body: &str,
        bound_metadata_json: &str,
        captured_target_generation: i64,
        captured_inputs_json: &str,
        provider_name: &str,
        model_name: &str,
        conflict_reason: &str,
        last_error: &str,
    ) -> Result<(), String> {
        if crate::commands::generation::e2_publish::ProducerPublishOutcome::is_terminal_lifecycle_reason(
            conflict_reason,
        ) {
            return Err(format!(
                "terminal lifecycle refusal ({conflict_reason}) is not retryable"
            ));
        }
        let mut state = self.inner.retry_state.lock().unwrap();
        // C2 (R4): capacity here is the STORED map only. The producer already
        // reserved its slot BEFORE inference, so its reservation is not an
        // additional occupant; requiring a free reservation slot here would
        // refuse the producer's own 64th-slot conversion and drop its output.
        // The reservation is released exactly once by its own guard on drop —
        // storing must NOT release one (that would double-release and consume
        // another producer's slot).
        if state.drafts.len() >= MAX_RETRY_DRAFTS {
            return Err("retry draft memory at capacity; save and retry later".into());
        }
        let draft = RetryDraft {
            job_id,
            recording_id,
            incarnation,
            field,
            doc_type: doc_type.to_string(),
            body: body.to_string(),
            bound_metadata_json: bound_metadata_json.to_string(),
            captured_target_generation,
            captured_inputs_json: captured_inputs_json.to_string(),
            observed_target_generation: captured_target_generation,
            provider_name: provider_name.to_string(),
            model_name: model_name.to_string(),
            conflict_reason: conflict_reason.to_string(),
            last_error: last_error.to_string(),
            created_at: chrono::Utc::now().to_rfc3339(),
        };
        state.drafts.insert(draft.job_id, draft);
        drop(state);
        Ok(())
    }

    /// Return a copy of all current retry drafts for diagnostics/tests.
    #[allow(dead_code)]
    pub fn list_retry_drafts(&self) -> Vec<RetryDraft> {
        self.inner
            .retry_state
            .lock()
            .unwrap()
            .drafts
            .values()
            .cloned()
            .collect()
    }

    /// Return lightweight summaries of retry drafts for ONE recording (#9.9),
    /// computing the 160-char preview under the lock without cloning full
    /// bodies or `bound_metadata_json` across unrelated recordings.
    pub fn list_retry_drafts_for_recording(&self, recording_id: Uuid) -> Vec<RetryDraftSummary> {
        self.inner
            .retry_state
            .lock()
            .unwrap()
            .drafts
            .values()
            .filter(|entry| entry.recording_id == recording_id)
            .map(|entry| RetryDraftSummary {
                job_id: entry.job_id,
                recording_id: entry.recording_id,
                field: entry.field,
                doc_type: entry.doc_type.clone(),
                body_preview: retry_body_preview(&entry.body),
                conflict_reason: entry.conflict_reason.clone(),
                created_at: entry.created_at.clone(),
                captured_target_generation: entry.captured_target_generation,
                observed_target_generation: entry.observed_target_generation,
                provider_name: entry.provider_name.clone(),
                model_name: entry.model_name.clone(),
            })
            .collect()
    }

    /// Try to persist all retry drafts (called during shutdown barrier).
    ///
    /// Stage17 R3 (C2): loops the LIVE map — each pass re-snapshots the
    /// keys, so a producer that enqueues a new unpersisted draft mid-pass
    /// is picked up by the next one — until the map is empty or a full
    /// pass persists nothing (a durably failing leg). Bounded to four
    /// passes so an adversarial arrival stream cannot spin the close
    /// barrier forever. Returns the number that remain unpersisted in the
    /// LIVE map (never a stale snapshot count).
    #[allow(dead_code)]
    pub async fn persist_all_retry_drafts(&self) -> usize {
        const MAX_PASSES: usize = 4;
        for _pass in 0..MAX_PASSES {
            let (ids, publish_res) = {
                let state = self
                    .inner
                    .retry_state
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                (
                    state.drafts.keys().copied().collect::<Vec<_>>(),
                    state.outstanding_publish_reservations(),
                )
            };
            if ids.is_empty() {
                // C2 (R4): an EMPTY map is NOT completion while active
                // post-inference publish tasks still hold reservations — their
                // output is not yet durable, so the barrier must hold.
                // Cancellable pre-inference reservations do not block exit.
                return publish_res;
            }
            let mut progressed = false;
            for id in &ids {
                let res = self.retry_preserve_draft(*id).await;
                let removed = !self
                    .inner
                    .retry_state
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .drafts
                    .contains_key(id);
                if res.is_ok() || removed {
                    progressed = true;
                }
            }
            let remaining = {
                let state = self
                    .inner
                    .retry_state
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                state.drafts.len() + state.outstanding_publish_reservations()
            };
            if remaining == 0 {
                return 0;
            }
            if !progressed {
                // A full pass with zero progress: every remaining leg is
                // failing durably — report the live occupancy, do not spin.
                return remaining;
            }
        }
        let state = self
            .inner
            .retry_state
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        state.drafts.len() + state.outstanding_publish_reservations()
    }

    /// Total number of outstanding capacity reservations (pre-inference +
    /// post-inference publish).
    #[allow(dead_code)]
    pub fn outstanding_reservations(&self) -> usize {
        self.inner.retry_state.lock().unwrap().reservations
    }

    /// Number of outstanding post-inference (active-publish) reservations that
    /// must hold the coordinated exit barrier.
    #[allow(dead_code)]
    pub fn outstanding_publish_reservations(&self) -> usize {
        self.inner
            .retry_state
            .lock()
            .unwrap()
            .outstanding_publish_reservations()
    }

    /// Seal new producer admission for the coordinated exit barrier (C2/R4).
    /// After this, `reserve_retry_capacity*` refuses new producers; the exit
    /// check then refuses while any reservation or retry draft remains.
    #[allow(dead_code)]
    pub fn seal_producer_admission(&self) {
        self.inner
            .retry_state
            .lock()
            .unwrap()
            .producer_admission_sealed = true;
    }

    /// C2 (R5): re-admit new producer starts after a refused/cancelled exit.
    /// `resume_frontier` (abandoning the owned closing attempt) clears this
    /// seal; a genuinely committed exit keeps the process closing so the seal
    /// is moot. Without this inverse, a single refused close/quit/restart
    /// would refuse every later producer for the rest of the session.
    #[allow(dead_code)]
    pub fn unseal_producer_admission(&self) {
        self.inner
            .retry_state
            .lock()
            .unwrap()
            .producer_admission_sealed = false;
    }

    /// Authoritative frontier recheck (C1b/R4): re-scan the backend registry
    /// for unresolved target/input operations AFTER the shared admission is
    /// already held, immediately before the publish transaction. The bounded
    /// rendezvous answer alone can go stale — a session may register a
    /// pending edit after it answered; this recheck (serialized against
    /// registration by the held shared admission) closes that window.
    #[allow(dead_code)]
    pub async fn producer_frontier_recheck(
        &self,
        recording_id: Uuid,
        incarnation: Uuid,
        target_field: ContentField,
        input_fields: &[ContentField],
    ) -> bool {
        let registry = self.inner.registry.lock().await;
        for entry in registry.ops.values() {
            if entry.operation.recording_id != recording_id
                || entry.operation.incarnation != incarnation
            {
                continue;
            }
            let relevant = entry.operation.field == target_field
                || input_fields.contains(&entry.operation.field);
            if relevant && registry.is_entry_unresolved(entry) {
                return false;
            }
        }
        true
    }

    // ── Stage17 R3: shared cross-writer admission (E2 contract §1.2) ──────

    /// Acquire the shared per-recording-field admission used by every
    /// cross-writer (editor save/registration, producer publish, mobile
    /// `document_put`, explicit draft apply). The map lock is held only to
    /// clone the Arc — never across the await.
    async fn acquire_shared_admission(
        &self,
        key: SharedTargetKey,
    ) -> tokio::sync::OwnedMutexGuard<()> {
        let admission = {
            let mut map = self.inner.shared_admissions.lock().unwrap();
            Arc::clone(
                map.entry(key)
                    .or_insert_with(|| Arc::new(AsyncMutex::new(()))),
            )
        };
        admission.lock_owned().await
    }

    /// Public producer-facing wrapper: acquire the shared target admission
    /// before the `IMMEDIATE` publish/apply transaction. Callers MUST run
    /// the bounded live-editor rendezvous BEFORE acquiring this.
    pub async fn acquire_producer_admission(
        &self,
        recording_id: Uuid,
        incarnation: Uuid,
        field: ContentField,
    ) -> tokio::sync::OwnedMutexGuard<()> {
        self.acquire_shared_admission(SharedTargetKey {
            recording_id,
            incarnation,
            field,
        })
        .await
    }

    // ── Stage17 R3: pre-inference retry-capacity reservation (C2) ─────────

    /// Reserve one bounded retry-capacity slot BEFORE inference, atomically
    /// checking exit-barrier sealing, stored drafts + active reservations
    /// capacity, and (when `pre_inference` is `true`) marking the reservation
    /// as cancellable pre-inference under ONE mutex (#9.4) so neither a seal
    /// TOCTOU nor a transient spike in `outstanding_publish_reservations()`
    /// can occur.
    pub fn reserve_retry_capacity_with_mode(
        &self,
        pre_inference: bool,
    ) -> Result<RetryReservation, String> {
        let mut state = self.inner.retry_state.lock().unwrap();
        if state.producer_admission_sealed {
            return Err(
                "producer admission is sealed for the exit barrier; no new jobs can start"
                    .to_string(),
            );
        }
        let mem_len = state.drafts.len();
        let reservations = state.reservations;
        if mem_len + reservations >= MAX_RETRY_DRAFTS {
            return Err(format!(
                "retry memory at capacity ({mem_len} stored + {reservations} reserved / \
                 {MAX_RETRY_DRAFTS}); resolve existing drafts before starting new jobs"
            ));
        }
        state.reservations += 1;
        if pre_inference {
            state.pre_inference_reservations += 1;
        }
        Ok(RetryReservation {
            coordinator: self.clone(),
            in_pre_inference: pre_inference,
        })
    }

    /// Reserve one bounded retry-capacity slot BEFORE inference (defaults to
    /// post-inference mode for callers that promote/demote explicitly).
    pub fn reserve_retry_capacity(&self) -> Result<RetryReservation, String> {
        self.reserve_retry_capacity_with_mode(false)
    }

    /// Atomically mark a reservation as pre-inference (used by legacy callers
    /// that call `reserve_retry_capacity()` followed by `mark_pre_inference()`).
    fn add_pre_inference_reservation(&self) {
        let mut state = self.inner.retry_state.lock().unwrap();
        state.pre_inference_reservations = state
            .pre_inference_reservations
            .saturating_add(1)
            .min(state.reservations);
    }

    /// Release one pre-inference sub-counter (when entering publication).
    fn release_pre_inference_reservation(&self) {
        let mut state = self.inner.retry_state.lock().unwrap();
        state.pre_inference_reservations = state.pre_inference_reservations.saturating_sub(1);
    }

    /// Atomically release one reservation (and its pre-inference count when
    /// applicable) on `RetryReservation::drop`.
    fn release_retry_reservation(&self, was_pre_inference: bool) {
        let mut state = self.inner.retry_state.lock().unwrap();
        if was_pre_inference {
            state.pre_inference_reservations = state.pre_inference_reservations.saturating_sub(1);
        }
        state.reservations = state.reservations.saturating_sub(1);
    }

    #[cfg(test)]
    pub(crate) fn pause_next_publication(
        &self,
    ) -> (
        oneshot::Receiver<()>,
        oneshot::Sender<()>,
        oneshot::Receiver<()>,
    ) {
        let (entered_tx, entered) = oneshot::channel();
        let (release, release_rx) = oneshot::channel();
        let (complete_tx, complete) = oneshot::channel();
        *self.inner.publication_pause.lock().unwrap() = Some(TestPublicationPause {
            entered: entered_tx,
            release: release_rx,
            complete: complete_tx,
        });
        (entered, release, complete)
    }
    #[cfg(test)]
    pub(crate) async fn publication_pause_for_test(&self) -> Option<TestPublicationCompletion> {
        let pause = self.inner.publication_pause.lock().unwrap().take();
        if let Some(pause) = pause {
            let _ = pause.entered.send(());
            let _ = pause.release.await;
            Some(TestPublicationCompletion(Some(pause.complete)))
        } else {
            None
        }
    }

    #[cfg(test)]
    pub(crate) fn set_publication_transport(&self, transport: PublicationTransport) {
        *self.inner.publication_transport.lock().unwrap() = Some(transport);
    }

    fn emit_publication(
        &self,
        app: Option<&tauri::AppHandle>,
        event: &str,
        payload: serde_json::Value,
    ) -> bool {
        #[cfg(test)]
        if let Some(transport) = self.inner.publication_transport.lock().unwrap().clone() {
            transport(event, payload);
            return true;
        }
        use tauri::Emitter;
        app.is_some_and(|app| app.emit(event, payload).is_ok())
    }

    // ── Stage17 R3: bounded live-editor publication rendezvous (C1) ───────

    /// Bounded frontier check for a producer publication: run BEFORE the
    /// shared admission/`IMMEDIATE` transaction, outside DB locks.
    ///
    /// Returns `true` (frontier clean) only when (a) the backend registry
    /// has NO unresolved operation on the target or input fields for this
    /// recording/incarnation, and (b) either no live UI session exists in
    /// this app epoch (cleanly retired sessions do not count) or EVERY
    /// live session answered the `producer-publish-rendezvous` event with
    /// a clean frontier inside the bounded window. A dirty answer, a
    /// missing/late answer, or an emit failure classifies the frontier as
    /// dirty-or-uncertain — the caller must retain a draft, never
    /// overwrite.
    pub async fn producer_frontier_check(
        &self,
        app: Option<&tauri::AppHandle>,
        recording_id: Uuid,
        incarnation: Uuid,
        target_field: ContentField,
        input_fields: &[ContentField],
    ) -> PublicationFence {
        let mut fence = PublicationFence::new(self.clone(), app.cloned());
        // 1. Backend registry scan: any unresolved (pending/in-flight/
        //    failed/conflicting) operation on the target or an input field.
        let (dirty_backend, live_sessions): (bool, Vec<Uuid>) = {
            let registry = self.inner.registry.lock().await;
            let mut dirty = false;
            for entry in registry.ops.values() {
                if entry.operation.recording_id != recording_id
                    || entry.operation.incarnation != incarnation
                {
                    continue;
                }
                let relevant = entry.operation.field == target_field
                    || input_fields.contains(&entry.operation.field);
                if relevant && registry.is_entry_unresolved(entry) {
                    dirty = true;
                    break;
                }
            }
            let live: Vec<Uuid> = registry
                .sessions
                .iter()
                .filter(|(_, r)| r.retired.is_none() && r.epoch == self.inner.app_epoch)
                .map(|(id, _)| *id)
                .collect();
            (dirty, live)
        };
        if dirty_backend {
            return fence;
        }
        // No UI session has ever registered in this epoch (or all retired):
        // no webview rendezvous is required (contract §3.2 step 1).
        if live_sessions.is_empty() {
            fence.clean = true;
            return fence;
        }
        // Live sessions exist but this caller cannot reach the frontend
        // (no app handle) — uncertain, fail safe.
        #[cfg(not(test))]
        if app.is_none() {
            return fence;
        }
        #[cfg(test)]
        if app.is_none() && self.inner.publication_transport.lock().unwrap().is_none() {
            return fence;
        }

        // 2. Bounded frontend publication rendezvous.
        let nonce = fence.nonce;
        let collector = Arc::new(StdMutex::new(RendezvousCollector::default()));
        self.inner
            .rendezvous_collectors
            .lock()
            .unwrap()
            .insert(nonce, Arc::clone(&collector));
        let payload = serde_json::json!({
            "nonce": nonce.to_string(),
            "recording_id": recording_id.to_string(),
            "incarnation": incarnation.to_string(),
            "field": target_field.as_str(),
            "input_fields": input_fields.iter().map(|f| f.as_str()).collect::<Vec<_>>(),
        });
        let emitted = self.emit_publication(app, "producer-publish-rendezvous", payload);
        if !emitted {
            self.inner
                .rendezvous_collectors
                .lock()
                .unwrap()
                .remove(&nonce);
            return fence;
        }

        let expected: HashSet<Uuid> = live_sessions.into_iter().collect();
        let deadline = std::time::Instant::now()
            + std::time::Duration::from_millis(PRODUCER_RENDEZVOUS_TIMEOUT_MS);
        // Poll loop (20 ms) rather than a notify chain: bounded, simple,
        // and correct even when an ack races the deadline check.
        loop {
            {
                let collected = collector.lock().unwrap();
                if expected.iter().all(|s| collected.answers.contains_key(s)) {
                    break;
                }
            }
            if std::time::Instant::now() >= deadline {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        let answers = { collector.lock().unwrap().answers.clone() };
        self.inner
            .rendezvous_collectors
            .lock()
            .unwrap()
            .remove(&nonce);
        // EVERY live session must have answered clean inside the window.
        fence.clean = expected
            .iter()
            .all(|s| answers.get(s).is_some_and(|clean| *clean));
        fence
    }

    /// Authenticated wrapper for [`Self::resolve_rendezvous_ack`] (#9.16):
    /// verifies that `ack.session_id` belongs to the calling webview's
    /// [`TrustedContext`] (live epoch, unretired, matching webview label)
    /// before recording the rendezvous answer.
    pub async fn resolve_rendezvous_ack_authenticated(
        &self,
        ctx: &TrustedContext,
        nonce: Uuid,
        ack: RendezvousAck,
    ) -> Result<bool, CoordinatorError> {
        {
            let registry = self.inner.registry.lock().await;
            self.authenticate(&registry, ctx, &ack.session_id, None)?;
        }
        Ok(self.resolve_rendezvous_ack(nonce, ack))
    }

    /// Resolve one frontend rendezvous ack. Returns whether the nonce was
    /// still live. Production IPC must call
    /// [`Self::resolve_rendezvous_ack_authenticated`].
    pub fn resolve_rendezvous_ack(&self, nonce: Uuid, ack: RendezvousAck) -> bool {
        let collectors = self.inner.rendezvous_collectors.lock().unwrap();
        if let Some(collector) = collectors.get(&nonce) {
            let clean = ack.clean && !ack.has_unresolved_local_work;
            collector
                .lock()
                .unwrap()
                .answers
                .insert(ack.session_id, clean);
            true
        } else {
            false
        }
    }
}

/// The short frontend seal follows the backend worker through commit/rollback.
/// It is never released merely because an IPC caller was cancelled.
#[cfg(test)]
struct TestPublicationPause {
    entered: oneshot::Sender<()>,
    release: oneshot::Receiver<()>,
    complete: oneshot::Sender<()>,
}
#[cfg(test)]
pub(crate) struct TestPublicationCompletion(Option<oneshot::Sender<()>>);
#[cfg(test)]
impl Drop for TestPublicationCompletion {
    fn drop(&mut self) {
        if let Some(done) = self.0.take() {
            let _ = done.send(());
        }
    }
}
#[cfg(test)]
type PublicationTransport = Arc<dyn Fn(&str, serde_json::Value) + Send + Sync>;

pub struct PublicationFence {
    coordinator: EditCoordinator,
    app: Option<tauri::AppHandle>,
    nonce: Uuid,
    clean: bool,
}
impl PublicationFence {
    fn new(coordinator: EditCoordinator, app: Option<tauri::AppHandle>) -> Self {
        Self {
            coordinator,
            app,
            nonce: Uuid::new_v4(),
            clean: false,
        }
    }
    pub fn is_clean(&self) -> bool {
        self.clean
    }
}
impl Drop for PublicationFence {
    fn drop(&mut self) {
        self.coordinator
            .inner
            .rendezvous_collectors
            .lock()
            .unwrap()
            .remove(&self.nonce);
        self.coordinator.emit_publication(
            self.app.as_ref(),
            "producer-publish-release",
            serde_json::json!({ "nonce": self.nonce }),
        );
    }
}

/// RAII retry-capacity reservation (C2). Released on drop; converted into a
/// stored `RetryDraft` by `store_retry_draft` when a producer fails to
/// preserve its output.
///
/// Callers running cancellable pre-inference work (STT / LLM generation) call
/// [`Self::mark_pre_inference`] immediately after reserving so coordinated
/// Quit/Restart can cancel them instead of refusing with a bogus
/// `RetryDraftsUnpersisted` dialog, then call [`Self::enter_publication`]
/// right before handing off to the detached publish task so active publishes
/// hold the exit barrier.
pub struct RetryReservation {
    coordinator: EditCoordinator,
    in_pre_inference: bool,
}

impl RetryReservation {
    /// Mark this reservation as still in cancellable pre-inference work.
    pub fn mark_pre_inference(&mut self) {
        if !self.in_pre_inference {
            self.coordinator.add_pre_inference_reservation();
            self.in_pre_inference = true;
        }
    }

    /// Promote this reservation to an active post-inference publish so the
    /// exit barrier waits/refuses until the output is durably settled.
    pub fn enter_publication(&mut self) {
        if self.in_pre_inference {
            self.coordinator.release_pre_inference_reservation();
            self.in_pre_inference = false;
        }
    }
}

impl Drop for RetryReservation {
    fn drop(&mut self) {
        self.coordinator
            .release_retry_reservation(self.in_pre_inference);
    }
}

/// Build the replay outcome for an exactly-matching stored receipt: the
/// ORIGINAL receipt (stored digest/result), not the candidate — replay
/// returns what committed, even after later operations.
fn replay_state(stored: &StoredReceipt, receipt: EditReceipt) -> OpState {
    debug_assert_eq!(stored.result_generation, receipt.result_generation);
    OpState::Applied(receipt)
}

#[cfg(test)]
mod tests {
    // Integration-style coverage lives in tests/ suites wired to this
    // module; these unit tests pin the pure envelope logic.
    use super::*;

    fn req(sequence: &str, expected: &str, value: &str) -> RegisterRequest {
        RegisterRequest {
            operation_id: Uuid::new_v4(),
            app_epoch: Uuid::new_v4(),
            session_id: Uuid::new_v4(),
            recording_id: Uuid::new_v4(),
            incarnation: Uuid::new_v4(),
            field: ContentField::SoapNote,
            sequence: sequence.into(),
            expected_generation: expected.into(),
            value: value.into(),
        }
    }

    #[test]
    fn envelope_refuses_noncanonical_decimals_and_bad_ranges() {
        for bad in [
            "",
            "0",
            "-1",
            "01",
            "1.0",
            "+1",
            " 1",
            "9223372036854775808",
        ] {
            let err = req(bad, "0", "x").into_operation().unwrap_err();
            assert!(
                matches!(err, CoordinatorError::MalformedEnvelope(_)),
                "{bad:?}: {err}"
            );
        }
        // Expected generation: 0 is legal (a fresh recording), negative
        // and noncanonical refuse.
        assert!(req("1", "0", "x").into_operation().is_ok());
        assert!(req("1", "00", "x").into_operation().is_err());
        // Unknown field refuses.
        let mut r = req("1", "0", "x");
        r.field = ContentField::Synopsis;
        assert!(r.into_operation().is_ok()); // synopsis IS in the vocabulary
    }

    #[test]
    fn envelope_enforces_caps_with_empty_clear_bypass() {
        let big = "x".repeat(500_001);
        assert!(req("1", "0", &big).into_operation().is_err());
        // Empty string = clear, bypasses the cap (legacy semantics).
        assert!(req("1", "0", "").into_operation().is_ok());
        // Synopsis rides the metadata fallback cap of 50_000.
        let mut r = req("1", "0", &"x".repeat(50_001));
        r.field = ContentField::Synopsis;
        assert!(r.into_operation().is_err());
        let mut r = req("1", "0", &"x".repeat(50_000));
        r.field = ContentField::Synopsis;
        assert!(r.into_operation().is_ok());
    }

    /// #6-MED-8: `evict_purged_recordings` drops only retry drafts belonging
    /// to purged recordings and preserves drafts for active recordings.
    #[test]
    fn evict_purged_recordings_drops_only_purged_drafts() {
        let db = Arc::new(medical_db::Database::open_in_memory().unwrap());
        let co = EditCoordinator::new(db);
        let purged_id = Uuid::new_v4();
        let active_id = Uuid::new_v4();
        let inc = Uuid::new_v4();

        co.store_retry_draft(
            Uuid::new_v4(),
            purged_id,
            inc,
            ContentField::SoapNote,
            "soap",
            "PHI draft for purged recording",
            "{}",
            0,
            "{}",
            "ollama",
            "llama",
            "target_modified_since_start",
            "err",
        )
        .unwrap();
        co.store_retry_draft(
            Uuid::new_v4(),
            active_id,
            inc,
            ContentField::SoapNote,
            "soap",
            "PHI draft for active recording",
            "{}",
            0,
            "{}",
            "ollama",
            "llama",
            "target_modified_since_start",
            "err",
        )
        .unwrap();
        assert_eq!(co.retry_draft_count(), 2);

        let evicted = co.evict_purged_recordings(&[purged_id]);
        assert_eq!(evicted, 1);
        assert_eq!(co.retry_draft_count(), 1);
        assert_eq!(co.list_retry_drafts()[0].recording_id, active_id);
    }

    /// #6-MED-8: If a recording is confirmed permanently purged (gone from
    /// `recordings` and recorded in `purged_recordings`), `retry_preserve_draft`
    /// and `persist_all_retry_drafts` evict the stale retry draft instead of
    /// deadlocking app quit/close/restart forever.
    #[tokio::test]
    async fn retry_preserve_draft_evicts_confirmed_permanently_purged_recording() {
        let db = Arc::new(medical_db::Database::open_in_memory().unwrap());
        let co = EditCoordinator::new(Arc::clone(&db));
        let rec = medical_core::types::recording::Recording::new(
            "purged.wav",
            std::path::PathBuf::from("/tmp/purged.wav"),
        );
        let inc = {
            let conn = db.conn().unwrap();
            medical_db::recordings::RecordingsRepo::insert(&conn, &rec).unwrap();
            ContentIdentityRepo::snapshot(&conn, &rec.id)
                .unwrap()
                .incarnation
        };
        let job_id = Uuid::new_v4();
        co.store_retry_draft(
            job_id,
            rec.id,
            inc,
            ContentField::SoapNote,
            "soap",
            "unpersisted PHI draft",
            "{}",
            0,
            "{}",
            "ollama",
            "llama",
            "target_modified_since_start",
            "db busy",
        )
        .unwrap();
        assert_eq!(co.retry_draft_count(), 1);

        // Permanently purge the recording with ledger entry (not reinserted).
        {
            let conn = db.conn().unwrap();
            medical_db::recordings::RecordingsRepo::soft_delete(&conn, &rec.id).unwrap();
            let (snapshot, _) =
                medical_db::recordings::RecordingsRepo::list_soft_deleted_snapshot(&conn).unwrap();
            medical_db::recordings::RecordingsRepo::purge_soft_deleted_snapshot_with_ledger_qualified(
                &conn,
                &snapshot,
                &[],
            )
            .unwrap();
        }

        // Shutdown barrier calls persist_all_retry_drafts(); must evict and
        // return 0 instead of deadlocking quit/restart forever.
        let remaining = co.persist_all_retry_drafts().await;
        assert_eq!(
            remaining, 0,
            "permanently purged recording's retry draft must be evicted, never deadlock exit"
        );
        assert_eq!(co.retry_draft_count(), 0);
    }

    /// #6-MED-8: `clear_pending_edit_for_purged` clears matching pending edit
    /// and leaves unrelated recording's pending edit intact.
    #[tokio::test]
    async fn clear_pending_edit_for_purged_clears_only_matching() {
        let purged_id = Uuid::new_v4();
        let other_id = Uuid::new_v4();
        let slot = tokio::sync::Mutex::new(Some(crate::state::PendingEdit {
            recording_id: purged_id.to_string(),
            field: "soap_note".into(),
            value: "PHI text".into(),
        }));

        assert!(
            !crate::state::clear_pending_edit_for_purged(&slot, &[other_id]).await,
            "non-matching purge must not clear pending_edit"
        );
        assert!(slot.lock().await.is_some());

        assert!(
            crate::state::clear_pending_edit_for_purged(&slot, &[purged_id]).await,
            "matching purge must clear pending_edit"
        );
        assert!(slot.lock().await.is_none());
    }

    /// Regression test (P1-15): two or more waiters subscribed to an InFlight
    /// operation before `settle()` fires must ALL wake up even when `settle()`
    /// runs before either waiter starts polling `await_completion`.
    #[tokio::test]
    async fn await_completion_wakes_multiple_waiters_even_when_settled_before_poll() {
        let db = Arc::new(medical_db::Database::open_in_memory().unwrap());
        let co = EditCoordinator::new(db);
        let op_id = Uuid::new_v4();
        let session_id = Uuid::new_v4();
        let recording_id = Uuid::new_v4();
        let (tx, rx1) = watch::channel(false);
        let rx2 = tx.subscribe();
        let rx3 = tx.subscribe();
        {
            let mut registry = co.inner.registry.lock().await;
            registry.ops.insert(
                op_id,
                OpEntry {
                    operation: EditOperation {
                        operation_id: op_id,
                        session_id,
                        app_epoch: co.app_epoch(),
                        recording_id,
                        incarnation: Uuid::new_v4(),
                        field: ContentField::SoapNote,
                        sequence: 1,
                        expected_generation: 0,
                    },
                    value: Some(String::new()),
                    value_sha256: EditOperation::value_digest(""),
                    state: OpState::InFlight,
                    acknowledged: false,
                    committed_in_epoch: false,
                    completion: Some(tx),
                    worker_handle: None,
                },
            );
        }

        // Settle BEFORE any waiter polls `await_completion`. With the old
        // `Arc<Notify>` (notify_waiters + single notify_one permit), waiter 2
        // and waiter 3 would block forever.
        co.settle(
            op_id,
            OpState::Refused {
                reason: "settled-before-poll".into(),
            },
            None,
        )
        .await;

        let (r1, r2, r3) = tokio::time::timeout(std::time::Duration::from_secs(2), async {
            tokio::join!(
                co.await_completion(rx1, op_id),
                co.await_completion(rx2, op_id),
                co.await_completion(rx3, op_id),
            )
        })
        .await
        .expect("all waiters must wake without lost-wakeup deadlock");

        for outcome in [r1, r2, r3] {
            assert!(
                matches!(outcome, Ok(SaveOutcome::Refused(ref r)) if r == "settled-before-poll"),
                "unexpected outcome: {outcome:?}"
            );
        }
    }

    #[tokio::test]
    async fn pre_inference_reservation_counts_capacity_without_blocking_exit_until_publication() {
        let db = Arc::new(medical_db::Database::open_in_memory().unwrap());
        let co = EditCoordinator::new(db);

        let mut pre = co.reserve_retry_capacity().unwrap();
        pre.mark_pre_inference();
        // Idempotent second call must not double-count.
        pre.mark_pre_inference();

        assert_eq!(co.outstanding_reservations(), 1);
        assert_eq!(co.outstanding_publish_reservations(), 0);
        assert_eq!(
            co.persist_all_retry_drafts().await,
            0,
            "cancellable pre-inference reservation must not block exit barrier"
        );

        // Promoting to active publication holds the exit barrier.
        pre.enter_publication();
        // Idempotent second call must not underflow.
        pre.enter_publication();
        assert_eq!(co.outstanding_reservations(), 1);
        assert_eq!(co.outstanding_publish_reservations(), 1);
        assert_eq!(
            co.persist_all_retry_drafts().await,
            1,
            "active post-inference publication must hold exit barrier"
        );

        drop(pre);
        assert_eq!(co.outstanding_reservations(), 0);
        assert_eq!(co.outstanding_publish_reservations(), 0);
        assert_eq!(co.persist_all_retry_drafts().await, 0);

        // Dropping while still pre-inference releases both counters cleanly.
        let mut pre2 = co.reserve_retry_capacity().unwrap();
        pre2.mark_pre_inference();
        drop(pre2);
        assert_eq!(co.outstanding_reservations(), 0);
        assert_eq!(co.outstanding_publish_reservations(), 0);
    }

    /// Item #36 regression: terminal `settle()` zeroizes/clears `entry.value`
    /// and drops `worker_handle` while preserving `value_sha256` for duplicate
    /// checks and durable-receipt replay; retryable `Failed` retains its
    /// payload; per-target sequence indices power collision and `has_unsettled`.
    #[tokio::test]
    async fn terminal_settle_zeroizes_value_drops_worker_handle_and_indexes_sequences() {
        let db = Arc::new(medical_db::Database::open_in_memory().unwrap());
        let mut rec = medical_core::types::recording::Recording::new(
            "phi-cleanup.wav",
            std::path::PathBuf::from("/tmp/phi-cleanup.wav"),
        );
        rec.soap_note = Some("initial".into());
        let incarnation = {
            let conn = db.conn().unwrap();
            medical_db::recordings::RecordingsRepo::insert(&conn, &rec).unwrap();
            ContentIdentityRepo::snapshot(&conn, &rec.id)
                .unwrap()
                .incarnation
        };

        let co = EditCoordinator::new(Arc::clone(&db));
        let ctx = TrustedContext {
            webview_label: "main".into(),
        };
        let session = co.begin_session(&ctx).await.unwrap();
        let secret_note = "Subjective: confidential PHI clinical note body";
        let op1_id = Uuid::new_v4();
        let req1 = RegisterRequest {
            operation_id: op1_id,
            app_epoch: session.app_epoch,
            session_id: session.session_id,
            recording_id: rec.id,
            incarnation,
            field: ContentField::SoapNote,
            sequence: "1".into(),
            expected_generation: "0".into(),
            value: secret_note.into(),
        };
        let (_op1, outcome) = co.register_operation(&ctx, req1.clone()).await.unwrap();
        assert_eq!(outcome, RegisterOutcome::Accepted);

        let save1 = co.save_operation(&ctx, &op1_id).await.unwrap();
        assert!(matches!(save1, SaveOutcome::Applied(_)));

        // Terminal Applied: plaintext cleared, worker_handle dropped, sha256 retained.
        {
            let registry = co.inner.registry.lock().await;
            let entry = registry.ops.get(&op1_id).expect("op1 present");
            assert!(
                entry.value.is_none(),
                "terminal Applied entry must zeroize and clear plaintext value"
            );
            assert!(
                entry.worker_handle.is_none(),
                "settled entry must drop finished worker_handle"
            );
            assert_eq!(entry.value_sha256, EditOperation::value_digest(secret_note));
            assert!(!registry.non_settled_ops.contains(&op1_id));
        }

        // Duplicate registration still matches via `value_sha256` after value clear;
        // mismatched value is rejected with DuplicateMismatch.
        let (_, dup) = co.register_operation(&ctx, req1.clone()).await.unwrap();
        assert_eq!(dup, RegisterOutcome::Duplicate);
        let mut mismatch = req1.clone();
        mismatch.value = "tampered note".into();
        assert!(matches!(
            co.register_operation(&ctx, mismatch).await,
            Err(CoordinatorError::DuplicateMismatch(id)) if id == op1_id
        ));

        // Durable-receipt replay still succeeds after `entry.value` was cleared!
        let replay = co.save_operation(&ctx, &op1_id).await.unwrap();
        assert!(
            matches!(replay, SaveOutcome::Replayed(_)),
            "re-saving settled op must replay durable receipt via value_sha256, got {replay:?}"
        );

        // Sequence collision uses the per-target `target_sequences` index.
        let mut collision = req1.clone();
        collision.operation_id = Uuid::new_v4();
        assert!(matches!(
            co.register_operation(&ctx, collision).await,
            Err(CoordinatorError::SequenceCollision { sequence: 1 })
        ));

        // Conflict (terminal) clears value; a newer Applied op on the same
        // target supersedes the historical conflict in `has_unsettled` via
        // `max_applied_seq`.
        let op2_conflict_id = Uuid::new_v4();
        co.register_operation(
            &ctx,
            RegisterRequest {
                operation_id: op2_conflict_id,
                app_epoch: session.app_epoch,
                session_id: session.session_id,
                recording_id: rec.id,
                incarnation,
                field: ContentField::SoapNote,
                sequence: "2".into(),
                expected_generation: "0".into(), // stale gen -> Conflict
                value: "conflicting PHI".into(),
            },
        )
        .await
        .unwrap();
        let save2 = co.save_operation(&ctx, &op2_conflict_id).await.unwrap();
        assert!(matches!(
            save2,
            SaveOutcome::Conflict {
                current_generation: 1
            }
        ));
        {
            let registry = co.inner.registry.lock().await;
            let entry = registry.ops.get(&op2_conflict_id).unwrap();
            assert!(
                entry.value.is_none(),
                "terminal Conflict entry must zeroize and clear plaintext value"
            );
            assert!(entry.worker_handle.is_none());
        }

        // Newer seq 3 applies cleanly and updates `max_applied_seq` -> frontier can commit!
        let op3_id = Uuid::new_v4();
        co.register_operation(
            &ctx,
            RegisterRequest {
                operation_id: op3_id,
                app_epoch: session.app_epoch,
                session_id: session.session_id,
                recording_id: rec.id,
                incarnation,
                field: ContentField::SoapNote,
                sequence: "3".into(),
                expected_generation: "1".into(),
                value: "reconciled note".into(),
            },
        )
        .await
        .unwrap();
        assert!(matches!(
            co.save_operation(&ctx, &op3_id).await.unwrap(),
            SaveOutcome::Applied(_)
        ));
        co.ready_frontier(&ctx, session.session_id).await.unwrap();
        let (attempt, owner) = co.begin_frontier().await.unwrap();
        assert!(owner);
        co.acknowledge_frontier(&ctx, attempt).await.unwrap();
        co.commit_frontier(attempt).await.expect(
            "newer Applied seq 3 must supersede historical Conflict seq 2 via max_applied_seq",
        );

        // Retryable `Failed` must retain its value so in-process retry still works.
        let op_fail_id = Uuid::new_v4();
        {
            let mut registry = co.inner.registry.lock().await;
            registry.ops.insert(
                op_fail_id,
                OpEntry {
                    operation: EditOperation {
                        operation_id: op_fail_id,
                        session_id: session.session_id,
                        app_epoch: session.app_epoch,
                        recording_id: rec.id,
                        incarnation,
                        field: ContentField::SoapNote,
                        sequence: 4,
                        expected_generation: 2,
                    },
                    value: Some("retryable payload".into()),
                    value_sha256: EditOperation::value_digest("retryable payload"),
                    state: OpState::InFlight,
                    acknowledged: false,
                    committed_in_epoch: false,
                    completion: None,
                    worker_handle: None,
                },
            );
        }
        co.settle(
            op_fail_id,
            OpState::Failed {
                reason: "transient sqlite busy".into(),
            },
            None,
        )
        .await;
        {
            let registry = co.inner.registry.lock().await;
            let entry = registry.ops.get(&op_fail_id).unwrap();
            assert_eq!(
                entry.value.as_deref(),
                Some("retryable payload"),
                "retryable Failed entry must retain payload for retry"
            );
        }
    }

    /// #28.1 regression: permanently purging a recording that has `Pending`,
    /// `Failed`, `Conflict`, or `Refused` edit operations in the coordinator's
    /// async registry must evict them (plus per-recording maps and admission
    /// entries) so `has_unsettled` returns `false` and `start_frontier_flush`
    /// + `commit_frontier` (Quit / Window Close / Update Restart) succeed
    /// cleanly instead of permanently deadlocking.
    #[tokio::test]
    async fn evict_purged_edit_operations_unblocks_frontier_for_all_unsettled_states() {
        let db = Arc::new(medical_db::Database::open_in_memory().unwrap());
        let mut rec = medical_core::types::recording::Recording::new(
            "purge-unsettled.wav",
            std::path::PathBuf::from("/tmp/purge-unsettled.wav"),
        );
        rec.soap_note = Some("initial soap".into());
        let incarnation = {
            let conn = db.conn().unwrap();
            medical_db::recordings::RecordingsRepo::insert(&conn, &rec).unwrap();
            ContentIdentityRepo::snapshot(&conn, &rec.id)
                .unwrap()
                .incarnation
        };

        let co = EditCoordinator::new(Arc::clone(&db));
        let ctx = TrustedContext {
            webview_label: "main".into(),
        };
        let session = co.begin_session(&ctx).await.unwrap();
        co.ready_frontier(&ctx, session.session_id).await.unwrap();

        // 1. Applied op on Chat (populates `max_applied_seq`).
        let op_applied = Uuid::new_v4();
        co.register_operation(
            &ctx,
            RegisterRequest {
                operation_id: op_applied,
                app_epoch: session.app_epoch,
                session_id: session.session_id,
                recording_id: rec.id,
                incarnation,
                field: ContentField::Chat,
                sequence: "1".into(),
                expected_generation: "0".into(),
                value: "applied chat edit".into(),
            },
        )
        .await
        .unwrap();
        assert!(matches!(
            co.save_operation(&ctx, &op_applied).await.unwrap(),
            SaveOutcome::Applied(_)
        ));

        // 2. Conflict op on Letter (stale expected_generation).
        let op_conflict = Uuid::new_v4();
        co.register_operation(
            &ctx,
            RegisterRequest {
                operation_id: op_conflict,
                app_epoch: session.app_epoch,
                session_id: session.session_id,
                recording_id: rec.id,
                incarnation,
                field: ContentField::Letter,
                sequence: "1".into(),
                expected_generation: "99".into(),
                value: "conflicting letter PHI".into(),
            },
        )
        .await
        .unwrap();
        assert!(matches!(
            co.save_operation(&ctx, &op_conflict).await.unwrap(),
            SaveOutcome::Conflict { .. }
        ));

        // 3. Pending op on SoapNote (retains plaintext PHI).
        let op_pending = Uuid::new_v4();
        co.register_operation(
            &ctx,
            RegisterRequest {
                operation_id: op_pending,
                app_epoch: session.app_epoch,
                session_id: session.session_id,
                recording_id: rec.id,
                incarnation,
                field: ContentField::SoapNote,
                sequence: "1".into(),
                expected_generation: "0".into(),
                value: "pending soap PHI".into(),
            },
        )
        .await
        .unwrap();

        // 4. Failed op on Referral (retains plaintext PHI).
        let op_failed = Uuid::new_v4();
        co.register_operation(
            &ctx,
            RegisterRequest {
                operation_id: op_failed,
                app_epoch: session.app_epoch,
                session_id: session.session_id,
                recording_id: rec.id,
                incarnation,
                field: ContentField::Referral,
                sequence: "1".into(),
                expected_generation: "0".into(),
                value: "failed referral PHI".into(),
            },
        )
        .await
        .unwrap();
        co.settle(
            op_failed,
            OpState::Failed {
                reason: "simulated transient db failure".into(),
            },
            None,
        )
        .await;

        // 5. Refused op on Transcript: permanently purge the recording in DB
        //    so saving hits ContentIdentityError::Missing -> OpState::Refused.
        let op_refused = Uuid::new_v4();
        co.register_operation(
            &ctx,
            RegisterRequest {
                operation_id: op_refused,
                app_epoch: session.app_epoch,
                session_id: session.session_id,
                recording_id: rec.id,
                incarnation,
                field: ContentField::Transcript,
                sequence: "1".into(),
                expected_generation: "0".into(),
                value: "transcript PHI before purge".into(),
            },
        )
        .await
        .unwrap();
        {
            let conn = db.conn().unwrap();
            medical_db::recordings::RecordingsRepo::soft_delete(&conn, &rec.id).unwrap();
            let (snapshot, _) =
                medical_db::recordings::RecordingsRepo::list_soft_deleted_snapshot(&conn).unwrap();
            medical_db::recordings::RecordingsRepo::purge_soft_deleted_snapshot_with_ledger_qualified(
                &conn,
                &snapshot,
                &[],
            )
            .unwrap();
        }
        assert!(matches!(
            co.save_operation(&ctx, &op_refused).await.unwrap(),
            SaveOutcome::Refused(_)
        ));

        // Pre-eviction: the frontier flush & commit MUST refuse (demonstrating
        // the exact #28.1 Quit/Close/Restart deadlock before eviction).
        let (attempt1, owner1) = co.begin_frontier().await.unwrap();
        assert!(owner1);
        co.acknowledge_frontier(&ctx, attempt1).await.unwrap();
        let mut flush_rx1 = co.start_frontier_flush(attempt1).await.unwrap();
        let settled1 = flush_rx1.wait_for(|v| v.is_some()).await.unwrap().unwrap();
        assert!(
            !settled1,
            "before eviction, purged recording's unsettled ops block frontier flush"
        );
        assert!(
            co.commit_frontier(attempt1).await.is_err(),
            "before eviction, commit_frontier must refuse"
        );
        assert!(co.resume_frontier(attempt1).await);

        // Evict purged recording's edit operations.
        let evicted = co.evict_purged_edit_operations(&[rec.id]).await;
        assert_eq!(evicted, 5, "all 5 ops for purged recording must be evicted");

        // All registry & admission maps for the purged recording must be empty.
        {
            let registry = co.inner.registry.lock().await;
            assert!(registry.ops.is_empty());
            assert!(registry.non_settled_ops.is_empty());
            assert!(registry.highwater.is_empty());
            assert!(registry.target_sequences.is_empty());
            assert!(registry.max_applied_seq.is_empty());
        }
        assert!(co.inner.admissions.lock().unwrap().is_empty());
        assert!(co.inner.shared_admissions.lock().unwrap().is_empty());

        // Post-eviction: frontier flush settles cleanly (`has_unsettled == false`)
        // and `commit_frontier` succeeds so Quit / Close / Restart unblocks.
        let (attempt2, owner2) = co.begin_frontier().await.unwrap();
        assert!(owner2);
        co.acknowledge_frontier(&ctx, attempt2).await.unwrap();
        let mut flush_rx2 = co.start_frontier_flush(attempt2).await.unwrap();
        let settled2 = flush_rx2.wait_for(|v| v.is_some()).await.unwrap().unwrap();
        assert!(
            settled2,
            "after eviction, frontier flush must report settled"
        );
        co.commit_frontier(attempt2)
            .await
            .expect("commit_frontier must succeed once purged recording ops are evicted");
    }

    /// #28.1 regression: `evict_purged_edit_operations` must ONLY remove ops
    /// and tracking maps belonging to `purged_ids`, leaving unrelated
    /// recordings' unsettled operations and admission state intact.
    #[tokio::test]
    async fn evict_purged_edit_operations_preserves_unrelated_recordings() {
        let db = Arc::new(medical_db::Database::open_in_memory().unwrap());
        let purged_rec = medical_core::types::recording::Recording::new(
            "purged-one.wav",
            std::path::PathBuf::from("/tmp/purged-one.wav"),
        );
        let active_rec = medical_core::types::recording::Recording::new(
            "active-one.wav",
            std::path::PathBuf::from("/tmp/active-one.wav"),
        );
        let (purged_inc, active_inc) = {
            let conn = db.conn().unwrap();
            medical_db::recordings::RecordingsRepo::insert(&conn, &purged_rec).unwrap();
            medical_db::recordings::RecordingsRepo::insert(&conn, &active_rec).unwrap();
            (
                ContentIdentityRepo::snapshot(&conn, &purged_rec.id)
                    .unwrap()
                    .incarnation,
                ContentIdentityRepo::snapshot(&conn, &active_rec.id)
                    .unwrap()
                    .incarnation,
            )
        };

        let co = EditCoordinator::new(Arc::clone(&db));
        let ctx = TrustedContext {
            webview_label: "main".into(),
        };
        let session = co.begin_session(&ctx).await.unwrap();
        co.ready_frontier(&ctx, session.session_id).await.unwrap();

        let purged_op = Uuid::new_v4();
        co.register_operation(
            &ctx,
            RegisterRequest {
                operation_id: purged_op,
                app_epoch: session.app_epoch,
                session_id: session.session_id,
                recording_id: purged_rec.id,
                incarnation: purged_inc,
                field: ContentField::SoapNote,
                sequence: "1".into(),
                expected_generation: "0".into(),
                value: "purged recording pending PHI".into(),
            },
        )
        .await
        .unwrap();

        let active_pending_op = Uuid::new_v4();
        co.register_operation(
            &ctx,
            RegisterRequest {
                operation_id: active_pending_op,
                app_epoch: session.app_epoch,
                session_id: session.session_id,
                recording_id: active_rec.id,
                incarnation: active_inc,
                field: ContentField::SoapNote,
                sequence: "1".into(),
                expected_generation: "0".into(),
                value: "active recording pending PHI".into(),
            },
        )
        .await
        .unwrap();

        let active_conflict_op = Uuid::new_v4();
        co.register_operation(
            &ctx,
            RegisterRequest {
                operation_id: active_conflict_op,
                app_epoch: session.app_epoch,
                session_id: session.session_id,
                recording_id: active_rec.id,
                incarnation: active_inc,
                field: ContentField::Letter,
                sequence: "1".into(),
                expected_generation: "99".into(),
                value: "active recording conflicting PHI".into(),
            },
        )
        .await
        .unwrap();
        assert!(matches!(
            co.save_operation(&ctx, &active_conflict_op).await.unwrap(),
            SaveOutcome::Conflict { .. }
        ));

        let evicted = co.evict_purged_edit_operations(&[purged_rec.id]).await;
        assert_eq!(evicted, 1);

        {
            let registry = co.inner.registry.lock().await;
            assert!(!registry.ops.contains_key(&purged_op));
            assert!(!registry.non_settled_ops.contains(&purged_op));

            assert!(registry.ops.contains_key(&active_pending_op));
            assert!(registry.ops.contains_key(&active_conflict_op));
            assert!(registry.non_settled_ops.contains(&active_pending_op));
            assert!(registry.non_settled_ops.contains(&active_conflict_op));
            assert_eq!(
                registry.ops[&active_pending_op].value.as_deref(),
                Some("active recording pending PHI")
            );
            assert!(
                registry
                    .highwater
                    .keys()
                    .all(|k| k.recording_id == active_rec.id)
            );
            assert!(
                registry
                    .target_sequences
                    .keys()
                    .all(|k| k.recording_id == active_rec.id)
            );
        }
        assert!(
            co.inner
                .admissions
                .lock()
                .unwrap()
                .keys()
                .all(|k| k.recording_id == active_rec.id)
        );
        assert!(
            co.inner
                .shared_admissions
                .lock()
                .unwrap()
                .keys()
                .all(|k| k.recording_id == active_rec.id)
        );

        // Unrelated active recording's unsettled conflict still holds the exit
        // frontier (we must not silently clear another recording's work).
        let (attempt, _) = co.begin_frontier().await.unwrap();
        co.acknowledge_frontier(&ctx, attempt).await.unwrap();
        assert!(
            co.commit_frontier(attempt).await.is_err(),
            "unrelated recording's unsettled ops must continue to hold commit_frontier"
        );
    }

    /// IPC-4: once a newer sequence on the same `(session, recording,
    /// incarnation, field)` durably applies (`max_applied_seq > seq`), a
    /// superseded historical `Conflict` or `Failed` op must NOT poison
    /// `producer_frontier_recheck`, `producer_frontier_check`, or
    /// `retire_session`. Conversely, an UN-superseded `Conflict` MUST still
    /// block retirement and mark the frontier dirty.
    #[tokio::test]
    async fn ipc4_superseded_conflict_and_failed_ops_do_not_poison_frontier_or_retire() {
        let db = Arc::new(medical_db::Database::open_in_memory().unwrap());
        let co = EditCoordinator::new(Arc::clone(&db));
        let rec = medical_core::types::recording::Recording::new(
            "ipc4.wav",
            std::path::PathBuf::from("/tmp/ipc4.wav"),
        );
        let inc = {
            let conn = db.conn().unwrap();
            medical_db::recordings::RecordingsRepo::insert(&conn, &rec).unwrap();
            ContentIdentityRepo::snapshot(&conn, &rec.id)
                .unwrap()
                .incarnation
        };
        let ctx = TrustedContext {
            webview_label: "main".into(),
        };
        let session = co.begin_session(&ctx).await.unwrap();

        // Register seq 1 with stale expected_generation=99 -> Conflict!
        let op1_id = Uuid::new_v4();
        co.register_operation(
            &ctx,
            RegisterRequest {
                operation_id: op1_id,
                app_epoch: co.app_epoch(),
                session_id: session.session_id,
                recording_id: rec.id,
                incarnation: inc,
                field: ContentField::SoapNote,
                sequence: "1".into(),
                expected_generation: "99".into(),
                value: "conflicting edit".into(),
            },
        )
        .await
        .unwrap();
        let outcome1 = co.save_operation(&ctx, &op1_id).await.unwrap();
        assert!(matches!(outcome1, SaveOutcome::Conflict { .. }));

        // Before recovery: un-superseded conflict blocks recheck and retire.
        assert!(
            !co.producer_frontier_recheck(rec.id, inc, ContentField::SoapNote, &[])
                .await
        );
        assert!(matches!(
            co.retire_session(&ctx, &session.session_id).await,
            Err(CoordinatorError::RetireRefused(_))
        ));

        // Now register & save seq 2 with the live expected_generation=0 -> Applied!
        let op2_id = Uuid::new_v4();
        co.register_operation(
            &ctx,
            RegisterRequest {
                operation_id: op2_id,
                app_epoch: co.app_epoch(),
                session_id: session.session_id,
                recording_id: rec.id,
                incarnation: inc,
                field: ContentField::SoapNote,
                sequence: "2".into(),
                expected_generation: "0".into(),
                value: "recovered edit".into(),
            },
        )
        .await
        .unwrap();
        let outcome2 = co.save_operation(&ctx, &op2_id).await.unwrap();
        assert!(matches!(outcome2, SaveOutcome::Applied(_)));

        // After recovery: `max_applied_seq == 2 > 1` supersedes seq 1!
        assert!(
            co.producer_frontier_recheck(rec.id, inc, ContentField::SoapNote, &[])
                .await,
            "superseded Conflict must not poison producer_frontier_recheck"
        );
        co.retire_session(&ctx, &session.session_id)
            .await
            .expect("retire_session must succeed once historical Conflict is superseded");
        // With session cleanly retired and seq 1 superseded, frontier_check is clean.
        let fence = co
            .producer_frontier_check(None, rec.id, inc, ContentField::SoapNote, &[])
            .await;
        assert!(
            fence.is_clean(),
            "superseded Conflict must not poison producer_frontier_check"
        );
    }

    /// #9.1 + #9.9: `store_retry_draft` refuses terminal lifecycle reasons,
    /// `retry_preserve_draft` refuses & evicts trashed rows without inserting
    /// ghost drafts, `discard_retry_draft` removes entries cleanly, and
    /// `list_retry_drafts_for_recording` filters to one recording with preview.
    #[tokio::test]
    async fn retry_draft_lifecycle_guards_discard_and_filtered_listing() {
        let db = Arc::new(medical_db::Database::open_in_memory().unwrap());
        let co = EditCoordinator::new(Arc::clone(&db));
        let rec1 = medical_core::types::recording::Recording::new(
            "r1.wav",
            std::path::PathBuf::from("/tmp/r1.wav"),
        );
        let rec2 = medical_core::types::recording::Recording::new(
            "r2.wav",
            std::path::PathBuf::from("/tmp/r2.wav"),
        );
        let (inc1, inc2) = {
            let conn = db.conn().unwrap();
            medical_db::recordings::RecordingsRepo::insert(&conn, &rec1).unwrap();
            medical_db::recordings::RecordingsRepo::insert(&conn, &rec2).unwrap();
            (
                ContentIdentityRepo::snapshot(&conn, &rec1.id)
                    .unwrap()
                    .incarnation,
                ContentIdentityRepo::snapshot(&conn, &rec2.id)
                    .unwrap()
                    .incarnation,
            )
        };

        // Terminal lifecycle refusals must be rejected by store_retry_draft.
        assert!(
            co.store_retry_draft(
                Uuid::new_v4(),
                rec1.id,
                inc1,
                ContentField::SoapNote,
                "soap",
                "body",
                "{}",
                0,
                "{}",
                "ollama",
                "m",
                "not_active",
                "trashed",
            )
            .is_err()
        );
        assert!(
            co.store_retry_draft(
                Uuid::new_v4(),
                rec1.id,
                inc1,
                ContentField::SoapNote,
                "soap",
                "body",
                "{}",
                0,
                "{}",
                "ollama",
                "m",
                "incarnation",
                "reinserted",
            )
            .is_err()
        );

        // Store one retry draft per recording; verify filtered summary listing.
        let job1 = Uuid::new_v4();
        let job2 = Uuid::new_v4();
        let long_body = "A".repeat(200);
        co.store_retry_draft(
            job1,
            rec1.id,
            inc1,
            ContentField::SoapNote,
            "soap",
            &long_body,
            r#"{"big":true}"#,
            0,
            "{}",
            "ollama",
            "m",
            "db_pool",
            "busy",
        )
        .unwrap();
        co.store_retry_draft(
            job2,
            rec2.id,
            inc2,
            ContentField::Letter,
            "letter",
            "short",
            "{}",
            0,
            "{}",
            "ollama",
            "m",
            "db_pool",
            "busy",
        )
        .unwrap();

        let rec1_summaries = co.list_retry_drafts_for_recording(rec1.id);
        assert_eq!(rec1_summaries.len(), 1);
        assert_eq!(rec1_summaries[0].job_id, job1);
        assert_eq!(rec1_summaries[0].body_preview.chars().count(), 161);
        assert!(rec1_summaries[0].body_preview.ends_with('…'));

        // Soft-delete rec1 -> retry_preserve_draft must NOT insert a ghost draft
        // onto the trashed row and must evict it from retry memory.
        {
            let conn = db.conn().unwrap();
            medical_db::recordings::RecordingsRepo::soft_delete(&conn, &rec1.id).unwrap();
        }
        assert!(co.retry_preserve_draft(job1).await.is_err());
        {
            let conn = db.conn().unwrap();
            let drafts = medical_db::generated_drafts::GeneratedDraftsRepo::list_summaries(
                &conn, &rec1.id, true,
            )
            .unwrap();
            assert!(
                drafts.is_empty(),
                "must never persist a ghost draft onto a trashed recording"
            );
        }
        assert_eq!(co.list_retry_drafts_for_recording(rec1.id).len(), 0);

        // Explicit discard removes job2 and unblocks exit barrier.
        assert!(co.discard_retry_draft(job2));
        assert!(!co.discard_retry_draft(job2));
        assert_eq!(co.persist_all_retry_drafts().await, 0);
    }

    /// #9.4: atomic `reserve_retry_capacity_with_mode(true)` never transiently
    /// spikes `outstanding_publish_reservations()` and enforces seal + cap
    /// atomically under the single `retry_state` mutex.
    #[test]
    fn atomic_pre_inference_reservation_never_spikes_publish_count_and_honors_seal() {
        let db = Arc::new(medical_db::Database::open_in_memory().unwrap());
        let co = EditCoordinator::new(db);

        let pre = co.reserve_retry_capacity_with_mode(true).unwrap();
        assert_eq!(co.outstanding_reservations(), 1);
        assert_eq!(co.outstanding_publish_reservations(), 0);

        co.seal_producer_admission();
        assert!(co.reserve_retry_capacity_with_mode(true).is_err());
        assert!(co.reserve_retry_capacity_with_mode(false).is_err());

        co.unseal_producer_admission();
        let mut guards = vec![pre];
        while let Ok(g) = co.reserve_retry_capacity_with_mode(true) {
            guards.push(g);
        }
        assert_eq!(guards.len(), MAX_RETRY_DRAFTS);
        assert_eq!(co.outstanding_reservations(), MAX_RETRY_DRAFTS);
        assert_eq!(co.outstanding_publish_reservations(), 0);
        drop(guards);
        assert_eq!(co.outstanding_reservations(), 0);
    }

    /// #9.16: `resolve_rendezvous_ack_authenticated` rejects spoofed webviews
    /// and unknown/retired sessions while accepting the owning webview.
    #[tokio::test]
    async fn resolve_rendezvous_ack_authenticated_enforces_trusted_webview() {
        let db = Arc::new(medical_db::Database::open_in_memory().unwrap());
        let co = EditCoordinator::new(db);
        let owner_ctx = TrustedContext {
            webview_label: "main".into(),
        };
        let spoof_ctx = TrustedContext {
            webview_label: "other-webview".into(),
        };
        let session = co.begin_session(&owner_ctx).await.unwrap();
        let nonce = Uuid::new_v4();

        let err = co
            .resolve_rendezvous_ack_authenticated(
                &spoof_ctx,
                nonce,
                RendezvousAck {
                    session_id: session.session_id,
                    clean: true,
                    has_unresolved_local_work: false,
                },
            )
            .await
            .expect_err("spoofed webview must be refused");
        assert!(matches!(err, CoordinatorError::SpoofedWebview { .. }));

        let ok = co
            .resolve_rendezvous_ack_authenticated(
                &owner_ctx,
                nonce,
                RendezvousAck {
                    session_id: session.session_id,
                    clean: true,
                    has_unresolved_local_work: false,
                },
            )
            .await
            .expect("owning webview must authenticate");
        assert!(!ok, "unknown nonce returns Ok(false)");
    }

    #[tokio::test]
    async fn persist_all_retry_drafts_counts_eviction_as_progress_and_respects_discard() {
        let db = Arc::new(medical_db::Database::open_in_memory().unwrap());
        let co = EditCoordinator::new(Arc::clone(&db));

        let trashed_rec = medical_core::types::recording::Recording::new(
            "trashed.wav",
            std::path::PathBuf::from("/tmp/trashed.wav"),
        );
        let active_rec = medical_core::types::recording::Recording::new(
            "active.wav",
            std::path::PathBuf::from("/tmp/active.wav"),
        );
        let (trashed_inc, active_inc) = {
            let conn = db.conn().unwrap();
            medical_db::recordings::RecordingsRepo::insert(&conn, &trashed_rec).unwrap();
            medical_db::recordings::RecordingsRepo::insert(&conn, &active_rec).unwrap();
            let t_inc = ContentIdentityRepo::snapshot(&conn, &trashed_rec.id)
                .unwrap()
                .incarnation;
            let a_inc = ContentIdentityRepo::snapshot(&conn, &active_rec.id)
                .unwrap()
                .incarnation;
            medical_db::recordings::RecordingsRepo::soft_delete(&conn, &trashed_rec.id).unwrap();
            (t_inc, a_inc)
        };

        let job_trashed = Uuid::new_v4();
        let job_active = Uuid::new_v4();
        let job_discarded = Uuid::new_v4();

        co.store_retry_draft(
            job_trashed,
            trashed_rec.id,
            trashed_inc,
            ContentField::SoapNote,
            "soap",
            "trashed draft",
            "{}",
            0,
            "{}",
            "ollama",
            "m",
            "db_pool",
            "busy",
        )
        .unwrap();
        co.store_retry_draft(
            job_active,
            active_rec.id,
            active_inc,
            ContentField::SoapNote,
            "soap",
            "active draft",
            "{}",
            0,
            "{}",
            "ollama",
            "m",
            "db_pool",
            "busy",
        )
        .unwrap();
        co.store_retry_draft(
            job_discarded,
            active_rec.id,
            active_inc,
            ContentField::Referral,
            "referral",
            "discarded draft",
            "{}",
            0,
            "{}",
            "ollama",
            "m",
            "db_pool",
            "busy",
        )
        .unwrap();

        // Explicitly discard job_discarded before shutdown drain.
        assert!(co.discard_retry_draft(job_discarded));
        assert!(
            co.retry_preserve_draft(job_discarded).await.is_err(),
            "discarded retry draft must not persist"
        );

        // Shutdown drain evicts job_trashed and persists job_active, settling to 0.
        assert_eq!(co.persist_all_retry_drafts().await, 0);
        assert_eq!(co.retry_draft_count(), 0);

        let conn = db.conn().unwrap();
        let saved = GeneratedDraftsRepo::list_summaries(&conn, &active_rec.id, true).unwrap();
        assert_eq!(saved.len(), 1);
        assert_eq!(saved[0].job_id, job_active);
        assert!(
            GeneratedDraftsRepo::list_summaries(&conn, &trashed_rec.id, true)
                .unwrap()
                .is_empty()
        );
    }

    /// #138.2 regression: when an outer timeout cancels `retry_preserve_draft`
    /// while `spawn_blocking` is already in flight, the blocking thread still
    /// finishes `tx.commit()` (or terminal eviction) and MUST remove `job_id`
    /// from `retry_state.drafts` inside the blocking closure so the draft is
    /// never duplicated in both SQLite and `retry_state`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn retry_preserve_draft_removes_from_retry_state_even_if_outer_future_cancelled() {
        let db = Arc::new(medical_db::Database::open_in_memory().unwrap());
        let co = EditCoordinator::new(Arc::clone(&db));

        let active_rec = medical_core::types::recording::Recording::new(
            "cancel-commit.wav",
            std::path::PathBuf::from("/tmp/cancel-commit.wav"),
        );
        let trashed_rec = medical_core::types::recording::Recording::new(
            "cancel-evict.wav",
            std::path::PathBuf::from("/tmp/cancel-evict.wav"),
        );
        let (active_inc, trashed_inc) = {
            let conn = db.conn().unwrap();
            medical_db::recordings::RecordingsRepo::insert(&conn, &active_rec).unwrap();
            medical_db::recordings::RecordingsRepo::insert(&conn, &trashed_rec).unwrap();
            let a_inc = ContentIdentityRepo::snapshot(&conn, &active_rec.id)
                .unwrap()
                .incarnation;
            let t_inc = ContentIdentityRepo::snapshot(&conn, &trashed_rec.id)
                .unwrap()
                .incarnation;
            medical_db::recordings::RecordingsRepo::soft_delete(&conn, &trashed_rec.id).unwrap();
            (a_inc, t_inc)
        };

        // 1. Committed draft cancelled by outer timeout.
        let job_commit = Uuid::new_v4();
        co.store_retry_draft(
            job_commit,
            active_rec.id,
            active_inc,
            ContentField::SoapNote,
            "soap",
            "SOAP body surviving outer cancel",
            "{}",
            0,
            "{}",
            "ollama",
            "m",
            "db_pool",
            "busy",
        )
        .unwrap();

        let (entered, release) =
            co.pause_next_retry_persist(RetryPersistPausePoint::BeforeCommitLock);
        let co_bg = co.clone();
        let task = tokio::spawn(async move { co_bg.retry_preserve_draft(job_commit).await });
        entered
            .recv_timeout(std::time::Duration::from_secs(2))
            .expect("blocking task must reach pre-commit pause");

        // Cancel the outer future while `spawn_blocking` is in flight!
        task.abort();
        let _ = task.await;
        // Release the blocking thread so it completes `tx.commit()`.
        release.send(()).unwrap();

        // Wait briefly for the blocking thread to finish commit + removal.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while co.retry_draft_count() > 0 && std::time::Instant::now() < deadline {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert_eq!(
            co.retry_draft_count(),
            0,
            "committed draft must be removed from retry_state inside spawn_blocking even after outer cancellation"
        );
        {
            let conn = db.conn().unwrap();
            assert!(
                GeneratedDraftsRepo::find_by_job_id(&conn, &job_commit)
                    .unwrap()
                    .is_some(),
                "draft must be durably committed in SQLite"
            );
        }

        // 2. Terminal eviction (`EvictedNotActive`) cancelled by outer timeout.
        let job_evict = Uuid::new_v4();
        co.store_retry_draft(
            job_evict,
            trashed_rec.id,
            trashed_inc,
            ContentField::SoapNote,
            "soap",
            "Trashed draft",
            "{}",
            0,
            "{}",
            "ollama",
            "m",
            "db_pool",
            "busy",
        )
        .unwrap();

        let (entered2, release2) =
            co.pause_next_retry_persist(RetryPersistPausePoint::BeforeTerminalEviction);
        let co_bg2 = co.clone();
        let task2 = tokio::spawn(async move { co_bg2.retry_preserve_draft(job_evict).await });
        entered2
            .recv_timeout(std::time::Duration::from_secs(2))
            .expect("blocking task must reach terminal eviction pause");
        task2.abort();
        let _ = task2.await;
        release2.send(()).unwrap();

        let deadline2 = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while co.retry_draft_count() > 0 && std::time::Instant::now() < deadline2 {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert_eq!(
            co.retry_draft_count(),
            0,
            "terminally evicted draft must be removed inside spawn_blocking even after outer cancellation"
        );
    }

    /// #138.3 regression: `retry_preserve_draft` holds the leaf `retry_state`
    /// mutex atomically across final presence check, `tx.commit()`, and
    /// `drafts.remove(&job_id)` so concurrent `discard_retry_draft` can never
    /// race `tx.commit()` and resurrect a discarded draft.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn retry_preserve_draft_serializes_commit_and_removal_against_concurrent_discard() {
        let db = Arc::new(medical_db::Database::open_in_memory().unwrap());
        let co = EditCoordinator::new(Arc::clone(&db));

        let rec = medical_core::types::recording::Recording::new(
            "toctou.wav",
            std::path::PathBuf::from("/tmp/toctou.wav"),
        );
        let inc = {
            let conn = db.conn().unwrap();
            medical_db::recordings::RecordingsRepo::insert(&conn, &rec).unwrap();
            ContentIdentityRepo::snapshot(&conn, &rec.id)
                .unwrap()
                .incarnation
        };

        // Case A: discard arrives BEFORE the atomic commit lock -> discard
        // returns `true` and `retry_preserve_draft` rolls back (draft NEVER persisted).
        let job_a = Uuid::new_v4();
        co.store_retry_draft(
            job_a,
            rec.id,
            inc,
            ContentField::SoapNote,
            "soap",
            "Discarded before commit",
            "{}",
            0,
            "{}",
            "ollama",
            "m",
            "db_pool",
            "busy",
        )
        .unwrap();

        let (entered_a, release_a) =
            co.pause_next_retry_persist(RetryPersistPausePoint::BeforeCommitLock);
        let co_a = co.clone();
        let task_a = tokio::spawn(async move { co_a.retry_preserve_draft(job_a).await });
        entered_a
            .recv_timeout(std::time::Duration::from_secs(2))
            .expect("must reach BeforeCommitLock");
        assert!(
            co.discard_retry_draft(job_a),
            "discard before lock must return true"
        );
        release_a.send(()).unwrap();

        let err_a = task_a
            .await
            .unwrap()
            .expect_err("discarded draft must not commit");
        assert!(err_a.contains("discarded"), "unexpected error: {err_a}");
        {
            let conn = db.conn().unwrap();
            assert!(
                GeneratedDraftsRepo::find_by_job_id(&conn, &job_a)
                    .unwrap()
                    .is_none(),
                "discarded draft must never be resurrected in SQLite"
            );
        }

        // Case B: `retry_preserve_draft` ALREADY acquired the atomic commit lock
        // before `discard_retry_draft` runs -> `discard_retry_draft` MUST block
        // until `tx.commit()` + `drafts.remove(&job_b)` complete and return `false`
        // (never falsely claiming "discarded" for a committed draft).
        let job_b = Uuid::new_v4();
        co.store_retry_draft(
            job_b,
            rec.id,
            inc,
            ContentField::Letter,
            "letter",
            "Committed atomically under lock",
            "{}",
            0,
            "{}",
            "ollama",
            "m",
            "db_pool",
            "busy",
        )
        .unwrap();

        let (entered_b, release_b) =
            co.pause_next_retry_persist(RetryPersistPausePoint::InsideCommitLockBeforeCommit);
        let co_b = co.clone();
        let task_b = tokio::spawn(async move { co_b.retry_preserve_draft(job_b).await });
        entered_b
            .recv_timeout(std::time::Duration::from_secs(2))
            .expect("must reach InsideCommitLockBeforeCommit");

        // Launch concurrent `discard_retry_draft` on an OS thread; it must block
        // on `retry_state` until `tx.commit()` + `remove` release the lock.
        let co_discard = co.clone();
        let (discard_done_tx, discard_done_rx) = std::sync::mpsc::sync_channel(1);
        let discard_thread = std::thread::spawn(move || {
            let removed = co_discard.discard_retry_draft(job_b);
            let _ = discard_done_tx.send(removed);
        });

        // Confirm `discard_retry_draft` cannot slip past the held commit lock.
        assert!(
            discard_done_rx
                .recv_timeout(std::time::Duration::from_millis(80))
                .is_err(),
            "discard_retry_draft must block while retry_preserve_draft holds retry_state across tx.commit()"
        );

        release_b.send(()).unwrap();
        task_b
            .await
            .unwrap()
            .expect("retry_preserve_draft must commit cleanly");
        let discard_result = discard_done_rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .expect("discard thread must unblock after commit");
        discard_thread.join().unwrap();
        assert!(
            !discard_result,
            "concurrent discard arriving during atomic commit must return false (draft committed, not discarded)"
        );
        assert_eq!(co.retry_draft_count(), 0);
        {
            let conn = db.conn().unwrap();
            assert!(
                GeneratedDraftsRepo::find_by_job_id(&conn, &job_b)
                    .unwrap()
                    .is_some(),
                "committed draft must exist in SQLite"
            );
        }
    }
}
