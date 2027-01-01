//! `generate_soap` Tauri command — turns a recording's transcript into a SOAP note.

use std::sync::Arc;

use medical_core::error::{AppError, AppResult};
use medical_core::types::PatientContext;
use medical_db::content_identity::ContentField;
use medical_processing::soap_generator::{self, SoapPromptConfig};
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, instrument};
use uuid::Uuid;

use crate::edit_coordinator::RetryReservation;
use crate::state::AppState;

use super::super::specialty::resolve_specialty_prompt_with_source;
use super::e2_publish::ProducerPublishOutcome;
use super::helpers::{
    GenerationSettings, acquire_generation_lock, build_completion_request, ensure_nonempty_output,
    ensure_prompt_within_cap, load_recording_and_settings, patient_context_is_empty,
    require_transcript, resolve_soap_template, stream_with_events, validate_patient_context,
};
use super::{GenerationProgress, MAX_CONTEXT_CHARS};

use medical_processing::specialty::DocType as PackDocType;

/// Generate a SOAP note from a recording's transcript.
///
/// Emits `generation-progress` events with `type: "soap"` and statuses
/// `"started"` / `"completed"` / `"failed"` / `"draft_retained"` /
/// `"preservation_failed"`. Returns the TYPED outcome (W1): no caller
/// receives a bare `Ok(String)` for a non-applied result, and the
/// frontend must not show a success toast/chime for non-applied output.
#[tauri::command]
pub async fn generate_soap(
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
    recording_id: String,
    template: Option<String>,
    context: Option<String>,
    patient_context: Option<PatientContext>,
) -> AppResult<super::GenerationOutcome> {
    generate_soap_with_cancel(
        Some(&app),
        &state,
        &recording_id,
        template.as_deref(),
        context.as_deref(),
        patient_context.as_ref(),
        None,
    )
    .await
}

/// Entry point shared by standalone [`generate_soap`] and Stage 2 of
/// `process_recording`. Acquires the per-recording generation lock and, when
/// `external_cancel` (the pipeline's token) is supplied, installs its child
/// token in `state.generation_locks` so BOTH `cancel_pipeline` and
/// `cancel_generation` / coordinated quit cancel the same token synchronously
/// while respecting `commit_generation_to_publish`.
pub(crate) async fn generate_soap_with_cancel(
    app: Option<&tauri::AppHandle>,
    state: &AppState,
    recording_id: &str,
    template: Option<&str>,
    context: Option<&str>,
    patient_context: Option<&PatientContext>,
    external_cancel: Option<&CancellationToken>,
) -> AppResult<super::GenerationOutcome> {
    // One generation per recording at a time — the pipeline and the
    // Generate/Record tabs go through different UI stores, so the backend
    // enforces it. RAII guard releases on every exit path and exposes a
    // CancellationToken so `cancel_generation` can abort an in-flight run.
    let (_generation_lock, gen_cancel) = acquire_generation_lock(state, recording_id)?;
    let cancel_token = if let Some(parent) = external_cancel {
        let linked = parent.child_token();
        // Swap the lock-map slot to `linked` while holding `_generation_lock`
        // so `cancel_pipeline` (cancelling `parent`) and `cancel_generation` /
        // `quit` (cancelling the lock-map token) both flip `linked`
        // synchronously, and `commit_generation_to_publish` checks and disarms
        // that exact slot atomically.
        let mut guard = state
            .generation_locks
            .lock()
            .map_err(|e| AppError::MutexPoisoned(format!("generation_locks: {e}")))?;
        if guard.get(recording_id).is_some_and(|t| t.is_cancelled()) || gen_cancel.is_cancelled() {
            linked.cancel();
        }
        guard.insert(recording_id.to_string(), linked.clone());
        linked
    } else {
        gen_cancel
    };

    // Reject a malformed structured context up front.
    if let Some(pc) = patient_context {
        validate_patient_context(pc)?;
    }

    // Context size check (moved from run_generation_command — the inner
    // function handles all progress events now).
    if let Some(ctx) = context
        && ctx.len() > MAX_CONTEXT_CHARS
    {
        return Err(AppError::InvalidInput(format!(
            "Context too large: {} chars, limit is {}",
            ctx.len(),
            MAX_CONTEXT_CHARS
        )));
    }

    // Stage17 E2: the inner function emits ALL progress events (started,
    // completed, draft_retained, preservation_failed, failed, cancelled) so it
    // can emit the truthful status for DraftRetained/PreservationFailed/
    // Cancelled without the outer wrapper emitting a misleading "completed".
    generate_soap_inner_cancellable(
        state,
        app,
        recording_id,
        template,
        context,
        patient_context,
        &cancel_token,
    )
    .await
}

#[cfg(test)]
#[instrument(skip(state, app, context, patient_context), fields(recording_id = %recording_id))]
pub(crate) async fn generate_soap_inner(
    state: &AppState,
    app: Option<&tauri::AppHandle>,
    recording_id: &str,
    template: Option<&str>,
    context: Option<&str>,
    patient_context: Option<&PatientContext>,
) -> AppResult<super::GenerationOutcome> {
    generate_soap_inner_cancellable(
        state,
        app,
        recording_id,
        template,
        context,
        patient_context,
        &CancellationToken::new(),
    )
    .await
}

#[instrument(
    skip(state, app, context, patient_context, cancel),
    fields(recording_id = %recording_id)
)]
pub(crate) async fn generate_soap_inner_cancellable(
    state: &AppState,
    app: Option<&tauri::AppHandle>,
    recording_id: &str,
    template: Option<&str>,
    context: Option<&str>,
    patient_context: Option<&PatientContext>,
    cancel: &CancellationToken,
) -> AppResult<super::GenerationOutcome> {
    if cancel.is_cancelled() {
        return Err(AppError::Cancelled);
    }

    // C2: reserve a bounded retry-capacity slot BEFORE any inference. A
    // full pool refuses the new producer start cleanly here — never an
    // eviction of an unpersisted draft later. The reservation is MOVED into
    // the backend publish task so caller cancellation cannot release it.
    let mut retry_reservation = state
        .edit_coordinator
        .reserve_retry_capacity()
        .map_err(AppError::Other)?;
    // Pre-inference: counts toward MAX_RETRY_DRAFTS capacity without blocking
    // coordinated Quit/Restart while LLM inference is still cancellable.
    // Promoted to active publication via `enter_publication()` right before
    // `run_producer_publish` below.
    retry_reservation.mark_pre_inference();

    let (recording, settings, config) = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(AppError::Cancelled),
        res = load_recording_and_settings(&state.db, recording_id) => res?,
    };

    // A custom system prompt replaces the ~12K-char default wholesale;
    // bound it to the app-wide user-text budget so a pathological paste
    // can't silently consume the model's whole context window. Mirrors the
    // save-time check in `save_settings` (this one also covers configs
    // that arrived via sync).
    ensure_prompt_within_cap(settings.custom_soap_prompt.as_deref(), "SOAP")?;

    if cancel.is_cancelled() {
        return Err(AppError::Cancelled);
    }

    // ── Stage17 E2: emit started progress event ────────────────────
    if let Some(handle) = app {
        use tauri::Emitter;
        let _ = handle.emit(
            "generation-progress",
            GenerationProgress {
                doc_type: "soap".into(),
                status: crate::job_stages::STATUS_STARTED.into(),
                recording_id: recording_id.to_string(),
                progress: None,
            },
        );
    }

    // W3: every error path AFTER `started` emits a truthful `failed`
    // progress event so the frontend job lifecycle is never left hanging.
    let result = generate_soap_after_started(
        state,
        app,
        &recording,
        settings,
        &config,
        recording_id,
        template,
        context,
        patient_context,
        retry_reservation,
        cancel,
    )
    .await;
    match result {
        Ok(outcome) => Ok(outcome),
        Err(err) => {
            if let Some(handle) = app {
                use tauri::Emitter;
                let _ = handle.emit(
                    "generation-progress",
                    GenerationProgress {
                        doc_type: "soap".into(),
                        status: crate::commands::generation::format_progress_error(&err),
                        recording_id: recording_id.to_string(),
                        progress: None,
                    },
                );
            }
            Err(err)
        }
    }
}

/// The SOAP generation body, run after the `started` event: preflight,
/// coherent capture, inference, post-processing, CAS publish.
#[allow(clippy::too_many_arguments)]
async fn generate_soap_after_started(
    state: &AppState,
    app: Option<&tauri::AppHandle>,
    recording: &medical_core::types::recording::Recording,
    settings: GenerationSettings,
    config: &medical_core::types::settings::AppConfig,
    recording_id: &str,
    template: Option<&str>,
    context: Option<&str>,
    patient_context: Option<&PatientContext>,
    mut reservation: RetryReservation,
    cancel: &CancellationToken,
) -> AppResult<super::GenerationOutcome> {
    // Capture frozen dispatch FIRST and preflight that exact bound target so
    // concurrent config/sharing mutations cannot desynchronize preflight and inference.
    let dispatch = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(AppError::Cancelled),
        res = crate::commands::providers::capture_ai_dispatch(state, &settings.ai_provider) => res?,
    };
    tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(AppError::Cancelled),
        res = crate::commands::providers::preflight_ai_dispatch(
            state,
            medical_core::preflight::CommandKind::GenerateSoap,
            config,
            &dispatch,
        ) => res?,
    };
    let provider = dispatch.provider;

    // ── Stage17 R3 (C1): COHERENT start capture at real execution start.
    // One read returns the Active Recording contents AND all identity
    // generations together; prompts are built strictly from THIS snapshot
    // so a clinician edit during the awaited preflight/provider work can
    // never feed stale text to inference while newer identities certify it.
    let model_name = settings.model.clone();
    let soap_start = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(AppError::Cancelled),
        res = super::e2_publish::capture_start_snapshot_async(
            &state.db,
            recording.id,
            ContentField::SoapNote,
            &[ContentField::Transcript],
            provider.name(),
            &model_name,
            "soap",
        ) => res?,
    };
    // C1: the transcript that feeds inference comes from the coherent
    // capture — never the earlier load.
    let transcript = require_transcript(&soap_start.recording_snapshot)?;

    // Explicit template wins; otherwise the stored preference from
    // AppConfig. Resolved here so every caller path (pipeline, Generate
    // tab, Regenerate) honors the stored setting — previously a call with
    // no template silently used FollowUp.
    let soap_template = resolve_soap_template(template, config);

    info!(
        provider = %provider.name(),
        model = %settings.model,
        template = ?soap_template,
        transcript_len = transcript.len(),
        context_len = context.map(|c| c.len()).unwrap_or(0),
        patient_context_present = patient_context.is_some(),
        "Generating SOAP note"
    );

    // Select diagnostic code candidates relevant to this visit for the
    // configured ICD version (BC MSP ICD-9, CDC/CMS ICD-10-CM, or WHO
    // ICD-11 MMS). The selector reads the transcript + context + patient
    // conditions so the prompt surfaces the most likely billable codes.
    let icd_candidates = medical_processing::soap_generator::icd_selector::select_icd_candidates(
        settings.icd_version.clone(),
        transcript,
        context,
        patient_context,
    );
    info!(
        icd_version = ?settings.icd_version,
        icd_candidates_selected = icd_candidates.len(),
        "ICD candidate selection complete"
    );

    let resolved_specialty = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(AppError::Cancelled),
        res = resolve_specialty_prompt_with_source(state, config, PackDocType::Soap) => res?,
    };
    let specialty_prompt_digest = super::freshness::specialty_prompt_digest(
        resolved_specialty
            .as_ref()
            .map(|r| (r.body.as_str(), r.source)),
        settings.custom_soap_prompt.as_deref(),
    );
    let specialty_prompt = resolved_specialty.map(|r| r.body);

    let prompt_config = SoapPromptConfig {
        template: soap_template,
        icd_version: settings.icd_version,
        custom_prompt: settings.custom_soap_prompt,
        specialty_prompt,
        icd_candidates,
    };

    let system_prompt = soap_generator::build_soap_prompt(&prompt_config);
    let user_prompt = soap_generator::build_user_prompt(transcript, context, patient_context);

    debug!(
        "generate_soap: provider='{}', recording='{}', context_len={}, patient_context_present={}",
        provider.name(),
        recording_id,
        context.map(|c| c.len()).unwrap_or(0),
        patient_context.is_some(),
    );
    let request = build_completion_request(
        system_prompt,
        user_prompt,
        settings.model.clone(),
        settings.temperature,
        None,
    );

    let (response, generation_elapsed) =
        stream_with_events(&provider, app, "soap", recording_id, request, cancel).await?;

    if cancel.is_cancelled() {
        return Err(AppError::Cancelled);
    }

    let raw_soap = response.content;
    if raw_soap.is_empty() {
        error!(
            provider = %provider.name(),
            model = %model_name,
            "AI returned an empty SOAP note"
        );
        return Err(AppError::ai_provider(format!(
            "AI returned an empty SOAP note (provider: {}, model: {}). \
             Check that the model is loaded and responding.",
            provider.name(),
            model_name,
        )));
    }

    info!(
        raw_len = raw_soap.len(),
        "AI completion received, post-processing"
    );

    // Post-process: strip markdown, pull the billing codes out of the note
    // body, and fix paragraph formatting. The stored/returned note carries
    // no code lines — codes go to metadata (`icd_codes`) and render in the
    // frontend's billing-code list, keeping the note clean for reading,
    // copying, and export. (postprocess_soap extracts around the paragraph
    // formatter so the bullet splitter can't orphan code descriptions.)
    let (soap_text, icd_codes) = soap_generator::postprocess_soap(&raw_soap);
    // Post-processing can empty a completion the raw check above let through:
    // whitespace-only output (trimmed by clean_text), a note consisting solely
    // of ICD code lines (extracted to metadata), or one wrapped entirely in a
    // fenced code block (clean_text removes fences with their content).
    // Reject BEFORE persisting — otherwise an empty note is stored and
    // reported as success. Same trimmed-empty rule the other generators
    // enforce via this shared helper.
    ensure_nonempty_output(&soap_text, "SOAP note")?;
    info!(
        icd_codes_extracted = icd_codes.len(),
        "ICD codes extracted from SOAP note"
    );

    // Validated by load_recording_and_settings; .ok() is purely defensive —
    // a malformed ID yields None and training capture is skipped.
    let recording_uuid = Uuid::parse_str(recording_id).ok();

    // Build the metadata PATCH (applied to the row's CURRENT metadata at
    // persist time — the snapshot may be minutes stale, and a wholesale
    // metadata write would drop concurrent key writes). `icd_codes` is
    // always written (even when empty) so the frontend can tell a
    // new-format recording (codes in metadata, clean note) from a legacy
    // one (codes inline in the note, mined as fallback). `context` and
    // `patient_context` are likewise written unconditionally — null when
    // absent — so the metadata always mirrors the inputs of the CURRENT
    // note. Writing them only when non-empty left a prior generation's
    // context attached to a note that was regenerated without it (the
    // fields repopulate from metadata on the next recording switch). All
    // readers treat null like an absent key (frontend
    // `contextFromMetadata` type-checks strings; the sync wire builder
    // reads via `as_str()`).
    let mut metadata_patch: Vec<(String, serde_json::Value)> = vec![(
        "icd_codes".to_string(),
        serde_json::to_value(&icd_codes).unwrap_or_else(|_| serde_json::json!([])),
    )];
    metadata_patch.push((
        "context".to_string(),
        context
            .filter(|c| !c.is_empty())
            .map(|c| serde_json::Value::String(c.to_string()))
            .unwrap_or(serde_json::Value::Null),
    ));
    metadata_patch.push((
        "patient_context".to_string(),
        patient_context
            .filter(|pc| !patient_context_is_empty(pc))
            .and_then(|pc| serde_json::to_value(pc).ok())
            .unwrap_or(serde_json::Value::Null),
    ));

    // The stat merges under generation_stats.soap — record it on a scratch
    // object and ship just that sub-object as the patch entry (the persist
    // merges one level, preserving sibling doc-type stats).
    let mut stats_scratch = serde_json::json!({});
    medical_core::types::recording::record_completion_stat(
        &mut stats_scratch,
        "soap",
        provider.name(),
        &model_name,
        &response.usage,
        generation_elapsed,
    );
    if let Some(stats) = stats_scratch.get("generation_stats") {
        metadata_patch.push(("generation_stats".to_string(), stats.clone()));
    }

    // ── Stage17 R3 (C5): CAS publish with the unified bound payload ────
    // The bound payload carries the patch AND the freshness digests so the
    // in-transaction provenance row is written atomically on Applied (and
    // on a later explicit draft apply).
    let input_digest = super::freshness::soap_input_digest(
        &soap_start.recording_snapshot,
        config,
        template,
        context,
        patient_context,
        specialty_prompt_digest.as_deref(),
    );
    let output_digest = super::freshness::digest_str(soap_text.trim());
    let bound_metadata_json = serde_json::to_string(&serde_json::json!({
        "metadata_patch": serde_json::to_value(&metadata_patch).unwrap_or(serde_json::json!([])),
        "input_digest": input_digest,
        "output_digest": output_digest,
    }))
    .unwrap_or_else(|_| "{}".into());

    // Atomically honor a late cancellation and disarm further cancel requests
    // before entering durable publication so `cancel_generation` can never
    // return `Ok(true)` while the document is being committed.
    super::helpers::commit_generation_to_publish(state, recording_id, cancel)?;

    // C1/C2: coordinator-owned publish task (rendezvous → admission →
    // CAS → retry-memory conversion). Promote the reservation to active
    // publication BEFORE spawning so the exit barrier holds until the
    // generated SOAP note is durably persisted. Dropping this future
    // (pipeline cancellation) never orphans the output.
    reservation.enter_publication();
    let outcome = super::helpers::run_producer_publish(
        state,
        app,
        soap_start.clone(),
        soap_text.clone(),
        bound_metadata_json.clone(),
        metadata_patch,
        Vec::new(), // metadata_remove — none for SOAP
        reservation,
    )
    .await;

    match outcome {
        ProducerPublishOutcome::Applied { .. } => {
            // ── Training-corpus capture ─────────────────────────────────
            // Only record into `generations` AFTER the publish actually
            // applied (P1-26): inserting before `run_producer_publish` left
            // unapplied conflict drafts at max `regeneration_seq`, so the
            // clinician's next edit of the PREVIOUS note attached its
            // `final_text` to the unapplied draft. Best-effort by
            // construction — failures log at warn and never break SOAP.
            let capture_generation_id = capture_training_generation(
                &state.db,
                recording_uuid,
                config.capture_for_training,
                template,
                transcript,
                context,
                patient_context,
                provider.name(),
                &model_name,
                &soap_text,
            )
            .await;
            finalize_training_generation(
                &state.db,
                capture_generation_id,
                recording_uuid,
                &soap_text,
            )
            .await;

            if let Some(handle) = app {
                super::emit_outcome_progress(
                    handle,
                    "soap",
                    recording_id,
                    &super::GenerationOutcome::applied(soap_text.clone()),
                );
            }

            Ok(super::GenerationOutcome::applied(soap_text))
        }

        ProducerPublishOutcome::DraftRetained {
            draft_id,
            conflict_reason,
            ..
        } => {
            // Output was not applied — conflict with clinician edits.
            // Do NOT finalize training or write provenance.
            let outcome =
                super::GenerationOutcome::draft_retained(soap_text, draft_id, conflict_reason);
            if let Some(handle) = app {
                super::emit_outcome_progress(handle, "soap", recording_id, &outcome);
            }
            Ok(outcome)
        }

        ProducerPublishOutcome::PreservationFailed {
            job_id,
            conflict_reason,
            ..
        } => {
            // The coordinator-owned task already stored the draft in
            // bounded retry memory (result surfaced, never ignored).
            let outcome =
                super::GenerationOutcome::preservation_failed(soap_text, job_id, conflict_reason);
            if let Some(handle) = app {
                super::emit_outcome_progress(handle, "soap", recording_id, &outcome);
            }
            Ok(outcome)
        }
    }
}

/// Record the draft generation into the `generations` table (training
/// corpus, capture step). Returns the new row's ID when capture actually
/// inserted one — `None` otherwise (capture disabled, recording ID
/// unparseable, DB unavailable, or insert failure). Never errors.
///
/// The rusqlite insert runs inside `spawn_blocking` — the invariant every
/// other DB access in this file already follows (never block the async
/// runtime on SQLite).
#[allow(clippy::too_many_arguments)]
async fn capture_training_generation(
    db: &Arc<medical_db::Database>,
    recording_uuid: Option<Uuid>,
    capture_enabled: bool,
    template: Option<&str>,
    transcript: &str,
    context: Option<&str>,
    patient_context: Option<&PatientContext>,
    provider_name: &str,
    model_name: &str,
    soap_text: &str,
) -> Option<Uuid> {
    let rec_uuid = recording_uuid?;
    if !capture_enabled {
        return None;
    }
    // Owned copies for the blocking worker; borrows don't cross the
    // 'static closure boundary, so the insert is assembled INSIDE it from
    // the moved-in owned values.
    let db = Arc::clone(db);
    let provider_owned = provider_name.to_string();
    let model_owned = model_name.to_string();
    let template_owned = template.map(str::to_string);
    let transcript_owned = transcript.to_string();
    let soap_owned = soap_text.to_string();
    let context_blob =
        serde_json::json!({ "context": context, "patient_context": patient_context });
    let context_json = context_blob.to_string();
    let result = tokio::task::spawn_blocking(move || -> AppResult<_> {
        let insert = medical_db::generations::GenerationInsert {
            recording_id: rec_uuid,
            output_type: "soap",
            ai_provider: provider_owned.as_str(),
            ai_model: model_owned.as_str(),
            prompt_template_name: template_owned.as_deref(),
            input_transcript: transcript_owned.as_str(),
            input_context_json: Some(context_json.as_str()),
            draft_text: soap_owned.as_str(),
        };
        let conn = db.conn()?;
        Ok(medical_db::generations::GenerationsRepo::record_generation(
            &conn, insert,
        )?)
    })
    .await;
    match result {
        Ok(Ok(g)) => {
            tracing::debug!(generation_id = %g.id, "captured SOAP generation for training corpus");
            Some(g.id)
        }
        Ok(Err(e)) => {
            tracing::warn!(
                error_kind = crate::phi_safe_log::app_error_kind(&e),
                sqlite_extended_code = crate::phi_safe_log::app_error_sqlite_code(&e).unwrap_or(0),
                "training-corpus capture failed; continuing"
            );
            None
        }
        Err(e) => {
            tracing::warn!(
                error_kind = crate::phi_safe_log::join_error_kind(&e),
                "training-corpus capture task panicked; continuing"
            );
            None
        }
    }
}

/// Mirror the saved text into the generations row's `final_text` and kick
/// off the edit-distance task (training corpus, finalize step). Only runs
/// when capture actually inserted a row above — gating on
/// `capture_generation_id` avoids the GenerationsRepo round trip on every
/// SOAP generation for users who haven't opted into capture. Never errors.
///
/// The rusqlite update runs inside `spawn_blocking`, same as the capture
/// step above.
async fn finalize_training_generation(
    db: &Arc<medical_db::Database>,
    capture_generation_id: Option<Uuid>,
    recording_uuid: Option<Uuid>,
    soap_text: &str,
) {
    if capture_generation_id.is_none() {
        return;
    }
    // Invariant: capture_generation_id is Some only when recording_uuid was
    // Some (capture_training_generation returns None otherwise). Distrust
    // the invariant instead of panicking on it — this helper is best-effort
    // ("Never errors"), and release builds abort the whole app on panic.
    let Some(rec_uuid) = recording_uuid else {
        tracing::warn!(
            "training-corpus finalize: capture id present but recording id missing; skipping"
        );
        return;
    };
    let db_for_task = Arc::clone(db);
    let db = Arc::clone(db);
    let owned_soap = soap_text.to_string();
    let result = tokio::task::spawn_blocking(move || -> AppResult<_> {
        let conn = db.conn()?;
        Ok(medical_db::generations::GenerationsRepo::update_final_text(
            &conn,
            rec_uuid,
            "soap",
            &owned_soap,
        )?)
    })
    .await;
    match result {
        Ok(Ok(Some(g))) => {
            tracing::debug!(generation_id = %g.id, "updated final_text on generations row");
            spawn_edit_distance_task(
                db_for_task,
                g.id,
                g.draft_text.clone(),
                soap_text.to_string(),
            );
        }
        Ok(Ok(None)) => {}
        Ok(Err(e)) => {
            tracing::warn!(
                error_kind = crate::phi_safe_log::app_error_kind(&e),
                sqlite_extended_code = crate::phi_safe_log::app_error_sqlite_code(&e).unwrap_or(0),
                "training-corpus finalize failed; continuing"
            );
        }
        Err(e) => {
            tracing::warn!(
                error_kind = crate::phi_safe_log::join_error_kind(&e),
                "training-corpus finalize task panicked; continuing"
            );
        }
    }
}

/// Spawn a blocking task that computes word-level Levenshtein between the
/// draft and the final (saved) text, then writes the result back to the
/// `generations` row. Best-effort: failures log at warn and are discarded.
///
/// `pub(crate)` so the edit-save command in `recordings_edit` can reuse it.
pub(crate) fn spawn_edit_distance_task(
    db: Arc<medical_db::Database>,
    generation_id: Uuid,
    draft: String,
    final_text: String,
) {
    tokio::task::spawn_blocking(move || {
        let (distance, ratio) =
            medical_processing::edit_distance::word_edit_distance(&draft, &final_text);
        match db.conn() {
            Ok(conn) => {
                if let Err(e) = medical_db::generations::GenerationsRepo::set_edit_distance(
                    &conn,
                    generation_id,
                    distance as i64,
                    ratio,
                ) {
                    tracing::warn!(
                        error_kind = crate::phi_safe_log::db_error_kind(&e),
                        sqlite_extended_code = crate::phi_safe_log::db_error_sqlite_code(&e),
                        generation_id = %generation_id,
                        "set_edit_distance failed"
                    );
                }
            }
            Err(e) => {
                tracing::warn!(
                    error_kind = crate::phi_safe_log::db_error_kind(&e),
                    sqlite_extended_code = crate::phi_safe_log::db_error_sqlite_code(&e),
                    generation_id = %generation_id,
                    "edit-distance task could not open DB connection"
                );
            }
        }
    });
}

#[cfg(test)]
pub(crate) async fn generate_soap_inner_for_test_with(
    state: &AppState,
    recording_id: &str,
    inputs: &super::freshness::CurrentDocInputs,
) -> AppResult<String> {
    // The freshness suites exercise the write path and consume the text;
    // map the typed outcome back to the generated text (an applied or
    // retained draft both produced that text).
    generate_soap_inner(
        state,
        None,
        recording_id,
        inputs.template.as_deref(),
        inputs.context.as_deref(),
        inputs.patient_context.as_ref(),
    )
    .await
    .map(|outcome| outcome.text)
}

#[cfg(test)]
mod preflight_tests {
    use super::super::test_helpers::{assert_endpoint_offline, build_test_state_with_recording};
    use super::*;
    use medical_core::types::settings::AppConfig;

    #[tokio::test]
    async fn generate_soap_returns_endpoint_offline_when_ai_unreachable() {
        // 192.0.2.1 is RFC 5737 TEST-NET-1 — guaranteed unrouteable, so
        // the probe times out within PROBE_TIMEOUT (3s).
        let mut config = AppConfig::default();
        config.ai_provider = "ollama".to_string();
        config.allow_public_endpoint = true; // Explicit opt-in for the reserved test destination.
        config.ollama_host = "192.0.2.1".to_string();
        config.ollama_port = 11434;
        config.ai_model = "llama3".to_string();

        let (state, recording_id) =
            build_test_state_with_recording(config, "Patient reports headache and fatigue.").await;

        let start = std::time::Instant::now();
        let result = generate_soap_inner(
            &state,
            None, // app — no AppHandle in tests
            &recording_id,
            None, // template
            None, // context
            None, // patient_context
        )
        .await;
        assert_endpoint_offline(result, "Ollama", start);
    }
}

#[cfg(test)]
mod stats_tests {
    use super::super::test_helpers::{MockCompletionProvider, build_test_state_with_provider};
    use super::*;
    use medical_core::types::recording::GenerationStat;
    use medical_core::types::settings::AppConfig;

    #[tokio::test]
    async fn generate_soap_records_generation_stats_in_metadata() {
        let mut config = AppConfig::default();
        config.ai_provider = "ollama".to_string();
        // Loopback → preflight probe is skipped; the mock serves completions.
        config.ollama_host = "localhost".to_string();
        config.ai_model = "llama3".to_string();

        let provider = std::sync::Arc::new(MockCompletionProvider::new(
            "ollama",
            "S: Headache for 3 days.\nA: Tension headache.\nP: Rest, follow up in 2 weeks.",
            200,
        ));
        let (state, recording_id) = build_test_state_with_provider(
            config,
            "Patient reports headache and fatigue.",
            provider,
        )
        .await;

        let soap = generate_soap_inner(&state, None, &recording_id, None, None, None)
            .await
            .expect("generation with mock provider succeeds")
            .text;
        assert!(!soap.is_empty());

        let uuid = Uuid::parse_str(&recording_id).expect("valid uuid");
        let conn = state.db.conn().expect("conn");
        let rec = medical_db::recordings::RecordingsRepo::get_by_id(&conn, &uuid)
            .expect("recording persisted");

        let stat: GenerationStat =
            serde_json::from_value(rec.metadata["generation_stats"]["soap"].clone())
                .expect("soap stat recorded");
        assert_eq!(stat.provider, "ollama");
        assert_eq!(stat.model, "llama3");
        assert_eq!(stat.prompt_tokens, 128);
        assert_eq!(stat.completion_tokens, 200);
        assert!(stat.tokens_per_second.is_finite());
        assert!(stat.tokens_per_second > 0.0);

        assert_eq!(
            medical_core::types::recording::latest_tokens_per_second(&rec.metadata),
            Some(stat.tokens_per_second)
        );
    }

    /// The stored + returned SOAP note must be free of ICD code lines; the
    /// codes move to `metadata.icd_codes` for the billing-code list.
    #[tokio::test]
    async fn generate_soap_strips_icd_lines_into_metadata() {
        let mut config = AppConfig::default();
        config.ai_provider = "ollama".to_string();
        config.ollama_host = "localhost".to_string();
        config.ai_model = "llama3".to_string();

        let provider = std::sync::Arc::new(MockCompletionProvider::new(
            "ollama",
            "ICD-9 Code: 847.2 — Sprain of lumbar\nICD-9 Code: 724.5 — Lumbago\nICD-9 Code: 719.43 - Pain in ankle\n\nSubjective:\n- Chief complaint: back pain\n\nAssessment:\n- Lumbar strain",
            200,
        ));
        let (state, recording_id) = build_test_state_with_provider(
            config,
            "Patient reports back pain after lifting boxes.",
            provider,
        )
        .await;

        let soap = generate_soap_inner(&state, None, &recording_id, None, None, None)
            .await
            .expect("generation with mock provider succeeds")
            .text;

        // Returned text: no code lines, clinical content intact, and the
        // hyphen-separated description is not stranded as an orphan bullet.
        assert!(
            !soap.contains("ICD-9"),
            "returned note must be code-free: {soap}"
        );
        assert!(
            !soap.contains("- Pain in ankle"),
            "no orphaned description bullet: {soap}"
        );
        assert!(soap.contains("Subjective:"));
        assert!(soap.contains("Lumbar strain"));

        let uuid = Uuid::parse_str(&recording_id).expect("valid uuid");
        let conn = state.db.conn().expect("conn");
        let rec = medical_db::recordings::RecordingsRepo::get_by_id(&conn, &uuid)
            .expect("recording persisted");

        // Persisted note: also code-free.
        let stored = rec.soap_note.as_deref().expect("soap_note persisted");
        assert!(
            !stored.contains("ICD-9"),
            "stored note must be code-free: {stored}"
        );

        // Metadata: structured codes with their model-written titles — the
        // hyphen-separated line keeps its description too (bullet-split
        // regression).
        let codes = rec.metadata["icd_codes"]
            .as_array()
            .expect("icd_codes array in metadata");
        assert_eq!(codes.len(), 3);
        assert_eq!(codes[0]["code"], "847.2");
        assert_eq!(codes[0]["description"], "Sprain of lumbar");
        assert_eq!(codes[0]["kind"], "icd9");
        assert_eq!(codes[1]["code"], "724.5");
        assert_eq!(codes[2]["code"], "719.43");
        assert_eq!(codes[2]["description"], "Pain in ankle");
    }

    /// A note with no code lines must round-trip untouched, with an empty
    /// `icd_codes` array still written (new-format marker).
    #[tokio::test]
    async fn generate_soap_without_codes_writes_empty_metadata_array() {
        let mut config = AppConfig::default();
        config.ai_provider = "ollama".to_string();
        config.ollama_host = "localhost".to_string();
        config.ai_model = "llama3".to_string();

        let provider = std::sync::Arc::new(MockCompletionProvider::new(
            "ollama",
            "Subjective:\n- Headache for 3 days.\n\nPlan:\n- Rest",
            200,
        ));
        let (state, recording_id) = build_test_state_with_provider(
            config,
            "Patient reports headache and fatigue.",
            provider,
        )
        .await;

        let soap = generate_soap_inner(&state, None, &recording_id, None, None, None)
            .await
            .expect("generation with mock provider succeeds")
            .text;
        assert!(soap.contains("Headache for 3 days."));

        let uuid = Uuid::parse_str(&recording_id).expect("valid uuid");
        let conn = state.db.conn().expect("conn");
        let rec = medical_db::recordings::RecordingsRepo::get_by_id(&conn, &uuid)
            .expect("recording persisted");
        assert_eq!(
            rec.metadata["icd_codes"].as_array().map(Vec::len),
            Some(0),
            "empty icd_codes array written as new-format marker"
        );
    }
    /// The finalize helper is documented "Never errors" and must not panic
    /// (release builds abort the whole app on panic) even if the
    /// capture-id/recording-id invariant is ever broken by a caller change.
    /// Previously this path hit `.expect(...)` — tech-debt review 2026-08-25.
    #[tokio::test]
    async fn finalize_skips_gracefully_when_invariant_broken() {
        let db = Arc::new(medical_db::Database::open_in_memory().expect("db"));
        // Capture id present but recording id missing — returns after the
        // warn, without touching the DB.
        finalize_training_generation(&db, Some(Uuid::new_v4()), None, "S: ok").await;
    }
}

/// Regression tests (SOAP pipeline review 2026-09-04): a completion that
/// post-processing empties must be rejected before anything is persisted,
/// and a regeneration without context must clear the stale metadata keys.
#[cfg(test)]
mod postprocess_rejection_tests {
    use super::super::MAX_CONTEXT_CHARS;
    use super::super::test_helpers::{MockCompletionProvider, build_test_state_with_provider};
    use super::*;
    use medical_core::types::settings::AppConfig;

    fn base_config() -> AppConfig {
        let mut config = AppConfig::default();
        config.ai_provider = "ollama".to_string();
        // Loopback → preflight probe is skipped; the mock serves completions.
        config.ollama_host = "localhost".to_string();
        config.ai_model = "llama3".to_string();
        config
    }

    fn note_provider() -> std::sync::Arc<MockCompletionProvider> {
        std::sync::Arc::new(MockCompletionProvider::new(
            "ollama",
            "Subjective:\n- Chief complaint: back pain\n\nPlan:\n- Rest",
            200,
        ))
    }

    async fn loaded_recording(
        state: &AppState,
        recording_id: &str,
    ) -> medical_core::types::recording::Recording {
        let uuid = Uuid::parse_str(recording_id).expect("valid uuid");
        let conn = state.db.conn().expect("conn");
        medical_db::recordings::RecordingsRepo::get_by_id(&conn, &uuid).expect("recording row")
    }

    /// A completion consisting solely of ICD code lines passes the raw
    /// emptiness check (the model DID return content) but post-processing
    /// extracts every line away. Previously the empty note was persisted,
    /// a "completed" progress event emitted, and the success toast shown.
    #[tokio::test]
    async fn generate_soap_rejects_codes_only_completion_without_persisting() {
        let provider = std::sync::Arc::new(MockCompletionProvider::new(
            "ollama",
            "ICD-9 Code: 847.2 — Sprain of lumbar\nICD-9 Code: 724.5 — Lumbago",
            200,
        ));
        let (state, recording_id) = build_test_state_with_provider(
            base_config(),
            "Patient reports back pain after lifting boxes.",
            provider,
        )
        .await;

        let result = generate_soap_inner(&state, None, &recording_id, None, None, None).await;
        let err = result.expect_err("codes-only completion must be rejected");
        assert!(
            err.to_string().contains("empty"),
            "expected empty-note error, got: {err}"
        );

        let rec = loaded_recording(&state, &recording_id).await;
        assert!(
            rec.soap_note.is_none(),
            "no empty note persisted: {:?}",
            rec.soap_note
        );
        assert!(
            rec.metadata.get("icd_codes").is_none(),
            "no metadata patch applied on rejection: {}",
            rec.metadata
        );
    }

    /// Whitespace-only output also becomes an empty note after clean_text
    /// trims it — same "rejected like empty everywhere" rule the other
    /// generators already enforce.
    #[tokio::test]
    async fn generate_soap_rejects_whitespace_only_completion() {
        let provider = std::sync::Arc::new(MockCompletionProvider::new("ollama", "   \n\t  ", 200));
        let (state, recording_id) = build_test_state_with_provider(
            base_config(),
            "Patient reports headache and fatigue.",
            provider,
        )
        .await;

        let result = generate_soap_inner(&state, None, &recording_id, None, None, None).await;
        assert!(
            result.is_err(),
            "whitespace-only completion must be rejected"
        );

        let rec = loaded_recording(&state, &recording_id).await;
        assert!(rec.soap_note.is_none(), "no empty note persisted");
    }

    /// Regenerating without context/patient-context must CLEAR the previous
    /// generation's values from metadata — writing them only when non-empty
    /// left a stale prior context attached to the new note, and the fields
    /// repopulate from metadata on the next recording switch.
    #[tokio::test]
    async fn generate_soap_clears_stale_context_metadata_when_regenerated_without() {
        let (state, recording_id) = build_test_state_with_provider(
            base_config(),
            "Patient reports back pain after lifting boxes.",
            note_provider(),
        )
        .await;

        let pc = PatientContext {
            patient_name: None,
            prior_soap_notes: vec![],
            medications: vec!["Lisinopril 10mg PO daily".into()],
            allergies: vec![],
            conditions: vec!["Hypertension".into()],
        };

        // First generation WITH context — metadata records both inputs.
        let _first = generate_soap_inner(
            &state,
            None,
            &recording_id,
            None,
            Some("prior visit notes"),
            Some(&pc),
        )
        .await
        .expect("first generation succeeds");
        let rec = loaded_recording(&state, &recording_id).await;
        assert_eq!(
            rec.metadata["context"],
            serde_json::json!("prior visit notes")
        );
        assert_eq!(
            rec.metadata["patient_context"]["medications"][0],
            serde_json::json!("Lisinopril 10mg PO daily")
        );

        // Regeneration WITHOUT them — the stale values must be cleared to
        // null, not silently retained.
        let _second = generate_soap_inner(&state, None, &recording_id, None, None, None)
            .await
            .expect("second generation succeeds");
        let rec = loaded_recording(&state, &recording_id).await;
        assert!(
            rec.metadata
                .get("context")
                .is_none_or(serde_json::Value::is_null),
            "stale context must be cleared: {}",
            rec.metadata
        );
        assert!(
            rec.metadata
                .get("patient_context")
                .is_none_or(serde_json::Value::is_null),
            "stale patient_context must be cleared: {}",
            rec.metadata
        );
        // The note itself survives both runs.
        assert!(rec.soap_note.is_some_and(|n| n.contains("back pain")));
    }

    /// A soft-deleted recording must fail FAST — previously the generation
    /// loaded the trashed row, spent the whole LLM call, and only then
    /// failed the persist (which filters deleted_at) with a bare NotFound.
    #[tokio::test]
    async fn generate_soap_fails_fast_for_soft_deleted_recording() {
        let (state, recording_id) = build_test_state_with_provider(
            base_config(),
            "Patient reports back pain after lifting boxes.",
            note_provider(),
        )
        .await;

        let uuid = Uuid::parse_str(&recording_id).expect("valid uuid");
        {
            let conn = state.db.conn().expect("conn");
            medical_db::recordings::RecordingsRepo::soft_delete(&conn, &uuid).expect("soft delete");
        }

        let result = generate_soap_inner(&state, None, &recording_id, None, None, None).await;
        let err = result.expect_err("generation on trashed recording must fail");
        assert!(
            err.to_string().contains("deleted"),
            "expected 'is deleted' error, got: {err}"
        );

        let rec = loaded_recording(&state, &recording_id).await;
        assert!(rec.soap_note.is_none(), "no LLM output persisted");
    }

    /// An oversized custom SOAP prompt (synced in or saved before the cap
    /// existed) is rejected at generation time before any provider call.
    #[tokio::test]
    async fn generate_soap_rejects_oversized_custom_prompt() {
        let mut config = base_config();
        config.custom_soap_prompt = Some("p".repeat(MAX_CONTEXT_CHARS + 1));

        let (state, recording_id) = build_test_state_with_provider(
            config,
            "Patient reports back pain after lifting boxes.",
            note_provider(),
        )
        .await;

        let result = generate_soap_inner(&state, None, &recording_id, None, None, None).await;
        let err = result.expect_err("oversized custom prompt must be rejected");
        assert!(
            matches!(err, AppError::InvalidInput(_)),
            "expected InvalidInput, got: {err}"
        );
        assert!(err.to_string().contains("Custom SOAP prompt too large"));

        let rec = loaded_recording(&state, &recording_id).await;
        assert!(rec.soap_note.is_none(), "no LLM output persisted");
    }
}

/// The selected specialty pack must actually reach the provider. These pin
/// the full command-layer chain — DB config → `resolve_specialty_prompt` →
/// `SoapPromptConfig` → the sent system prompt — so a regression anywhere
/// in the threading silently reverts users to the family-medicine default.
#[cfg(test)]
mod specialty_flow_tests {
    use super::super::test_helpers::{MockCompletionProvider, build_test_state_with_provider};
    use super::*;
    use medical_core::types::settings::AppConfig;
    use medical_processing::specialty::SAFETY_BLOCK;
    use std::sync::Arc;

    fn base_config() -> AppConfig {
        let mut config = AppConfig::default();
        config.ai_provider = "ollama".to_string();
        // Loopback → preflight probe is skipped; the mock serves completions.
        config.ollama_host = "localhost".to_string();
        config.ai_model = "llama3".to_string();
        config
    }

    #[tokio::test]
    async fn generate_soap_sends_the_selected_specialty_pack_prompt() {
        let mut config = base_config();
        config.specialty = Some("psychiatry".into());

        let provider = Arc::new(MockCompletionProvider::new(
            "ollama",
            "Subjective:\n- Chief complaint: low mood\n\nPlan:\n- Follow up in 4 weeks",
            200,
        ));
        let (state, recording_id) = build_test_state_with_provider(
            config,
            "Patient reports low mood and poor sleep.",
            provider.clone(),
        )
        .await;

        let _out = generate_soap_inner(&state, None, &recording_id, None, None, None)
            .await
            .expect("generation with mock provider succeeds");

        let system = provider
            .last_system_prompt()
            .expect("system prompt captured");
        assert!(
            system.starts_with("You are a psychiatrist"),
            "the psychiatry pack prompt must be sent, got: {}…",
            system.chars().take(80).collect::<String>()
        );
        assert!(
            !system.contains("You are a physician creating a SOAP note"),
            "the family-medicine default must NOT be sent when psychiatry is selected"
        );
        assert!(
            system.ends_with(SAFETY_BLOCK),
            "the locked safety block must be the last thing the model reads"
        );
        // Placeholders the pack body declares are substituted at build time.
        assert!(!system.contains("{template_guidance}"));
    }

    #[tokio::test]
    async fn generate_soap_without_specialty_sends_the_default_prompt() {
        let provider = Arc::new(MockCompletionProvider::new(
            "ollama",
            "Subjective:\n- Chief complaint: back pain\n\nPlan:\n- Rest",
            200,
        ));
        let (state, recording_id) = build_test_state_with_provider(
            base_config(),
            "Patient reports back pain after lifting boxes.",
            provider.clone(),
        )
        .await;

        let _out = generate_soap_inner(&state, None, &recording_id, None, None, None)
            .await
            .expect("generation with mock provider succeeds");

        let system = provider
            .last_system_prompt()
            .expect("system prompt captured");
        assert!(
            system.starts_with("You are a physician creating a SOAP note"),
            "no selection → the family-medicine default: {}…",
            system.chars().take(80).collect::<String>()
        );
        assert!(system.ends_with(SAFETY_BLOCK));
    }

    /// Custom free-text still wins over the pack on the command path.
    #[tokio::test]
    async fn generate_soap_custom_prompt_beats_the_selected_pack() {
        let mut config = base_config();
        config.specialty = Some("psychiatry".into());
        config.custom_soap_prompt = Some("CUSTOM WINS outright.".into());

        let provider = Arc::new(MockCompletionProvider::new(
            "ollama",
            "Subjective:\n- Chief complaint: low mood\n\nPlan:\n- Follow up",
            200,
        ));
        let (state, recording_id) =
            build_test_state_with_provider(config, "Patient reports low mood.", provider.clone())
                .await;

        let _out = generate_soap_inner(&state, None, &recording_id, None, None, None)
            .await
            .expect("generation with mock provider succeeds");

        let system = provider
            .last_system_prompt()
            .expect("system prompt captured");
        assert!(
            system.starts_with("CUSTOM WINS"),
            "custom free-text must win outright: {}…",
            system.chars().take(80).collect::<String>()
        );
        assert!(!system.contains("You are a psychiatrist"));
    }

    #[tokio::test]
    async fn generate_soap_honors_icd10_and_icd11_settings_and_persists_kind() {
        for (version, expected_header, llm_output, expected_code, expected_kind) in [
            (
                medical_core::types::settings::IcdVersion::Icd10,
                "ICD-10 CODE SELECTION",
                "ICD-10 Code: U07.1 — COVID-19\nICD-10 Code: I10 — Essential hypertension\n\nSubjective:\n- Chief complaint: cough and fever\n\nAssessment:\n- COVID-19",
                "U07.1",
                "icd10",
            ),
            (
                medical_core::types::settings::IcdVersion::Icd11,
                "ICD-11 CODE SELECTION",
                "ICD-11 Code: BA41.0&XA7RE3&XA7NQ7 — Acute STEMI\nICD-11 Code: 5A11 — Type 2 diabetes mellitus\n\nSubjective:\n- Chief complaint: chest pain\n\nAssessment:\n- Acute STEMI",
                "BA41.0&XA7RE3&XA7NQ7",
                "icd11",
            ),
        ] {
            let mut config = base_config();
            config.icd_version = version;

            let provider = Arc::new(MockCompletionProvider::new("ollama", llm_output, 200));
            let (state, recording_id) = build_test_state_with_provider(
                config,
                "Patient has hypertension, diabetes, and acute chest pain.",
                provider.clone(),
            )
            .await;

            let soap = generate_soap_inner(&state, None, &recording_id, None, None, None)
                .await
                .expect("generation succeeds")
                .text;
            assert!(!soap.contains("ICD-10"), "note body must be code-free");
            assert!(!soap.contains("ICD-11"), "note body must be code-free");

            let sys = provider.last_system_prompt().expect("system prompt");
            assert!(
                sys.contains(expected_header),
                "system prompt must contain {expected_header}"
            );
            assert!(
                !sys.contains("BC MSP"),
                "ICD-10/11 system prompt must not leak BC MSP text"
            );

            let uuid = Uuid::parse_str(&recording_id).expect("valid uuid");
            let conn = state.db.conn().expect("conn");
            let rec = medical_db::recordings::RecordingsRepo::get_by_id(&conn, &uuid)
                .expect("recording row");
            let codes = rec.metadata["icd_codes"]
                .as_array()
                .expect("icd_codes persisted");
            assert_eq!(codes.len(), 2);
            assert_eq!(codes[0]["code"], expected_code);
            assert_eq!(codes[0]["kind"], expected_kind);
        }
    }

    /// P1-26 regression: when SOAP v2 hits a publish conflict (`draft_retained`),
    /// no row may be inserted into `generations`, so a subsequent clinician edit
    /// of SOAP v1 still attaches `final_text` to SOAP v1's generation row rather
    /// than an unapplied SOAP v2 row.
    #[tokio::test]
    async fn unapplied_conflict_soap_draft_does_not_corrupt_training_corpus() {
        let mut config = base_config();
        config.capture_for_training = true;

        let provider_v1 = Arc::new(MockCompletionProvider::new(
            "ollama",
            "Subjective:\n- v1 chest pain\n\nAssessment:\n- v1 note",
            200,
        ));
        let (state, recording_id) = build_test_state_with_provider(
            config,
            "Patient presents with chest pain.",
            provider_v1,
        )
        .await;
        let uuid = Uuid::parse_str(&recording_id).expect("valid uuid");

        // 1. Clean SOAP v1 apply — records generation #1.
        let out_v1 = generate_soap_inner(&state, None, &recording_id, None, None, None)
            .await
            .expect("v1 succeeds");
        assert!(out_v1.is_applied(), "v1 must apply cleanly");

        let list_gens = |db: &Arc<medical_db::Database>| -> Vec<(String, String, Option<String>)> {
            let conn = db.conn().unwrap();
            let mut stmt = conn
                .prepare(
                    "SELECT id, draft_text, final_text FROM generations \
                         WHERE recording_id = ?1 ORDER BY regeneration_seq ASC",
                )
                .unwrap();
            stmt.query_map([uuid.to_string()], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            })
            .unwrap()
            .map(Result::unwrap)
            .collect()
        };

        let rows_after_v1 = list_gens(&state.db);
        assert_eq!(rows_after_v1.len(), 1, "v1 must insert 1 generation row");
        let v1_gen_id = rows_after_v1[0].0.clone();
        let v1_draft = rows_after_v1[0].1.clone();

        // 2. Swap provider to return SOAP v2 AND pause publication long enough
        //    for an intervening clinician edit to advance the SOAP identity
        //    generation so `run_producer_publish` returns `draft_retained`.
        let provider_v2 = Arc::new(MockCompletionProvider::new(
            "ollama",
            "Subjective:\n- v2 conflicting draft\n\nAssessment:\n- v2 unapplied",
            200,
        ));
        {
            let mut reg = state.ai_providers.lock().await;
            reg.register(provider_v2 as Arc<dyn medical_core::traits::AiProvider>);
            reg.set_active("ollama");
        }
        // Pause just before publish so we can land an intervening edit while
        // SOAP v2 is in flight, forcing `DraftRetained`.
        let (entered_rx, release_tx, _complete_rx) =
            state.edit_coordinator.pause_next_publication();
        let db_for_edit = Arc::clone(&state.db);
        let soap_v2_fut = generate_soap_inner(&state, None, &recording_id, None, None, None);
        let conflict_driver = async move {
            entered_rx.await.expect("publication entered");
            let conn = db_for_edit.conn().unwrap();
            let tx = medical_db::unchecked_transaction_immediate(&conn).unwrap();
            medical_db::content_identity::ContentIdentityRepo::advance_in_tx(
                &tx,
                &uuid,
                ContentField::SoapNote,
            )
            .unwrap();
            tx.commit().unwrap();
            let _ = release_tx.send(());
        };
        let (out_v2, ()) = tokio::join!(soap_v2_fut, conflict_driver);
        let out_v2 = out_v2.expect("v2 returns conflict outcome");
        assert_eq!(
            out_v2.outcome, "draft_retained",
            "intervening SOAP identity advance must retain conflict draft instead of applying"
        );

        // Unapplied conflict draft must NOT insert a second training row.
        let rows_after_v2 = list_gens(&state.db);
        assert_eq!(
            rows_after_v2.len(),
            1,
            "unapplied conflict draft must not insert a generations row"
        );

        // 3. Clinician saves an edit to SOAP v1 — `update_final_text` must
        //    update v1's generation row (not a bogus v2 row).
        let clinician_edit = "Subjective:\n- v1 chest pain edited by clinician";
        {
            let conn = state.db.conn().unwrap();
            crate::commands::recordings_edit::save_recording_field_inner(
                Arc::clone(&state.db),
                &conn,
                &recording_id,
                "soap_note",
                clinician_edit,
                true,
            )
            .expect("clinician edit succeeds");
        }

        let rows_after_edit = list_gens(&state.db);
        assert_eq!(rows_after_edit.len(), 1);
        assert_eq!(rows_after_edit[0].0, v1_gen_id);
        assert_eq!(rows_after_edit[0].1, v1_draft);
        assert_eq!(
            rows_after_edit[0].2.as_deref(),
            Some(clinician_edit),
            "clinician edit of v1 must attach to v1's generation row"
        );
    }

    /// Item #18 regression: `generate_soap_with_cancel` links an external
    /// pipeline `CancellationToken` to `state.generation_locks`:
    /// 1) Pre-publish cancellation via the pipeline token aborts cleanly with
    ///    `AppError::Cancelled` and releases the generation lock.
    /// 2) Post-`commit_generation_to_publish` cancellation via the pipeline
    ///    token does NOT drop the in-flight publish or falsely report
    ///    `Cancelled` — it finishes durable publication and returns `Ok(Applied)`.
    #[tokio::test]
    async fn generate_soap_with_cancel_respects_pre_and_post_commit_pipeline_cancellation() {
        let config = base_config();
        let provider = Arc::new(MockCompletionProvider::new(
            "ollama",
            "Subjective:\n- Linked cancel note\n\nAssessment:\n- Stable",
            200,
        ));
        let (state, recording_id) =
            build_test_state_with_provider(config, "Patient reports feeling well today.", provider)
                .await;

        // 1. Pre-publish cancellation via external pipeline token.
        let pre_cancel = CancellationToken::new();
        pre_cancel.cancel();
        let err = generate_soap_with_cancel(
            None,
            &state,
            &recording_id,
            None,
            None,
            None,
            Some(&pre_cancel),
        )
        .await
        .expect_err("pre-cancelled pipeline token must cancel Stage 2 SOAP");
        assert!(matches!(err, AppError::Cancelled), "got {err:?}");
        assert!(
            state.generation_locks.lock().unwrap().is_empty(),
            "generation lock must be released after pre-publish cancel"
        );

        // 2. Post-`commit_generation_to_publish` cancellation: pause inside
        //    `run_producer_publish` (which runs AFTER `commit_generation_to_publish`),
        //    fire the pipeline cancel token, release the publish, and confirm
        //    the caller receives `Ok(Applied)` instead of a false `Cancelled`.
        let post_cancel = CancellationToken::new();
        let (entered_rx, release_tx, _complete_rx) =
            state.edit_coordinator.pause_next_publication();
        let cancel_driver_token = post_cancel.clone();
        let driver = async move {
            entered_rx.await.expect("publish entered after commit");
            cancel_driver_token.cancel();
            let _ = release_tx.send(());
        };
        let soap_fut = generate_soap_with_cancel(
            None,
            &state,
            &recording_id,
            None,
            None,
            None,
            Some(&post_cancel),
        );
        let (res, ()) = tokio::join!(soap_fut, driver);
        let outcome = res.expect("committed publish must not be falsely reported as cancelled");
        assert!(outcome.is_applied(), "SOAP publish must report applied");
        assert!(outcome.text.contains("Linked cancel note"));
        assert!(
            state.generation_locks.lock().unwrap().is_empty(),
            "generation lock must be released after post-commit completion"
        );
    }

    /// #28.5 regression: production code in `soap.rs` must never emit raw
    /// `%e` / `?e` error Display/Debug into tracing logs.
    #[test]
    fn soap_production_code_avoids_raw_error_logging() {
        let src = include_str!("soap.rs");
        let code_before_tests = &src[..src.find("#[cfg(test)]").expect("tests mod")];
        for banned in ["error = %", "error = ?", "err = %", "err = ?"] {
            assert!(
                !code_before_tests.contains(banned),
                "soap.rs production code must not contain raw `{banned}` logging"
            );
        }
    }

    /// #139.1 end-to-end regression: generating SOAP under a bundled specialty
    /// (`cardiology`) writes provenance with `specialty_prompt_digest = None`
    /// (matching pre-upgrade rows) so freshness reports `Fresh`, then adding,
    /// editing, or removing a user override for `cardiology` invalidates it.
    #[tokio::test]
    async fn generate_soap_bundled_specialty_provenance_matches_pre_upgrade_and_user_override_stales()
     {
        use super::super::freshness::{CurrentDocInputs, FreshnessStatus, compute_report_for_test};

        let mut config = base_config();
        config.specialty = Some("cardiology".into());

        let provider = Arc::new(MockCompletionProvider::new(
            "ollama",
            "Subjective:\n- Exertional chest pressure\n\nAssessment:\n- Stable angina\n\nPlan:\n- Stress echo",
            200,
        ));
        let (state, recording_id) = build_test_state_with_provider(
            config.clone(),
            "Patient describes exertional chest pressure.",
            provider,
        )
        .await;
        let uuid = Uuid::parse_str(&recording_id).expect("valid uuid");

        generate_soap_inner(&state, None, &recording_id, None, None, None)
            .await
            .expect("bundled cardiology generation succeeds");

        let rec = {
            let conn = state.db.conn().expect("conn");
            medical_db::recordings::RecordingsRepo::get_by_id(&conn, &uuid).expect("rec")
        };

        // Stored provenance digest must equal the pre-upgrade digest (specialty_prompt_digest = None).
        {
            let conn = state.db.conn().expect("conn");
            let prov = medical_db::generation_provenance::GenerationProvenanceRepo::get(
                &conn, uuid, "soap",
            )
            .expect("query prov")
            .expect("prov exists");
            let pre_upgrade =
                super::super::freshness::pre_upgrade_soap_digest_for_test(&rec, &config);
            assert_eq!(
                prov.input_digest, pre_upgrade,
                "bundled specialty provenance must omit specialty_prompt_digest to stay compatible with pre-upgrade rows"
            );

            let report = compute_report_for_test(
                &conn,
                &rec,
                &config,
                &CurrentDocInputs::default(),
                Some(state.data_dir.as_path()),
            );
            assert_eq!(report.soap.status, FreshnessStatus::Fresh);
        }

        // Install a user override pack for `cardiology` → immediately Stale!
        let override_dir = state.data_dir.join("specialties").join("cardiology");
        std::fs::create_dir_all(&override_dir).expect("mkdir");
        std::fs::write(
            override_dir.join("manifest.json"),
            r#"{
                "schema_version": 1,
                "id": "cardiology",
                "name": "Cardiology Override",
                "version": "1.0.0",
                "description": "Custom cardiology",
                "prompts": { "soap": "soap_prompt.md" }
            }"#,
        )
        .expect("write manifest");
        std::fs::write(override_dir.join("soap_prompt.md"), "Custom cardio v1").expect("write v1");

        {
            let conn = state.db.conn().expect("conn");
            let stale = compute_report_for_test(
                &conn,
                &rec,
                &config,
                &CurrentDocInputs::default(),
                Some(state.data_dir.as_path()),
            );
            assert_eq!(stale.soap.status, FreshnessStatus::Stale);
            assert!(stale.soap.reasons.contains(&"inputs_changed"));
        }

        // Regenerate under the user override → Fresh again!
        generate_soap_inner(&state, None, &recording_id, None, None, None)
            .await
            .expect("user override regeneration succeeds");
        let rec_v2 = {
            let conn = state.db.conn().expect("conn");
            medical_db::recordings::RecordingsRepo::get_by_id(&conn, &uuid).expect("rec")
        };
        {
            let conn = state.db.conn().expect("conn");
            let fresh = compute_report_for_test(
                &conn,
                &rec_v2,
                &config,
                &CurrentDocInputs::default(),
                Some(state.data_dir.as_path()),
            );
            assert_eq!(fresh.soap.status, FreshnessStatus::Fresh);
        }

        // Remove the user override (falls back to bundled) → Stale again!
        std::fs::remove_dir_all(&override_dir).expect("remove override");
        {
            let conn = state.db.conn().expect("conn");
            let stale_after_remove = compute_report_for_test(
                &conn,
                &rec_v2,
                &config,
                &CurrentDocInputs::default(),
                Some(state.data_dir.as_path()),
            );
            assert_eq!(stale_after_remove.soap.status, FreshnessStatus::Stale);
            assert!(stale_after_remove.soap.reasons.contains(&"inputs_changed"));
        }
    }
}
