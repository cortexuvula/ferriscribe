//! Typed edit-protocol command bridge (Stage15 E1b,
//! selected-e1-runtime-contract §2).
//!
//! Six public commands with camelCase payloads and tagged camelCase
//! results: `begin_edit_session`, `register_edit_operation`,
//! `save_edit_operation`, `acknowledge_edit_operation`,
//! `get_edit_operation_status`, `retire_edit_session`.
//!
//! The bridge is THIN by contract: it extracts the actual injected
//! webview identity (`tauri::Webview::label()` — server-side trust,
//! never a caller-controlled owner label), parses the decimal-string
//! wire, and delegates to the production [`EditCoordinator`] core.
//! Tests exercise the coordinator core with an explicit synthetic
//! trusted context; they do not pretend that seam is native IPC.
//!
//! Decimal wire: `sequence` and `expectedGeneration` cross the boundary
//! as STRINGS (a JS number cannot represent the full i64 range) and are
//! checked with canonical parsing — signs, leading zeros, fractions and
//! overflow refuse; nothing is normalized.

use medical_core::error::{AppError, AppResult};
use medical_db::content_edit::EditReceipt;
use medical_db::content_identity::ContentField;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::edit_coordinator::{OperationStatus, RegisterOutcome, SaveOutcome, TrustedContext};
use crate::state::AppState;

/// Parse a UUID from the wire, mapping to the app error type.
fn uuid(field: &str, value: &str) -> Result<Uuid, AppError> {
    Uuid::parse_str(value)
        .map_err(|e| AppError::InvalidInput(format!("invalid {field} {value:?}: {e}")))
}

fn ctx_of(webview: &tauri::Webview) -> TrustedContext {
    // The ACTUAL injected webview identity from the Tauri context —
    // the coordinator binds every session to this label and refuses a
    // different webview presenting the same session id.
    TrustedContext {
        webview_label: webview.label().to_string(),
    }
}

// ── Wire shapes (camelCase) ─────────────────────────────────────────

/// The literal wire payload for `register_edit_operation` and
/// `acknowledge_edit_operation`. STRICT by contract (§2 / E15-2):
/// an unknown wire key REFUSES deserialization — no silent
/// normalization, no dropped keys (R3 repair P-1; the pre-R3 struct
/// silently ignored unknown fields). No `#[serde(flatten)]` is (or may
/// ever be) used here — it is incompatible with `deny_unknown_fields`.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RegisterEditOperationPayload {
    pub operation_id: String,
    pub app_epoch: String,
    pub session_id: String,
    pub recording_id: String,
    pub incarnation: String,
    pub field: String,
    pub sequence: String,
    pub expected_generation: String,
    pub value: String,
}

/// The durable receipt as it crosses the wire: exact envelope, backend
/// digest, resulting identity — every integer as a decimal STRING.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EditReceiptWire {
    pub operation_id: String,
    pub app_epoch: String,
    pub session_id: String,
    pub recording_id: String,
    pub incarnation: String,
    pub field: &'static str,
    pub sequence: String,
    pub value_digest: String,
    pub expected_generation: String,
    pub result_generation: String,
    pub outcome: &'static str,
}

impl EditReceiptWire {
    /// Map a durable receipt to its wire shape. pub(crate) so the E1b
    /// test battery can prove the ACTUAL production mapping's decimal
    /// echo (Stage15 closure E15-2) — not a test-side re-implementation.
    pub(crate) fn of(receipt: &EditReceipt) -> Self {
        Self {
            operation_id: receipt.operation.operation_id.to_string(),
            app_epoch: receipt.operation.app_epoch.to_string(),
            session_id: receipt.operation.session_id.to_string(),
            recording_id: receipt.operation.recording_id.to_string(),
            incarnation: receipt.operation.incarnation.to_string(),
            field: receipt.operation.field.as_str(),
            sequence: receipt.operation.sequence.to_string(),
            value_digest: receipt.value_digest.clone(),
            expected_generation: receipt.operation.expected_generation.to_string(),
            result_generation: receipt.result_generation.to_string(),
            outcome: receipt.outcome.as_str(),
        }
    }
}

#[derive(Debug, Serialize)]
#[serde(tag = "status", rename_all = "camelCase")]
pub enum RegisterEditOperationResult {
    /// Accepted into the registry (or an exact idempotent duplicate —
    /// the `duplicate` flag distinguishes them).
    Accepted {
        duplicate: bool,
        #[serde(flatten)]
        operation: OperationKeyWire,
    },
    /// Fenced by a newer registered sequence in the same session+target.
    Stale {
        highwater: String,
        #[serde(flatten)]
        operation: OperationKeyWire,
    },
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OperationKeyWire {
    pub operation_id: String,
    pub app_epoch: String,
    pub session_id: String,
    pub recording_id: String,
    pub incarnation: String,
    pub field: &'static str,
    pub sequence: String,
}

impl OperationKeyWire {
    fn key_of(operation: &medical_db::content_edit::EditOperation) -> Self {
        Self {
            operation_id: operation.operation_id.to_string(),
            app_epoch: operation.app_epoch.to_string(),
            session_id: operation.session_id.to_string(),
            recording_id: operation.recording_id.to_string(),
            incarnation: operation.incarnation.to_string(),
            field: operation.field.as_str(),
            sequence: operation.sequence.to_string(),
        }
    }
}

#[derive(Debug, Serialize)]
#[serde(tag = "status", rename_all = "camelCase")]
pub enum SaveEditOperationResult {
    /// First actual commit: text, metadata, LWW, identity and receipt
    /// landed in one transaction.
    Applied { receipt: EditReceiptWire },
    /// Exact durable replay of an already-committed operation: the
    /// ORIGINAL receipt, no second write.
    Replayed { receipt: EditReceiptWire },
    /// Fenced by a newer registered operation; never committable.
    Stale { highwater: String },
    /// The expected identity moved; the value is retained unsaved.
    Conflict { current_generation: String },
    /// Refused before any DB mutation (session/epoch/envelope).
    Refused { reason: String },
    /// The transaction failed and rolled back atomically; retryable —
    /// the operation and its value are retained in the registry.
    Failed { reason: String, retryable: bool },
}

#[derive(Debug, Serialize)]
#[serde(tag = "status", rename_all = "camelCase")]
pub enum EditOperationStatusResult {
    Pending,
    InFlight,
    Applied {
        receipt: Box<EditReceiptWire>,
        acknowledged: bool,
    },
    Stale,
    Conflict {
        current_generation: String,
    },
    Failed {
        reason: String,
    },
    Refused {
        reason: String,
    },
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BeginEditSessionResult {
    pub session_id: String,
    pub app_epoch: String,
}

// ── Commands ────────────────────────────────────────────────────────

/// Register readiness only after BOTH frontend listeners are installed.
#[tauri::command]
pub async fn ready_edit_frontier(
    webview: tauri::Webview,
    state: tauri::State<'_, AppState>,
    session_id: String,
) -> AppResult<()> {
    state
        .edit_coordinator
        .ready_frontier(&ctx_of(&webview), uuid("sessionId", &session_id)?)
        .await
        .map_err(AppError::from)
}

#[tauri::command]
pub async fn acknowledge_edit_frontier(
    webview: tauri::Webview,
    state: tauri::State<'_, AppState>,
    attempt: String,
) -> AppResult<()> {
    state
        .edit_coordinator
        .acknowledge_frontier(&ctx_of(&webview), uuid("attempt", &attempt)?)
        .await
        .map_err(AppError::from)
}

/// AppState injection fails closed on recovery/fatal/unavailable boot.
#[tauri::command]
pub async fn get_edit_content_identities(
    webview: tauri::Webview,
    state: tauri::State<'_, AppState>,
    session_id: String,
    recording_id: String,
) -> AppResult<crate::edit_coordinator::IdentityRead> {
    state
        .edit_coordinator
        .read_content_identities(
            &ctx_of(&webview),
            uuid("sessionId", &session_id)?,
            uuid("recordingId", &recording_id)?,
        )
        .await
        .map_err(AppError::from)
}

/// Begin an edit session. The session UUID is issued by the BACKEND and
/// bound server-side to the live app epoch and the actual webview
/// identity — the caller controls neither.
#[tauri::command]
pub async fn begin_edit_session(
    webview: tauri::Webview,
    state: tauri::State<'_, AppState>,
) -> AppResult<BeginEditSessionResult> {
    let info = state
        .edit_coordinator
        .begin_session(&ctx_of(&webview))
        .await
        .map_err(AppError::from)?;
    Ok(BeginEditSessionResult {
        session_id: info.session_id.to_string(),
        app_epoch: info.app_epoch.to_string(),
    })
}

/// Register an immutable edit operation. Malformed envelopes (unknown
/// field, non-canonical decimals, out-of-range sequence, over-cap
/// value) refuse before any registry or DB mutation.
#[tauri::command]
pub async fn register_edit_operation(
    webview: tauri::Webview,
    state: tauri::State<'_, AppState>,
    payload: RegisterEditOperationPayload,
) -> AppResult<RegisterEditOperationResult> {
    let field = ContentField::from_str_exact(&payload.field).ok_or_else(|| {
        AppError::InvalidInput(format!(
            "field {:?} is outside the closed seven-field vocabulary",
            payload.field
        ))
    })?;
    let request = crate::edit_coordinator::RegisterRequest {
        operation_id: uuid("operationId", &payload.operation_id)?,
        app_epoch: uuid("appEpoch", &payload.app_epoch)?,
        session_id: uuid("sessionId", &payload.session_id)?,
        recording_id: uuid("recordingId", &payload.recording_id)?,
        incarnation: uuid("incarnation", &payload.incarnation)?,
        field,
        sequence: payload.sequence,
        expected_generation: payload.expected_generation,
        value: payload.value,
    };
    let (operation, outcome) = state
        .edit_coordinator
        .register_operation(&ctx_of(&webview), request)
        .await
        .map_err(AppError::from)?;
    Ok(match outcome {
        RegisterOutcome::Accepted => RegisterEditOperationResult::Accepted {
            duplicate: false,
            operation: OperationKeyWire::key_of(&operation),
        },
        RegisterOutcome::Duplicate => RegisterEditOperationResult::Accepted {
            duplicate: true,
            operation: OperationKeyWire::key_of(&operation),
        },
        RegisterOutcome::Stale { highwater } => RegisterEditOperationResult::Stale {
            highwater: highwater.to_string(),
            operation: OperationKeyWire::key_of(&operation),
        },
    })
}

/// Save one registered operation. The durable worker is backend-owned:
/// the awaiting caller may be cancelled without aborting it or losing
/// the work. Re-saving a committed operation replays its exact receipt.
#[tauri::command]
pub async fn save_edit_operation(
    webview: tauri::Webview,
    state: tauri::State<'_, AppState>,
    operation_id: String,
) -> AppResult<SaveEditOperationResult> {
    let operation_id = uuid("operationId", &operation_id)?;
    let outcome = state
        .edit_coordinator
        .save_operation(&ctx_of(&webview), &operation_id)
        .await
        .map_err(AppError::from)?;
    Ok(match outcome {
        SaveOutcome::Applied(receipt) => SaveEditOperationResult::Applied {
            receipt: EditReceiptWire::of(&receipt),
        },
        SaveOutcome::Replayed(receipt) => SaveEditOperationResult::Replayed {
            receipt: EditReceiptWire::of(&receipt),
        },
        SaveOutcome::Stale { highwater } => SaveEditOperationResult::Stale {
            highwater: highwater.to_string(),
        },
        SaveOutcome::Conflict { current_generation } => SaveEditOperationResult::Conflict {
            current_generation: current_generation.to_string(),
        },
        SaveOutcome::Refused(reason) => SaveEditOperationResult::Refused { reason },
        SaveOutcome::Failed { reason, retryable } => {
            SaveEditOperationResult::Failed { reason, retryable }
        }
    })
}

/// Acknowledge one operation by its EXACT key (operation UUID plus full
/// envelope — never recording/field alone). Only the exact operation is
/// marked acknowledged; no newer work is cleared or resurrected.
#[tauri::command]
pub async fn acknowledge_edit_operation(
    webview: tauri::Webview,
    state: tauri::State<'_, AppState>,
    payload: RegisterEditOperationPayload,
) -> AppResult<()> {
    let field = ContentField::from_str_exact(&payload.field).ok_or_else(|| {
        AppError::InvalidInput(format!("field {:?} is not a content field", payload.field))
    })?;
    let (operation, _value) = crate::edit_coordinator::RegisterRequest {
        operation_id: uuid("operationId", &payload.operation_id)?,
        app_epoch: uuid("appEpoch", &payload.app_epoch)?,
        session_id: uuid("sessionId", &payload.session_id)?,
        recording_id: uuid("recordingId", &payload.recording_id)?,
        incarnation: uuid("incarnation", &payload.incarnation)?,
        field,
        sequence: payload.sequence,
        expected_generation: payload.expected_generation,
        value: payload.value,
    }
    .into_operation()
    .map_err(AppError::from)?;
    state
        .edit_coordinator
        .acknowledge_operation(&ctx_of(&webview), &operation)
        .await
        .map_err(AppError::from)?;
    Ok(())
}

/// Read-only status of one operation, session-scoped.
#[tauri::command]
pub async fn get_edit_operation_status(
    webview: tauri::Webview,
    state: tauri::State<'_, AppState>,
    session_id: String,
    operation_id: String,
) -> AppResult<EditOperationStatusResult> {
    let session_id = uuid("sessionId", &session_id)?;
    let operation_id = uuid("operationId", &operation_id)?;
    let status = state
        .edit_coordinator
        .operation_status(&ctx_of(&webview), &session_id, &operation_id)
        .await
        .map_err(AppError::from)?;
    Ok(match status {
        OperationStatus::Pending => EditOperationStatusResult::Pending,
        OperationStatus::InFlight => EditOperationStatusResult::InFlight,
        OperationStatus::Applied {
            receipt,
            acknowledged,
        } => EditOperationStatusResult::Applied {
            receipt: Box::new(EditReceiptWire::of(&receipt)),
            acknowledged,
        },
        OperationStatus::Stale => EditOperationStatusResult::Stale,
        OperationStatus::Conflict { current_generation } => EditOperationStatusResult::Conflict {
            current_generation: current_generation.to_string(),
        },
        OperationStatus::Failed { reason } => EditOperationStatusResult::Failed { reason },
        OperationStatus::Refused { reason } => EditOperationStatusResult::Refused { reason },
    })
}

/// Retire an edit session. Refuses while any of its operations is
/// unresolved (pending/in-flight/failed/conflicting); on success all
/// further requests for the session refuse.
#[tauri::command]
pub async fn retire_edit_session(
    webview: tauri::Webview,
    state: tauri::State<'_, AppState>,
    session_id: String,
) -> AppResult<()> {
    let session_id = uuid("sessionId", &session_id)?;
    state
        .edit_coordinator
        .retire_session(&ctx_of(&webview), &session_id)
        .await
        .map_err(AppError::from)?;
    Ok(())
}
