//! Tauri commands for generated draft lifecycle management (Stage17 E2).
//!
//! Provides IPC endpoints for listing, viewing, applying, dismissing, and
//! retrying encrypted conflict drafts, plus the frontend responder for the
//! bounded producer publication rendezvous (`ack_producer_publish_rendezvous`).
//!
//! Stage17 R3 (C4/W1-lifecycle): apply is admitted through the shared
//! cross-writer target admission AFTER a bounded live-editor frontier
//! check; an explicit client `operationId` enables idempotent lost-ACK
//! replay; list/get/dismiss enforce Active recordings; session-memory
//! `preservation_failed` entries surface alongside persisted drafts; and
//! every generation number crosses the wire as a canonical decimal string
//! (selected-e2-runtime-contract §4.2).

use std::sync::Arc;

use medical_core::error::{AppError, AppResult};
use medical_db::content_identity::{ContentField, ContentIdentityRepo, FieldMutationIdentity};
use medical_db::generated_drafts::GeneratedDraftsRepo;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::edit_coordinator::RendezvousAck;
use crate::state::AppState;

/// Summary of one draft for list views. Generations are canonical decimal
/// STRINGS on the wire (never raw JSON numbers).
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DraftSummaryResponse {
    pub draft_id: String,
    pub job_id: String,
    pub recording_id: String,
    pub field: String,
    pub doc_type: String,
    pub body_preview: String,
    pub conflict_reason: String,
    pub lifecycle_state: String,
    /// "db" for persisted drafts, "retry_memory" for unpersisted
    /// session-memory entries (Retry Save Draft surface).
    pub source: String,
    pub created_at: String,
    pub resolved_at: Option<String>,
    pub captured_target_generation: String,
    pub observed_target_generation: String,
    pub provider_name: String,
    pub model_name: String,
}

/// Full draft details. Generations are canonical decimal strings.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DraftDetailResponse {
    pub draft_id: String,
    pub job_id: String,
    pub recording_id: String,
    pub incarnation: String,
    pub field: String,
    pub doc_type: String,
    pub body: String,
    pub bound_metadata_json: String,
    pub captured_target_generation: String,
    pub captured_inputs_json: String,
    pub observed_target_generation: String,
    pub provider_name: String,
    pub model_name: String,
    pub conflict_reason: String,
    pub lifecycle_state: String,
    pub created_at: String,
    pub resolved_at: Option<String>,
    pub applied_operation_id: Option<String>,
    pub applied_result_generation: Option<String>,
    /// Device-local encrypted backup notice, always shown.
    pub device_local_notice: String,
}

/// Request to apply a draft. `operation_id` is the caller-minted explicit
/// apply identity: a replay of the SAME id against an already-applied
/// draft is an idempotent success; any other non-`unapplied` state refuses.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ApplyDraftRequest {
    pub draft_id: String,
    pub expected_recording_id: String,
    pub expected_incarnation: String,
    pub expected_field: String,
    /// Canonical decimal string (never a JSON number — JS `number` loses
    /// precision past 2^53, and generations are i64).
    pub expected_generation: String,
    pub operation_id: Option<String>,
}

/// Result of an apply operation.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "status", rename_all = "camelCase")]
pub enum ApplyDraftResult {
    #[serde(rename = "applied")]
    Applied {
        #[serde(rename = "operationId")]
        operation_id: String,
        /// Canonical decimal string of the resulting generation.
        #[serde(rename = "resultGeneration")]
        result_generation: String,
    },
    #[serde(rename = "replayed")]
    /// Idempotent replay of the exact same operation on an already-applied
    /// draft (lost-ACK recovery) — no second mutation was performed.
    Replayed {
        #[serde(rename = "operationId")]
        operation_id: String,
        #[serde(rename = "resultGeneration")]
        result_generation: String,
    },
    #[serde(rename = "conflict")]
    Conflict {
        message: String,
        /// Canonical decimal string of the current on-disk generation.
        #[serde(rename = "currentGeneration")]
        current_generation: String,
    },
    #[serde(rename = "error")]
    Error { message: String },
}

/// Request to dismiss a draft.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DismissDraftRequest {
    pub draft_id: String,
}

/// Request to retry preservation of an in-memory draft.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RetryDraftRequest {
    pub job_id: String,
}

/// Acknowledge a producer publication rendezvous from the frontend
/// participant (editParticipant). The participant reports whether its
/// local frontier for `(recording_id, incarnation, field)` — including
/// input fields — is clean.
#[tauri::command]
pub async fn ack_producer_publish_rendezvous(
    state: tauri::State<'_, AppState>,
    nonce: String,
    session_id: String,
    clean: bool,
    has_unresolved_local_work: bool,
) -> AppResult<bool> {
    let nonce = Uuid::parse_str(&nonce)
        .map_err(|e| AppError::InvalidInput(format!("Invalid rendezvous nonce: {e}")))?;
    let session_id = Uuid::parse_str(&session_id)
        .map_err(|e| AppError::InvalidInput(format!("Invalid session id: {e}")))?;
    Ok(state.edit_coordinator.resolve_rendezvous_ack(
        nonce,
        RendezvousAck {
            session_id,
            clean,
            has_unresolved_local_work,
        },
    ))
}

fn body_preview(body: &str) -> String {
    let trimmed = body.trim();
    let chars: Vec<char> = trimmed.chars().take(160).collect();
    let mut preview: String = chars.into_iter().collect();
    if trimmed.chars().count() > 160 {
        preview.push('…');
    }
    preview
}

fn recording_is_active(conn: &rusqlite::Connection, recording_id: &Uuid) -> bool {
    conn.query_row(
        "SELECT deleted_at IS NULL FROM recordings WHERE id = ?1",
        [recording_id.to_string()],
        |r| r.get(0),
    )
    .unwrap_or(false)
}

/// List generated drafts for a recording.
///
/// W1-lifecycle: only Active recordings serve normal draft review — a
/// trashed recording returns an empty list (its rows stay retained across
/// soft-delete and reappear on restore). Session-memory `preservation_
/// failed` entries for the recording are surfaced alongside persisted
/// drafts so the Retry Save Draft control has data.
#[tauri::command]
pub async fn list_generated_drafts(
    state: tauri::State<'_, AppState>,
    recording_id: String,
    include_resolved: Option<bool>,
) -> AppResult<Vec<DraftSummaryResponse>> {
    let uuid = Uuid::parse_str(&recording_id)
        .map_err(|e| AppError::InvalidInput(format!("Invalid recording ID: {e}")))?;
    let include_resolved = include_resolved.unwrap_or(false);
    let db = Arc::clone(&state.db);

    let mut summaries = tokio::task::spawn_blocking(move || -> AppResult<Vec<_>> {
        let conn = db.conn()?;
        let drafts = GeneratedDraftsRepo::list_summaries(&conn, &uuid, include_resolved)?;
        let mut result = Vec::with_capacity(drafts.len());
        for s in drafts {
            // body preview requires the full row; fetch the body via detail.
            let body = GeneratedDraftsRepo::find_by_draft_id(&conn, &s.draft_id)?
                .map(|d| d.body)
                .unwrap_or_default();
            result.push(DraftSummaryResponse {
                draft_id: s.draft_id.to_string(),
                job_id: s.job_id.to_string(),
                recording_id: s.recording_id.to_string(),
                field: s.field,
                doc_type: s.doc_type,
                body_preview: body_preview(&body),
                conflict_reason: s.conflict_reason,
                lifecycle_state: s.lifecycle_state,
                source: "db".into(),
                created_at: s.created_at,
                resolved_at: s.resolved_at,
                captured_target_generation: s.captured_target_generation.to_string(),
                observed_target_generation: s.observed_target_generation.to_string(),
                provider_name: s.provider_name,
                model_name: s.model_name,
            });
        }
        Ok(result)
    })
    .await
    .map_err(crate::commands::join_err)??;

    // Trash check AFTER the DB read: a trashed recording hides Active
    // review (rows stay retained).
    {
        let db = Arc::clone(&state.db);
        let rid = uuid;
        let active = tokio::task::spawn_blocking(move || -> AppResult<bool> {
            let conn = db.conn()?;
            Ok(recording_is_active(&conn, &rid))
        })
        .await
        .map_err(crate::commands::join_err)??;
        if !active {
            return Ok(Vec::new());
        }
    }

    // Session-memory retry entries for this recording (Retry Save Draft).
    for entry in state.edit_coordinator.list_retry_drafts() {
        if entry.recording_id == uuid {
            summaries.push(DraftSummaryResponse {
                draft_id: String::new(), // not yet persisted — keyed by job
                job_id: entry.job_id.to_string(),
                recording_id: entry.recording_id.to_string(),
                field: entry.field.as_str().to_string(),
                doc_type: entry.doc_type,
                body_preview: body_preview(&entry.body),
                conflict_reason: entry.conflict_reason,
                lifecycle_state: "preservation_failed".into(),
                source: "retry_memory".into(),
                created_at: entry.created_at,
                resolved_at: None,
                captured_target_generation: entry.captured_target_generation.to_string(),
                observed_target_generation: entry.observed_target_generation.to_string(),
                provider_name: entry.provider_name,
                model_name: entry.model_name,
            });
        }
    }

    Ok(summaries)
}

/// Get full details for one generated draft.
///
/// W1-lifecycle: refuses when the draft's owning recording is in Trash
/// (rows remain stored; they reappear on restore).
#[tauri::command]
pub async fn get_generated_draft(
    state: tauri::State<'_, AppState>,
    draft_id: String,
) -> AppResult<DraftDetailResponse> {
    let uuid = Uuid::parse_str(&draft_id)
        .map_err(|e| AppError::InvalidInput(format!("Invalid draft ID: {e}")))?;
    let db = Arc::clone(&state.db);

    let detail = tokio::task::spawn_blocking(move || -> AppResult<DraftDetailResponse> {
        let conn = db.conn()?;
        let draft = GeneratedDraftsRepo::find_by_draft_id(&conn, &uuid)?
            .ok_or_else(|| AppError::Other(format!("Draft {draft_id} not found")))?;

        if !recording_is_active(&conn, &draft.recording_id) {
            return Err(AppError::Other(format!(
                "Draft {} belongs to a recording in Trash; it reappears after restore",
                draft.draft_id
            )));
        }

        Ok(DraftDetailResponse {
            draft_id: draft.draft_id.to_string(),
            job_id: draft.job_id.to_string(),
            recording_id: draft.recording_id.to_string(),
            incarnation: draft.incarnation.to_string(),
            field: draft.field.as_str().to_string(),
            doc_type: draft.doc_type,
            body: draft.body,
            bound_metadata_json: draft.bound_metadata_json,
            captured_target_generation: draft.captured_target_generation.to_string(),
            captured_inputs_json: draft.captured_inputs_json,
            observed_target_generation: draft.observed_target_generation.to_string(),
            provider_name: draft.provider_name,
            model_name: draft.model_name,
            conflict_reason: draft.conflict_reason.as_str().to_string(),
            lifecycle_state: draft.lifecycle_state.as_str().to_string(),
            created_at: draft.created_at.to_rfc3339(),
            resolved_at: draft.resolved_at.map(|dt| dt.to_rfc3339()),
            applied_operation_id: draft.applied_operation_id.map(|id| id.to_string()),
            applied_result_generation: draft.applied_result_generation.map(|g| g.to_string()),
            device_local_notice: "Conflict drafts are stored encrypted on this device \
                (and included in encrypted backups), never synced automatically to other \
                devices."
                .into(),
        })
    })
    .await
    .map_err(crate::commands::join_err)??;

    Ok(detail)
}

/// Parse the draft's captured input fields for the rendezvous check.
fn captured_input_fields(captured_inputs_json: &str) -> Vec<ContentField> {
    let parsed: serde_json::Value = serde_json::from_str(captured_inputs_json).unwrap_or_default();
    parsed
        .as_object()
        .map(|map| {
            map.keys()
                .filter_map(|k| ContentField::from_str_exact(k))
                .collect()
        })
        .unwrap_or_default()
}

/// Apply a generated draft — installing its body and bound metadata
/// atomically, checking for intervening edits first.
///
/// C4: The expected identity MUST be derived from the draft's own target
/// tuple (recording_id, incarnation, field). The user-supplied
/// expectedTargetIdentity is validated against the draft to prevent
/// cross-recording or cross-field apply exploits.
///
/// Stage17 R3:
/// - an explicit client `operationId` is honored — replaying the SAME id
///   against an already-applied draft returns idempotent `replayed`;
/// - the bounded live-editor frontier check runs BEFORE the transaction so
///   unsaved typing since the draft dialog opened is never overwritten;
/// - the shared cross-writer target admission is held across the
///   `IMMEDIATE` transaction (same lock producer publishes take).
#[tauri::command]
pub async fn apply_generated_draft(
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
    request: ApplyDraftRequest,
) -> AppResult<ApplyDraftResult> {
    apply_generated_draft_inner(Some(&app), &state, request).await
}

pub(crate) async fn apply_generated_draft_inner(
    app: Option<&tauri::AppHandle>,
    state: &AppState,
    request: ApplyDraftRequest,
) -> AppResult<ApplyDraftResult> {
    let draft_id = Uuid::parse_str(&request.draft_id)
        .map_err(|e| AppError::InvalidInput(format!("Invalid draft ID: {e}")))?;
    let expected_recording_id = Uuid::parse_str(&request.expected_recording_id)
        .map_err(|e| AppError::InvalidInput(format!("Invalid recording ID: {e}")))?;
    let expected_field =
        ContentField::from_str_exact(&request.expected_field).ok_or_else(|| {
            AppError::InvalidInput(format!("Unknown field: {}", request.expected_field))
        })?;
    let operation_id = match &request.operation_id {
        Some(s) => Some(
            Uuid::parse_str(s)
                .map_err(|e| AppError::InvalidInput(format!("Invalid operation ID: {e}")))?,
        ),
        None => None,
    };

    // C4 (R4): canonical decimal string parsing — never accept a JSON number,
    // and never silently round through JS `number`.
    let expected_generation =
        medical_db::content_edit::parse_canonical_decimal(&request.expected_generation, i64::MAX)
            .ok_or_else(|| {
            AppError::InvalidInput(
                "expectedGeneration is not a canonical decimal string".to_string(),
            )
        })?;

    // Load the draft first to derive the expected target tuple and the
    // captured input fields for the frontier check.
    let draft = {
        let db = Arc::clone(&state.db);
        tokio::task::spawn_blocking(
            move || -> AppResult<medical_db::generated_drafts::GeneratedDraft> {
                let conn = db.conn()?;
                GeneratedDraftsRepo::find_by_draft_id(&conn, &draft_id)?
                    .ok_or_else(|| AppError::Other(format!("Draft {draft_id} not found")))
            },
        )
        .await
        .map_err(crate::commands::join_err)??
    };

    // Verify user-supplied expectedTargetIdentity matches the draft's target.
    if draft.recording_id != expected_recording_id {
        return Ok(ApplyDraftResult::Conflict {
            message: "Draft recording_id does not match the expected recording".into(),
            current_generation: expected_generation.to_string(),
        });
    }
    if draft.field != expected_field {
        return Ok(ApplyDraftResult::Conflict {
            message: "Draft field does not match the expected field".into(),
            current_generation: expected_generation.to_string(),
        });
    }

    // Verify the expected incarnation matches the draft's incarnation.
    let expected_incarnation = Uuid::parse_str(&request.expected_incarnation)
        .map_err(|e| AppError::Other(format!("Invalid incarnation: {e}")))?;
    if draft.incarnation != expected_incarnation {
        return Ok(ApplyDraftResult::Conflict {
            message:
                "Draft incarnation does not match — recording may have been purged and reinserted"
                    .into(),
            current_generation: expected_generation.to_string(),
        });
    }

    // Idempotent lost-ACK replay: the exact same operation id on an
    // already-applied draft returns the original result without a second
    // mutation. Any other non-unapplied state refuses.
    match draft.lifecycle_state {
        medical_db::generated_drafts::DraftLifecycle::Applied => {
            if draft.applied_operation_id == operation_id {
                return Ok(ApplyDraftResult::Replayed {
                    operation_id: operation_id.map(|id| id.to_string()).unwrap_or_default(),
                    result_generation: draft
                        .applied_result_generation
                        .map(|g| g.to_string())
                        .unwrap_or_default(),
                });
            }
            return Ok(ApplyDraftResult::Conflict {
                message: format!(
                    "Draft is already applied under a different operation ({:?})",
                    draft.applied_operation_id
                ),
                current_generation: expected_generation.to_string(),
            });
        }
        medical_db::generated_drafts::DraftLifecycle::Dismissed => {
            return Ok(ApplyDraftResult::Conflict {
                message: "Draft was dismissed and can no longer be applied".into(),
                current_generation: expected_generation.to_string(),
            });
        }
        medical_db::generated_drafts::DraftLifecycle::Unapplied => {}
    }

    // Bounded live-editor frontier check for the target + captured input
    // fields — unsaved typing since the dialog opened is never overwritten.
    let input_fields = captured_input_fields(&draft.captured_inputs_json);
    let frontier_clean = state
        .edit_coordinator
        .producer_frontier_check(
            app,
            draft.recording_id,
            draft.incarnation,
            draft.field,
            &input_fields,
        )
        .await;
    if !frontier_clean.is_clean() {
        // Read the current generation for a truthful conflict message.
        let current = {
            let db = Arc::clone(&state.db);
            let rid = draft.recording_id;
            tokio::task::spawn_blocking(move || -> AppResult<i64> {
                let conn = db.conn()?;
                let snap = ContentIdentityRepo::snapshot(&conn, &rid)?;
                Ok(snap
                    .fields
                    .iter()
                    .find(|f| f.field == expected_field)
                    .map(|f| f.generation)
                    .unwrap_or(-1))
            })
            .await
            .map_err(crate::commands::join_err)??
        };
        return Ok(ApplyDraftResult::Conflict {
            message: "Unsaved editor work for this field — save or discard it, then retry \
                      the apply."
                .into(),
            current_generation: current.to_string(),
        });
    }

    let expected_identity = FieldMutationIdentity {
        recording_id: expected_recording_id,
        incarnation: expected_incarnation,
        field: expected_field,
        generation: expected_generation,
    };

    // Shared cross-writer admission, held across the IMMEDIATE transaction
    // (the same lock producer publishes take).
    let admission = state
        .edit_coordinator
        .acquire_producer_admission(draft.recording_id, draft.incarnation, draft.field)
        .await;

    // C1b (R6): authoritative frontier recheck UNDER the held shared
    // admission, immediately before the transaction — the same re-scan the
    // producers run. A frontend edit that registers after the rendezvous
    // answer but before the CAS is caught here (the recheck is serialized
    // against registration by the held admission, closing the R5 gap where
    // apply only ran the pre-admission rendezvous).
    let recheck_clean = state
        .edit_coordinator
        .producer_frontier_recheck(
            draft.recording_id,
            draft.incarnation,
            draft.field,
            &input_fields,
        )
        .await;
    if !recheck_clean {
        return Ok(ApplyDraftResult::Conflict {
            message: "Unsaved editor work for this field — save or discard it, then retry \
                      the apply."
                .into(),
            current_generation: expected_generation.to_string(),
        });
    }

    let db_final = Arc::clone(&state.db);
    let result = tokio::task::spawn_blocking(move || -> AppResult<ApplyDraftResult> {
        let _frontier_fence = frontier_clean;
        let conn = db_final.conn()?;
        let _admission = admission; // moved in: held for the transaction

        // Check Active status and current identity inside one IMMEDIATE tx.
        let tx = medical_db::unchecked_transaction_immediate(&conn)?;

        // Verify recording is Active (deleted_at IS NULL).
        let id_str = expected_recording_id.to_string();
        let is_active: bool = tx
            .query_row(
                "SELECT deleted_at IS NULL FROM recordings WHERE id = ?1",
                [&id_str],
                |r| r.get(0),
            )
            .unwrap_or(false);
        if !is_active {
            let _ = tx.rollback();
            return Ok(ApplyDraftResult::Conflict {
                message: "Recording was deleted or is in Trash; cannot apply draft".into(),
                current_generation: expected_generation.to_string(),
            });
        }

        // Re-verify draft is unapplied inside the transaction.
        let draft_in_tx = GeneratedDraftsRepo::find_by_draft_id(&tx, &draft_id)?
            .ok_or_else(|| AppError::Other(format!("Draft {draft_id} not found")))?;

        if !matches!(
            draft_in_tx.lifecycle_state,
            medical_db::generated_drafts::DraftLifecycle::Unapplied
        ) {
            let _ = tx.rollback();
            return Ok(ApplyDraftResult::Conflict {
                message: format!("Draft is already {}", draft_in_tx.lifecycle_state.as_str()),
                current_generation: expected_generation.to_string(),
            });
        }

        // Re-verify identity inside the transaction (authoritative check).
        // The expected identity was captured from the user's last view — check
        // that no intervening edit changed it.
        match ContentIdentityRepo::verify_in_tx(&tx, &expected_identity) {
            Ok(_) => {}
            Err(medical_db::DbError::Identity(
                medical_db::content_identity::ContentIdentityError::Mismatch {
                    stored_generation,
                    ..
                },
            )) => {
                let _ = tx.rollback();
                return Ok(ApplyDraftResult::Conflict {
                    message: "Intervening edit detected — please refresh.".into(),
                    current_generation: stored_generation.to_string(),
                });
            }
            Err(e) => {
                let _ = tx.rollback();
                return Ok(ApplyDraftResult::Error {
                    message: format!("Identity verification failed: {e}"),
                });
            }
        }

        // Perform the apply (body + bound metadata + LWW + provenance +
        // identity advance + draft mark) with the explicit operation id.
        let operation_id = operation_id.unwrap_or_else(Uuid::new_v4);
        let now = chrono::Utc::now().to_rfc3339();
        let result_identity = GeneratedDraftsRepo::apply_in_tx(&tx, &draft_id, operation_id, &now)?;

        tx.commit().map_err(|e| AppError::Other(format!("{e}")))?;

        Ok(ApplyDraftResult::Applied {
            operation_id: operation_id.to_string(),
            result_generation: result_identity.generation.to_string(),
        })
    })
    .await
    .map_err(crate::commands::join_err)??;

    Ok(result)
}

/// Dismiss a generated draft (mark as dismissed without touching recording
/// content). Idempotent on an already-dismissed draft; refuses when the
/// owning recording is in Trash.
#[tauri::command]
pub async fn dismiss_generated_draft(
    state: tauri::State<'_, AppState>,
    request: DismissDraftRequest,
) -> AppResult<String> {
    let draft_id = Uuid::parse_str(&request.draft_id)
        .map_err(|e| AppError::InvalidInput(format!("Invalid draft ID: {e}")))?;
    let db = Arc::clone(&state.db);

    tokio::task::spawn_blocking(move || -> AppResult<()> {
        let conn = db.conn()?;

        // W1-lifecycle: the owning recording must be Active.
        let draft = GeneratedDraftsRepo::find_by_draft_id(&conn, &draft_id)?
            .ok_or_else(|| AppError::Other(format!("Draft {draft_id} not found")))?;
        if !recording_is_active(&conn, &draft.recording_id) {
            return Err(AppError::Other(format!(
                "Draft {} belongs to a recording in Trash; it reappears after restore",
                draft_id
            )));
        }

        let now = chrono::Utc::now().to_rfc3339();
        // Idempotent on repeat dismiss (repo handles the replay). Run inside
        // ONE IMMEDIATE transaction so the read + conditional lifecycle
        // update are atomic with a concurrent Apply (the repo's guarded
        // UPDATE refuses rather than corrupting the resolved tuple).
        let tx = medical_db::unchecked_transaction_immediate(&conn)?;
        GeneratedDraftsRepo::dismiss_in_tx(&tx, &draft_id, &now)?;
        tx.commit().map_err(|e| AppError::Other(format!("{e}")))?;
        Ok(())
    })
    .await
    .map_err(crate::commands::join_err)??;

    Ok("dismissed".to_string())
}

/// Retry preservation of an in-memory draft that previously failed to
/// persist. Persists the entry into `recording_generated_drafts`
/// (idempotent on job_id) and returns the PERSISTED draft record (W1
/// lifecycle — the UI needs the real DTO, not a bare "preserved").
#[tauri::command]
pub async fn retry_preserve_generated_draft(
    state: tauri::State<'_, AppState>,
    request: RetryDraftRequest,
) -> AppResult<DraftDetailResponse> {
    let job_id = Uuid::parse_str(&request.job_id)
        .map_err(|e| AppError::InvalidInput(format!("Invalid job ID: {e}")))?;

    state
        .edit_coordinator
        .retry_preserve_draft(job_id)
        .await
        .map_err(|e| AppError::Other(format!("Retry preservation failed: {e}")))?;

    // Return the persisted draft record.
    let db = Arc::clone(&state.db);
    let detail = tokio::task::spawn_blocking(move || -> AppResult<DraftDetailResponse> {
        let conn = db.conn()?;
        let draft = GeneratedDraftsRepo::find_by_job_id(&conn, &job_id)?
            .ok_or_else(|| AppError::Other(format!("Draft for job {job_id} not found")))?;
        Ok(DraftDetailResponse {
            draft_id: draft.draft_id.to_string(),
            job_id: draft.job_id.to_string(),
            recording_id: draft.recording_id.to_string(),
            incarnation: draft.incarnation.to_string(),
            field: draft.field.as_str().to_string(),
            doc_type: draft.doc_type,
            body: draft.body,
            bound_metadata_json: draft.bound_metadata_json,
            captured_target_generation: draft.captured_target_generation.to_string(),
            captured_inputs_json: draft.captured_inputs_json,
            observed_target_generation: draft.observed_target_generation.to_string(),
            provider_name: draft.provider_name,
            model_name: draft.model_name,
            conflict_reason: draft.conflict_reason.as_str().to_string(),
            lifecycle_state: draft.lifecycle_state.as_str().to_string(),
            created_at: draft.created_at.to_rfc3339(),
            resolved_at: draft.resolved_at.map(|dt| dt.to_rfc3339()),
            applied_operation_id: draft.applied_operation_id.map(|id| id.to_string()),
            applied_result_generation: draft.applied_result_generation.map(|g| g.to_string()),
            device_local_notice: "Conflict drafts are stored encrypted on this device \
                (and included in encrypted backups), never synced automatically to other \
                devices."
                .into(),
        })
    })
    .await
    .map_err(crate::commands::join_err)??;

    Ok(detail)
}
