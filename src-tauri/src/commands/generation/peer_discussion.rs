//! `generate_peer_discussion` Tauri command — turns a recording's transcript
//! into a structured peer discussion note.

use medical_core::error::{AppError, AppResult};
use medical_db::content_identity::ContentField;
use medical_processing::document_generator;
use medical_processing::peer_discussion::{self, PeerDiscussionPromptConfig};
use tokio_util::sync::CancellationToken;
use tracing::{debug, info};

use crate::state::AppState;

use super::super::specialty::resolve_specialty_prompt_with_source;
use super::e2_publish::ProducerPublishOutcome;
use super::helpers::{
    acquire_generation_lock, build_completion_request, context_metadata_patch,
    ensure_nonempty_output, ensure_prompt_within_cap, fold_structured_context, fresh_stats_patch,
    load_recording_and_settings, require_transcript, run_generation_command, stream_with_events,
    validate_patient_context,
};

use medical_processing::specialty::DocType as PackDocType;

/// Generate a peer discussion note from a recording's transcript.
///
/// Emits `generation-progress` events with `type: "peer_discussion"` and
/// statuses `"started"` / `"completed"` / `"failed"`.
#[tauri::command]
#[allow(clippy::too_many_arguments)] // Tauri command args map the frontend payload 1:1
pub async fn generate_peer_discussion(
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
    recording_id: String,
    physician_name: String,
    specialty: String,
    reason: String,
    context: Option<String>,
    patient_context: Option<medical_core::types::PatientContext>,
) -> AppResult<super::GenerationOutcome> {
    // One generation per recording at a time (see acquire_generation_lock).
    let (_generation_lock, cancel_token) = acquire_generation_lock(&state, &recording_id)?;

    if physician_name.trim().is_empty() {
        return Err(AppError::InvalidInput(
            "Physician name is required.".to_string(),
        ));
    }
    if reason.trim().is_empty() {
        return Err(AppError::Other(
            "Reason for discussion is required.".to_string(),
        ));
    }

    if let Some(ref pc) = patient_context {
        validate_patient_context(pc)?;
    }

    // F2 Rust fold: structured lists + freeform notes/OCR, one string.
    let folded = fold_structured_context(patient_context.as_ref(), context.as_deref());

    let inner = generate_peer_discussion_inner(
        &state,
        Some(&app),
        &recording_id,
        &physician_name,
        &specialty,
        &reason,
        folded.as_deref(),
        patient_context.as_ref(),
        context.as_deref(),
        &cancel_token,
    );
    run_generation_command(
        &app,
        &recording_id,
        "peer_discussion",
        folded.as_deref(),
        inner,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn generate_peer_discussion_inner(
    state: &AppState,
    app: Option<&tauri::AppHandle>,
    recording_id: &str,
    physician_name: &str,
    specialty: &str,
    reason: &str,
    context: Option<&str>,
    patient_context: Option<&medical_core::types::PatientContext>,
    raw_context: Option<&str>,
    cancel: &CancellationToken,
) -> AppResult<super::GenerationOutcome> {
    if cancel.is_cancelled() {
        return Err(AppError::Cancelled);
    }

    // C2: reserve a bounded retry-capacity slot BEFORE any inference. A
    // full pool refuses the new producer start cleanly here — never an
    // eviction of an unpersisted draft later.
    let mut retry_reservation = state
        .edit_coordinator
        .reserve_retry_capacity()
        .map_err(AppError::Other)?;
    // Pre-inference: counts toward MAX_RETRY_DRAFTS capacity without blocking
    // coordinated Quit/Restart while LLM inference is still cancellable.
    retry_reservation.mark_pre_inference();

    let (recording, settings, config) = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(AppError::Cancelled),
        res = load_recording_and_settings(&state.db, recording_id) => res?,
    };

    // Same generation-time cap every custom prompt gets — covers configs
    // that arrived via sync.
    ensure_prompt_within_cap(
        settings.custom_peer_discussion_prompt.as_deref(),
        "peer discussion",
    )?;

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
            medical_core::preflight::CommandKind::GeneratePeerDiscussion,
            &config,
            &dispatch,
        ) => res?,
    };
    let provider = dispatch.provider;

    // ── Stage17 E2: capture pre-inference identity snapshot ────────
    let model_name = settings.model.clone();
    let peer_start = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(AppError::Cancelled),
        res = super::e2_publish::capture_start_snapshot_async(
            &state.db,
            recording.id,
            ContentField::PeerDiscussion,
            &[ContentField::Transcript],
            &settings.ai_provider,
            &model_name,
            "peer_discussion",
        ) => res?,
    };

    // C1: prompts/stats read the COHERENT captured snapshot — never the
    // earlier load.
    let mut captured = peer_start.recording_snapshot.clone();

    let transcript = require_transcript(&peer_start.recording_snapshot)?;

    // PHI guard: physician_name/specialty are provider PHI — log only
    // structural metadata (AGENTS.md line 6).
    info!(
        provider = %provider.name(),
        model = %settings.model,
        transcript_len = transcript.len(),
        "Generating peer discussion note"
    );

    let resolved_specialty = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(AppError::Cancelled),
        res = resolve_specialty_prompt_with_source(state, &config, PackDocType::PeerDiscussion) => res?,
    };
    let specialty_prompt_digest = super::freshness::specialty_prompt_digest(
        resolved_specialty
            .as_ref()
            .map(|r| (r.body.as_str(), r.source)),
        settings.custom_peer_discussion_prompt.as_deref(),
    );
    let specialty_prompt = resolved_specialty.map(|r| r.body);

    let prompt_config = PeerDiscussionPromptConfig {
        physician_name: physician_name.to_string(),
        specialty: specialty.to_string(),
        reason: reason.to_string(),
        custom_prompt: settings.custom_peer_discussion_prompt.clone(),
        specialty_prompt,
    };

    let system_prompt = peer_discussion::build_peer_discussion_prompt(&prompt_config);
    let user_prompt =
        peer_discussion::build_user_prompt(transcript, physician_name, specialty, reason, context);

    debug!(
        "generate_peer_discussion: provider='{}', recording='{}'",
        provider.name(),
        recording_id,
    );

    let request = build_completion_request(
        system_prompt,
        user_prompt,
        model_name.clone(),
        settings.temperature,
        None,
    );

    let (response, generation_elapsed) = stream_with_events(
        &provider,
        app,
        "peer_discussion",
        recording_id,
        request,
        cancel,
    )
    .await?;

    if cancel.is_cancelled() {
        return Err(AppError::Cancelled);
    }

    // Same plain-text safety net referral/letter get: the system prompt
    // demands plain text, but a model that ignores it must not leak markdown
    // into the stored note and exports.
    let discussion_text = document_generator::strip_markdown(&response.content);
    ensure_nonempty_output(&discussion_text, "peer discussion note")?;

    // Record the stats on the in-memory recording (the patch source), then
    // persist ONLY this document's column plus fresh metadata. A whole-row
    // update on the stale snapshot would revert concurrent column writes
    // (editor saves, another generator's output).
    medical_core::types::recording::record_completion_stat(
        &mut captured.metadata,
        "peer_discussion",
        provider.name(),
        &model_name,
        &response.usage,
        generation_elapsed,
    );
    let mut metadata_patch = vec![(
        "peer_discussion_context".to_string(),
        serde_json::json!({
            "physician_name": physician_name,
            "specialty": specialty,
            "reason": reason,
        }),
    )];
    metadata_patch.extend(fresh_stats_patch(&captured, "peer_discussion"));
    // F3: context + patient_context mirror with uniform null-clearing.
    metadata_patch.extend(context_metadata_patch(raw_context, patient_context));

    // ── Stage17 E2: CAS publish-or-create-draft ────────────────────
    // C5: freshness digests ride the bound payload for the in-transaction
    // provenance write. Peer mirrors the transcript (its true input), so
    // no SOAP source binding.
    let input_digest = super::freshness::peer_input_digest(
        &captured,
        context,
        physician_name,
        specialty,
        reason,
        &config,
        specialty_prompt_digest.as_deref(),
    );
    let output_digest = super::freshness::digest_str(discussion_text.trim());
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

    // C1/C2: coordinator-owned publish (rendezvous → shared admission →
    // CAS → retry-memory conversion); dropping this future never orphans
    // the output.
    retry_reservation.enter_publication();
    let cas_outcome = super::helpers::run_producer_publish(
        state,
        app,
        peer_start.clone(),
        discussion_text.clone(),
        bound_metadata_json.clone(),
        metadata_patch,
        Vec::new(), // metadata_remove
        retry_reservation,
    )
    .await;

    match cas_outcome {
        ProducerPublishOutcome::Applied { .. } => {
            Ok(super::GenerationOutcome::applied(discussion_text))
        }

        ProducerPublishOutcome::DraftRetained {
            draft_id,
            conflict_reason,
            ..
        } => Ok(super::GenerationOutcome::draft_retained(
            discussion_text,
            draft_id,
            conflict_reason,
        )),

        ProducerPublishOutcome::PreservationFailed {
            job_id,
            conflict_reason,
            ..
        } => Ok(super::GenerationOutcome::preservation_failed(
            discussion_text,
            job_id,
            conflict_reason,
        )),
    }
}

#[cfg(test)]
pub(crate) async fn generate_peer_discussion_inner_for_test(
    state: &AppState,
    recording_id: &str,
    inputs: &super::freshness::CurrentDocInputs,
) -> AppResult<String> {
    let folded = super::helpers::fold_structured_context(
        inputs.patient_context.as_ref(),
        inputs.context.as_deref(),
    );
    generate_peer_discussion_inner(
        state,
        None,
        recording_id,
        inputs.physician_name.as_deref().unwrap_or("Smith"),
        inputs.specialty.as_deref().unwrap_or("Cardiology"),
        inputs.reason.as_deref().unwrap_or("chest pain evaluation"),
        folded.as_deref(),
        inputs.patient_context.as_ref(),
        inputs.context.as_deref(),
        &CancellationToken::new(),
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
    async fn generate_peer_discussion_returns_endpoint_offline_when_ai_unreachable() {
        let mut config = AppConfig::default();
        config.ai_provider = "ollama".to_string();
        config.allow_public_endpoint = true; // Explicit opt-in for the reserved test destination.
        config.ollama_host = "192.0.2.1".to_string();
        config.ollama_port = 11434;
        config.ai_model = "llama3".to_string();

        let (state, recording_id) =
            build_test_state_with_recording(config, "Patient reports headache and fatigue.").await;

        let start = std::time::Instant::now();
        let result = generate_peer_discussion_inner(
            &state,
            None, // app — no AppHandle in tests
            &recording_id,
            "Smith",
            "Cardiology",
            "chest pain evaluation",
            None, // context
            None, // patient_context
            None, // raw_context
            &CancellationToken::new(),
        )
        .await;
        assert_endpoint_offline(result, "Ollama", start);
    }
}

#[cfg(test)]
mod stats_tests {
    use super::super::test_helpers::{MockCompletionProvider, build_test_state_with_provider};
    use super::*;
    use medical_core::types::settings::AppConfig;
    use std::sync::Arc;

    #[tokio::test]
    async fn generate_peer_discussion_records_generation_stats() {
        let mut config = AppConfig::default();
        config.ai_provider = "ollama".to_string();
        config.ollama_host = "localhost".to_string();
        config.ai_model = "llama3".to_string();

        let provider = Arc::new(MockCompletionProvider::new(
            "ollama",
            "Discussed the case with cardiology; agreed on outpatient workup.",
            48,
        ));
        let (state, recording_id) = build_test_state_with_provider(
            config,
            "Patient reports headache and fatigue.",
            provider,
        )
        .await;

        let text = generate_peer_discussion_inner(
            &state,
            None, // app — no AppHandle in tests
            &recording_id,
            "Smith",
            "Cardiology",
            "chest pain evaluation",
            None, // context
            None, // patient_context
            None, // raw_context
            &CancellationToken::new(),
        )
        .await
        .expect("peer discussion generation succeeds")
        .text;
        assert!(!text.is_empty());

        let uuid = uuid::Uuid::parse_str(&recording_id).expect("uuid");
        let conn = state.db.conn().expect("conn");
        let rec = medical_db::recordings::RecordingsRepo::get_by_id(&conn, &uuid)
            .expect("recording persisted");
        assert_eq!(
            rec.metadata["generation_stats"]["peer_discussion"]["completion_tokens"],
            serde_json::json!(48)
        );
        assert_eq!(
            rec.metadata["generation_stats"]["peer_discussion"]["model"],
            serde_json::json!("llama3")
        );
        assert!(rec.metadata["peer_discussion_context"].is_object());
    }

    /// Regression (generate-pipeline review 2026-09-04): peer discussion
    /// kept referral/letter's "plain text only" prompt but never ran their
    /// markdown-stripping safety net — a model that ignored the instruction
    /// leaked markdown into the stored note.
    #[tokio::test]
    async fn generate_peer_discussion_strips_markdown() {
        let mut config = AppConfig::default();
        config.ai_provider = "ollama".to_string();
        config.ollama_host = "localhost".to_string();
        config.ai_model = "llama3".to_string();

        let provider = Arc::new(MockCompletionProvider::new(
            "ollama",
            "## Discussion\n\n- **Agreed** on outpatient workup",
            48,
        ));
        let (state, recording_id) = build_test_state_with_provider(
            config,
            "Patient reports headache and fatigue.",
            provider,
        )
        .await;

        let text = generate_peer_discussion_inner(
            &state,
            None,
            &recording_id,
            "Smith",
            "Cardiology",
            "chest pain evaluation",
            None, // context
            None, // patient_context
            None, // raw_context
            &CancellationToken::new(),
        )
        .await
        .expect("peer discussion generation succeeds")
        .text;
        assert!(
            !text.contains("##"),
            "headings uppercased, not kept: {text}"
        );
        assert!(!text.contains("**"), "bold markers stripped: {text}");
        assert!(text.contains("Agreed"), "content survives: {text}");
    }
}
