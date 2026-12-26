//! Background pipeline: transcribe → generate SOAP in one command.

use std::sync::Arc;

use serde::{Deserialize, Serialize};
use tauri::Emitter;
use tokio_util::sync::CancellationToken;
use tracing::{error, info, instrument};
use uuid::Uuid;

use medical_core::error::{AppError, AppResult};
use medical_core::types::PatientContext;
use medical_db::recordings::RecordingsRepo;

use crate::commands::transcription::TranscriptionOutcomeKind;
use crate::job_stages;
use crate::state::AppState;

/// `pipeline-progress` event payload. Serialized to the desktop frontend
/// AND deserialized by the mobile API's job registry (the event forwarders
/// in `sharing_vocab_api::mobile`) — one struct so the emitter and the
/// consumer cannot drift apart.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct PipelineProgress {
    pub(crate) recording_id: String,
    pub(crate) stage: String,
    pub(crate) error: Option<String>,
}

/// Typed pipeline result crossing Rust → IPC → TypeScript (W1): the
/// outcome is `applied` only when the final stage auto-applied cleanly.
/// `draft_retained` / `preservation_failed` carry the draft/job ids so
/// the UI can offer review/retry — never a bare text "success".
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PipelineResult {
    pub outcome: String,
    pub stage: String,
    pub text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub draft_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub job_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub conflict_reason: Option<String>,
}

/// Run the full transcribe → SOAP pipeline for a recording.
///
/// This command is designed to be called fire-and-forget from the frontend.
/// Progress is reported via `pipeline-progress` events so the frontend can
/// track multiple concurrent pipelines by recording ID.
#[tauri::command]
#[instrument(
    skip(app, state, context, patient_context),
    fields(recording_id = %recording_id)
)]
pub async fn process_recording(
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
    recording_id: String,
    context: Option<String>,
    template: Option<String>,
    patient_context: Option<PatientContext>,
) -> AppResult<PipelineResult> {
    info!(
        has_context = context.is_some(),
        has_patient_context = patient_context.is_some(),
        template = template.as_deref().unwrap_or("default"),
        "Pipeline started: transcribe → SOAP"
    );

    if let Some(ref pc) = patient_context {
        super::generation::validate_patient_context(pc)?;
    }
    // Validate context size up-front (fail fast before transcription runs).
    // #9.17: compare Unicode scalar count (`chars().count()`), matching
    // `recordings_edit.rs` and `generation::helpers`.
    if let Some(ref ctx) = context {
        let char_count = ctx.chars().count();
        if char_count > super::generation::MAX_CONTEXT_CHARS {
            return Err(AppError::InvalidInput(format!(
                "Context too large: {char_count} chars, limit is {}",
                super::generation::MAX_CONTEXT_CHARS
            )));
        }
    }

    let rid = recording_id.clone();

    // Register a cancel token so the frontend can ask us to bail between
    // stages and interrupt in-flight provider work, and reject concurrent
    // pipelines or standalone transcriptions on the same recording.
    let (cancel, _cancel_guard) =
        acquire_pipeline_cancel_slot(&state.pipeline_cancels, &recording_id)?;

    // NOTE: no template lookup here. When `template` is None,
    // `generate_soap` resolves the user's stored preference from
    // AppConfig itself (generation::helpers::resolve_soap_template) —
    // and fails loudly if config can't be loaded, rather than silently
    // falling back to FollowUp the way the old lookup here did.

    // --- Stage 1: Transcribe ---
    emit_progress(&app, &rid, job_stages::TRANSCRIBING, None);

    // Forward the pipeline cancel flag through to the transcription inner
    // helper so the user's cancel click can interrupt transcription at the
    // STT-call boundary instead of waiting for the whole (often 30s+) pass
    // to finish.
    let transcript_result = super::transcription::transcribe_recording_inner(
        app.clone(),
        state.clone(),
        recording_id.clone(),
        None, // language — use default
        // diarize — forward no override: `transcribe_recording_inner`
        // falls back to the persisted AppConfig `diarize` flag (Settings →
        // Audio / STT), which defaults to OFF. The old hard-coded Some(false)
        // made the setting unreachable from the pipeline path.
        None,
        Some(cancel.clone()),
    )
    .await;

    match transcript_result {
        Err(e) => {
            if matches!(e, AppError::Cancelled) {
                info!(
                    recording_id = %rid,
                    "Pipeline cancelled during transcription stage"
                );
            } else {
                error!(
                    recording_id = %rid,
                    error_kind = crate::phi_safe_log::app_error_kind(&e),
                    "Pipeline failed at transcription stage"
                );
            }
            // Preserve EndpointOffline UX parity with `inner.rs`: the offline
            // dialog owns retry/switch-to-local, so suppress the terminal
            // progress event. User cancellations emit `"cancelled"` rather
            // than `"failed"` so no red error toast fires.
            if let Some((stage, msg)) = stage_error_progress(&e) {
                emit_progress(&app, &rid, stage, msg);
            }
            // Return the original typed error so the frontend receives a
            // structured {kind, message} payload instead of a plain string.
            return Err(e);
        }
        Ok(result) => {
            match result.outcome_kind {
                TranscriptionOutcomeKind::DraftRetained => {
                    info!("Pipeline stage 1: draft retained (conflict during transcription)");
                    emit_progress(&app, &rid, job_stages::DRAFT_RETAINED, None);
                    // Truthful typed outcome — do NOT proceed to Stage 2
                    // against ambiguous/unapplied transcript state.
                    return Ok(PipelineResult {
                        outcome: "draft_retained".into(),
                        stage: job_stages::TRANSCRIBING.into(),
                        text: result.text,
                        draft_id: result.draft_id.map(|id| id.to_string()),
                        job_id: None,
                        conflict_reason: result.conflict_reason,
                    });
                }
                TranscriptionOutcomeKind::PreservationFailed => {
                    info!("Pipeline stage 1: preservation failed (draft not persisted)");
                    emit_progress(&app, &rid, job_stages::PRESERVATION_FAILED, None);
                    // Truthful typed outcome — do NOT proceed to Stage 2.
                    return Ok(PipelineResult {
                        outcome: "preservation_failed".into(),
                        stage: job_stages::TRANSCRIBING.into(),
                        text: result.text,
                        draft_id: None,
                        job_id: result.job_id.map(|id| id.to_string()),
                        conflict_reason: result.conflict_reason,
                    });
                }
                TranscriptionOutcomeKind::Applied => {
                    // Proceed to Stage 2 below.
                }
            }
        }
    }

    info!("Pipeline stage 1 complete: transcription succeeded");

    if cancel.is_cancelled() {
        info!(
            recording_id = %rid,
            "Pipeline cancelled by user after transcription"
        );
        emit_progress(&app, &rid, super::generation::STATUS_CANCELLED, None);
        return Err(AppError::Cancelled);
    }

    // --- Stage 2: Generate SOAP ---
    // Decision #1 / High #12-5: when re-processing from RecordingsTab (`↻`),
    // callers invoke `process_recording` with `context: None` and/or
    // `patient_context: None`. Fall back to the recording's persisted
    // `metadata.context` / `metadata.patient_context` so re-processing never
    // silently wipes saved clinical context.
    let (context, patient_context) = if context.is_none() || patient_context.is_none() {
        let db = Arc::clone(&state.db);
        let rec_id_str = recording_id.clone();
        let caller_ctx = context;
        let caller_pc = patient_context;
        tokio::task::spawn_blocking(move || {
            let Ok(uuid) = Uuid::parse_str(&rec_id_str) else {
                return (caller_ctx, caller_pc);
            };
            let Ok(conn) = db.conn() else {
                return (caller_ctx, caller_pc);
            };
            resolve_fallback_contexts(&conn, &uuid, caller_ctx, caller_pc)
        })
        .await
        .map_err(crate::commands::join_err)?
    } else {
        (context, patient_context)
    };

    emit_progress(&app, &rid, job_stages::GENERATING_SOAP, None);

    // Drive Stage 2 through `generate_soap_with_cancel` with the pipeline's
    // `CancellationToken` linked to the generation lock rather than dropping
    // `generate_soap` inside `tokio::select!`. That guarantees:
    // 1. Pre-publish cancellation exits cleanly through `soap.rs` and emits
    //    the terminal `"cancelled"` `generation-progress` event after `"started"`.
    // 2. Post-`commit_generation_to_publish` publication completes honestly
    //    (with training capture and terminal progress events) instead of
    //    falsely reporting `Cancelled` while SQLite commits the SOAP note.
    let soap_result = super::generation::soap::generate_soap_with_cancel(
        Some(&app),
        &state,
        &recording_id,
        template.as_deref(),
        context.as_deref(),
        patient_context.as_ref(),
        Some(&cancel),
    )
    .await;

    match soap_result {
        Ok(outcome) => {
            // Fetch the recording name for the notification
            let display_name = get_recording_display_name(&state, &recording_id).await;
            let final_result = PipelineResult {
                outcome: outcome.outcome.clone(),
                stage: job_stages::GENERATING_SOAP.into(),
                text: outcome.text.clone(),
                draft_id: outcome.draft_id.clone(),
                job_id: outcome.job_id.clone(),
                conflict_reason: outcome.conflict_reason.clone(),
            };
            if outcome.is_applied() {
                emit_progress(&app, &rid, job_stages::COMPLETED, None);

                info!(
                    soap_len = outcome.text.len(),
                    "Pipeline complete: transcription + SOAP generation succeeded"
                );

                // Emit a dedicated notification event for the toast — ONLY
                // for an applied outcome (W1: a retained draft or a
                // preservation failure must never fire the success toast
                // or the completion chime).
                let _ = app.emit(
                    "pipeline-complete",
                    serde_json::json!({
                        "recording_id": rid,
                        "display_name": display_name,
                    }),
                );
            } else {
                // W1: truthful terminal stage for non-applied outcomes —
                // no COMPLETED, no pipeline-complete event.
                let stage = if outcome.outcome == "draft_retained" {
                    job_stages::DRAFT_RETAINED
                } else {
                    job_stages::PRESERVATION_FAILED
                };
                info!(
                    outcome = %outcome.outcome,
                    "Pipeline stopped: SOAP output was not applied (conflict draft retained                      or preservation failure — surfaced for review/retry)"
                );
                emit_progress(&app, &rid, stage, None);
            }

            Ok(final_result)
        }
        Err(e) => {
            if matches!(e, AppError::Cancelled) {
                info!(
                    recording_id = %rid,
                    "Pipeline cancelled during SOAP generation stage"
                );
            } else {
                error!(
                    recording_id = %rid,
                    error_kind = crate::phi_safe_log::app_error_kind(&e),
                    "Pipeline failed at SOAP generation stage"
                );
            }
            if let Some((stage, msg)) = stage_error_progress(&e) {
                emit_progress(&app, &rid, stage, msg);
            }
            Err(e)
        }
    }
}

/// Map an [`AppError`] to a PHI-safe, clinician-facing summary string for
/// `pipeline-progress` IPC events and the LAN mobile `JobRegistry` (#9.7 /
/// IPC-7).
///
/// Never forwards raw `Display` output (`other.to_string()`), which can embed
/// filesystem paths, imported filenames (patient names), SQL/SQLite messages,
/// or provider response echoes.
pub(crate) fn sanitize_progress_error(err: &AppError) -> String {
    match err {
        AppError::SttProvider { .. } => {
            "Transcription failed. Check your STT provider settings and try again.".into()
        }
        AppError::AiProvider { .. } => {
            "AI generation failed. Check your local AI provider and try again.".into()
        }
        AppError::Audio { .. } => {
            "Audio processing failed. Verify the recording file and try again.".into()
        }
        AppError::Database { .. } => "Database operation failed. Please try again.".into(),
        AppError::Io(_) => {
            "File operation failed. Check storage permissions and disk space.".into()
        }
        AppError::InvalidInput(_) => "Request rejected due to invalid input.".into(),
        AppError::Processing { .. } => {
            "Processing failed. Please retry or check application logs.".into()
        }
        AppError::Config { .. } | AppError::InvalidEndpoint { .. } => {
            "Configuration error. Check Settings and try again.".into()
        }
        AppError::Security { .. } => {
            "Security check failed. Check encryption and keychain status.".into()
        }
        AppError::HttpClient(_) => {
            "Local provider network error. Check connection settings and try again.".into()
        }
        AppError::Cancelled => "Cancelled.".into(),
        AppError::EndpointOffline { .. } => "Configured local provider is offline.".into(),
        _ => format!("Processing failed ({}).", err.kind_str()),
    }
}

/// Map a pipeline stage error to the terminal `pipeline-progress` `(stage, error)`
/// payload to emit, or `None` when the event is intentionally suppressed.
///
/// - `AppError::Cancelled` emits `"cancelled"` with `error: None` (avoiding a
///   red `"failed"` error toast and keeping mobile job status accurate).
/// - `AppError::EndpointOffline` suppresses the terminal event because the
///   offline dialog owns retry/switch-to-local.
/// - All other errors emit `"failed"` with a PHI-safe sanitized summary
///   (never raw `other.to_string()`).
fn stage_error_progress(err: &AppError) -> Option<(&'static str, Option<String>)> {
    match err {
        AppError::Cancelled => Some((super::generation::STATUS_CANCELLED, None)),
        AppError::EndpointOffline { .. } => None,
        other => Some((job_stages::FAILED, Some(sanitize_progress_error(other)))),
    }
}

fn emit_progress(app: &tauri::AppHandle, recording_id: &str, stage: &str, error: Option<String>) {
    let _ = app.emit(
        "pipeline-progress",
        PipelineProgress {
            recording_id: recording_id.to_string(),
            stage: stage.to_string(),
            error,
        },
    );
}

async fn get_recording_display_name(state: &AppState, recording_id: &str) -> String {
    let uuid = match Uuid::parse_str(recording_id) {
        Ok(u) => u,
        Err(_) => return "Recording".to_string(),
    };
    let db = Arc::clone(&state.db);
    tokio::task::spawn_blocking(move || {
        let conn = db
            .conn()
            .inspect_err(|e| {
                tracing::warn!(
                    error_kind = crate::phi_safe_log::db_error_kind(e),
                    sqlite_extended_code = crate::phi_safe_log::db_error_sqlite_code(e),
                    "could not get DB conn for display name lookup"
                );
            })
            .ok()?;
        let rec = RecordingsRepo::get_by_id(&conn, &uuid)
            .inspect_err(|e| {
                tracing::warn!(
                    error_kind = crate::phi_safe_log::db_error_kind(e),
                    sqlite_extended_code = crate::phi_safe_log::db_error_sqlite_code(e),
                    "could not load recording for display name lookup"
                );
            })
            .ok()?;
        Some(rec.patient_name.unwrap_or(rec.filename))
    })
    .await
    .ok()
    .flatten()
    .unwrap_or_else(|| "Recording".to_string())
}

/// Load persisted `metadata.context` and `metadata.patient_context` from the
/// recording row as fallback for whichever caller argument was `None`.
/// Explicit caller-provided values (`Some(...)`) always take precedence.
pub(crate) fn resolve_fallback_contexts(
    conn: &rusqlite::Connection,
    recording_id: &Uuid,
    context: Option<String>,
    patient_context: Option<PatientContext>,
) -> (Option<String>, Option<PatientContext>) {
    if context.is_some() && patient_context.is_some() {
        return (context, patient_context);
    }
    let Ok(recording) = RecordingsRepo::get_by_id(conn, recording_id) else {
        return (context, patient_context);
    };
    let resolved_context = context.or_else(|| {
        recording
            .metadata
            .get("context")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    });
    let resolved_patient_context = patient_context.or_else(|| {
        recording
            .metadata
            .get("patient_context")
            .filter(|v| !v.is_null())
            .and_then(|v| serde_json::from_value::<PatientContext>(v.clone()).ok())
    });
    (resolved_context, resolved_patient_context)
}

/// RAII helper: remove the cancel token from the map when the pipeline or
/// standalone transcription exits (success, error, or panic unwind) so we
/// don't leak entries.
pub(crate) struct CancelGuard {
    cancels: Arc<std::sync::Mutex<std::collections::HashMap<String, CancellationToken>>>,
    key: String,
}

/// Register a per-recording cancel token in `pipeline_cancels`, rejecting any
/// concurrent pipeline or standalone transcription for the same recording.
///
/// Insert-only: a second run for the same recording must be rejected, not
/// silently replace the first's token — replacing it arms the first run's
/// `CancelGuard::drop` to remove the second's entry, leaving the running job
/// uncancellable (and both interleave status writes on the same row).
pub(crate) fn acquire_pipeline_cancel_slot(
    cancels: &Arc<std::sync::Mutex<std::collections::HashMap<String, CancellationToken>>>,
    recording_id: &str,
) -> AppResult<(CancellationToken, CancelGuard)> {
    let cancel = CancellationToken::new();
    {
        let mut guard = cancels
            .lock()
            .map_err(|e| AppError::MutexPoisoned(format!("pipeline_cancels: {e}")))?;
        if guard.contains_key(recording_id) {
            return Err(AppError::Other(
                "a pipeline is already running for this recording".to_string(),
            ));
        }
        guard.insert(recording_id.to_string(), cancel.clone());
    }
    let cancel_guard = CancelGuard {
        cancels: Arc::clone(cancels),
        key: recording_id.to_string(),
    };
    Ok((cancel, cancel_guard))
}

impl Drop for CancelGuard {
    fn drop(&mut self) {
        match self.cancels.lock() {
            Ok(mut guard) => {
                guard.remove(&self.key);
            }
            Err(poisoned) => {
                tracing::error!(
                    key = %self.key,
                    "Pipeline cancel-token map is poisoned; entry leaked. \
                     Subsequent pipeline runs for this recording_id may behave incorrectly."
                );
                // Best-effort cleanup using the poisoned inner.
                let mut inner = poisoned.into_inner();
                inner.remove(&self.key);
            }
        }
    }
}

/// Cancel an in-progress pipeline run for the given recording_id.
///
/// Looks up the recording's `CancellationToken` in the registry and fires it.
/// Effects:
/// - Remote STT provider: aborts the in-flight HTTP request via `tokio::select!`
///   on `cancel.cancelled()` (drops the reqwest future, tears down the TCP
///   connection).
/// - Local STT provider: returns `AppError::Cancelled` before model load if the
///   token is already cancelled, or after the blocking whisper pass returns
///   if the user cancelled mid-pass. Cannot interrupt whisper-rs mid-pass
///   (would require callback plumbing).
/// - Stage transitions: the pipeline checks the token between transcription
///   and SOAP generation and bails if cancelled.
#[tauri::command]
pub fn cancel_pipeline(state: tauri::State<'_, AppState>, recording_id: String) -> AppResult<bool> {
    let guard = state
        .pipeline_cancels
        .lock()
        .map_err(|_| AppError::Other("pipeline_cancels mutex poisoned".to_string()))?;
    if let Some(token) = guard.get(&recording_id) {
        token.cancel();
        info!(recording_id = %recording_id, "Pipeline cancel requested");
        Ok(true)
    } else {
        Ok(false)
    }
}

#[cfg(test)]
mod tests {
    use medical_core::types::PatientContext;

    /// Tests at the call-site level: process_recording must invoke
    /// validate_patient_context and surface its Err for an oversized payload.
    /// The validator's own behavior is covered in commands::generation::tests.
    #[test]
    fn validate_patient_context_call_rejects_oversized_item() {
        let long = "y".repeat(501);
        let pc = PatientContext {
            patient_name: None,
            prior_soap_notes: vec![],
            medications: vec![long],
            allergies: vec![],
            conditions: vec![],
        };
        let result = super::super::generation::validate_patient_context(&pc);
        assert!(result.is_err(), "expected Err on 501-char medication");
        let msg = format!("{}", result.unwrap_err());
        assert!(
            msg.to_lowercase().contains("too long") || msg.contains("500"),
            "expected too-long error, got: {msg}"
        );
    }

    /// P0-3 & P0-4 regression: `process_recording` must skip `patient_context`
    /// in `#[instrument]` and must not log raw dynamic error strings (`error = %msg`)
    /// that could carry imported audio filenames.
    #[test]
    fn process_recording_skips_patient_context_and_avoids_raw_error_logging() {
        let src = include_str!("pipeline.rs");
        let fn_pos = src
            .find("pub async fn process_recording(")
            .expect("process_recording present");
        let attr_window = &src[fn_pos.saturating_sub(200)..fn_pos];
        assert!(
            attr_window.contains("patient_context") || attr_window.contains("skip_all"),
            "process_recording must skip patient_context in #[instrument]; found:\n{attr_window}"
        );
        let code_before_tests = &src[..src.find("#[cfg(test)]").expect("tests mod")];
        assert!(
            !code_before_tests.contains("error!(error = %msg"),
            "pipeline.rs must not log raw error text via `error!(error = %msg`"
        );
        for banned in ["error = %", "error = ?", "err = %", "err = ?"] {
            assert!(
                !code_before_tests.contains(banned),
                "pipeline.rs production code must not contain raw `{banned}` logging"
            );
        }
    }

    /// Decision #1 / High #12-5 regression: re-processing via `process_recording`
    /// with `context: None` / `patient_context: None` must preserve persisted
    /// `metadata.context` and `metadata.patient_context`, while explicit caller
    /// arguments still take precedence.
    #[test]
    fn resolve_fallback_contexts_preserves_persisted_metadata_when_none() {
        use medical_core::types::recording::Recording;
        use medical_db::Database;
        use medical_db::recordings::RecordingsRepo;
        use std::path::PathBuf;

        let db = Database::open_in_memory().expect("in-memory db");
        let conn = db.conn().expect("conn");
        let mut rec = Recording::new("reprocess.wav", PathBuf::from("/tmp/reprocess.wav"));
        rec.metadata = serde_json::json!({
            "context": "Prior labs: HbA1c 7.2%",
            "patient_context": {
                "patient_name": null,
                "prior_soap_notes": [],
                "medications": ["Metformin 500 mg BID"],
                "allergies": ["Penicillin"],
                "conditions": ["Type 2 diabetes"]
            }
        });
        RecordingsRepo::insert(&conn, &rec).expect("insert");

        // Both omitted → load both from persisted metadata.
        let (ctx, pc) = super::resolve_fallback_contexts(&conn, &rec.id, None, None);
        assert_eq!(ctx.as_deref(), Some("Prior labs: HbA1c 7.2%"));
        let pc = pc.expect("persisted patient_context must be loaded");
        assert_eq!(pc.medications, vec!["Metformin 500 mg BID"]);
        assert_eq!(pc.allergies, vec!["Penicillin"]);
        assert_eq!(pc.conditions, vec!["Type 2 diabetes"]);

        // Explicit caller context takes precedence over persisted metadata,
        // while omitted patient_context still falls back to persisted metadata.
        let (ctx2, pc2) = super::resolve_fallback_contexts(
            &conn,
            &rec.id,
            Some("Updated note".to_string()),
            None,
        );
        assert_eq!(ctx2.as_deref(), Some("Updated note"));
        assert!(pc2.is_some());
    }

    /// High #10-2 regression: `acquire_pipeline_cancel_slot` rejects duplicate
    /// concurrent runs for the same recording and frees the slot on Drop.
    #[test]
    fn acquire_pipeline_cancel_slot_rejects_duplicate_and_cleans_up_on_drop() {
        use std::collections::HashMap;
        use std::sync::{Arc, Mutex};

        let cancels = Arc::new(Mutex::new(HashMap::new()));
        let (token, guard) =
            super::acquire_pipeline_cancel_slot(&cancels, "rec-1").expect("first slot");
        assert!(!token.is_cancelled());

        let dup = super::acquire_pipeline_cancel_slot(&cancels, "rec-1");
        assert!(
            dup.is_err(),
            "concurrent run for same recording must be refused"
        );

        // Another recording is unaffected.
        let (_t2, _g2) =
            super::acquire_pipeline_cancel_slot(&cancels, "rec-2").expect("distinct recording");

        // Cancel fires the registered token.
        cancels.lock().unwrap().get("rec-1").unwrap().cancel();
        assert!(token.is_cancelled());

        drop(guard);
        assert!(
            super::acquire_pipeline_cancel_slot(&cancels, "rec-1").is_ok(),
            "slot must be released on guard drop"
        );
    }

    #[test]
    fn stage_error_progress_maps_cancelled_to_cancelled_not_failed() {
        use medical_core::error::{AppError, OfflineReason, ServiceKind};
        assert_eq!(
            super::stage_error_progress(&AppError::Cancelled),
            Some((super::super::generation::STATUS_CANCELLED, None)),
            "cancelled pipeline stage must emit 'cancelled' with no error string"
        );
        assert_eq!(
            super::stage_error_progress(&AppError::EndpointOffline {
                service: ServiceKind::AiProvider,
                endpoint: "http://127.0.0.1:11434".into(),
                reason: OfflineReason::ConnectionRefused,
                provider_name: "Ollama".into(),
            }),
            None,
            "EndpointOffline must remain suppressed for the offline dialog"
        );
        let (stage, msg) = super::stage_error_progress(&AppError::Other(
            "failed reading /Users/alice/Jane_Doe_123-45-6789.wav: SQLITE_CORRUPT".into(),
        ))
        .expect("ordinary error emits failed");
        assert_eq!(stage, crate::job_stages::FAILED);
        let msg = msg.expect("sanitized error present");
        assert!(!msg.contains("Jane_Doe"), "must not leak filename: {msg}");
        assert!(!msg.contains("/Users/"), "must not leak path: {msg}");
        assert!(
            !msg.contains("SQLITE_CORRUPT"),
            "must not leak SQLite text: {msg}"
        );
        assert!(
            msg.contains("Other"),
            "expected static kind in sanitized fallback: {msg}"
        );
    }

    #[test]
    fn stage2_soap_drives_generate_soap_with_cancel_instead_of_select_drop() {
        let src = include_str!("pipeline.rs");
        let stage2_raw = src
            .split("// --- Stage 2: Generate SOAP ---")
            .nth(1)
            .and_then(|s| s.split("fn stage_error_progress(").next())
            .expect("Stage 2 present");
        let stage2: String = stage2_raw
            .lines()
            .filter(|l| !l.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            stage2.contains("generate_soap_with_cancel("),
            "Stage 2 must drive SOAP through generate_soap_with_cancel"
        );
        assert!(
            !stage2.contains("tokio::select!"),
            "Stage 2 must not drop generate_soap inside tokio::select!"
        );
    }
}
