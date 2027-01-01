//! `generate_referral` Tauri command — turns a recording's SOAP note into a referral.

use medical_core::error::{AppError, AppResult};
use medical_core::types::PatientContext;
use medical_db::content_identity::ContentField;
use medical_processing::document_generator;
use tokio_util::sync::CancellationToken;

use crate::state::AppState;

use super::super::specialty::resolve_specialty_prompt_with_source;
use super::e2_publish::ProducerPublishOutcome;
use super::helpers::{
    acquire_generation_lock, context_metadata_patch, ensure_prompt_within_cap,
    fold_structured_context, fresh_stats_patch, generate_from_soap, load_recording_and_settings,
    run_generation_command, validate_patient_context,
};

use medical_processing::specialty::DocType as PackDocType;

/// Generate a referral letter from a recording's SOAP note.
///
/// Emits `generation-progress` events with `type: "referral"`.
///
/// F2: structured patient context arrives as `patient_context` and is
/// folded into the prompt context HERE (Rust), not by the caller — the
/// fold is shared with the freshness digest, so it can never drift.
#[tauri::command]
pub async fn generate_referral(
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
    recording_id: String,
    recipient_type: Option<String>,
    urgency: Option<String>,
    context: Option<String>,
    patient_context: Option<PatientContext>,
) -> AppResult<super::GenerationOutcome> {
    // One generation per recording at a time (see acquire_generation_lock).
    let (_generation_lock, cancel_token) = acquire_generation_lock(&state, &recording_id)?;

    if let Some(ref pc) = patient_context {
        validate_patient_context(pc)?;
    }

    // F2 Rust fold: structured lists + freeform notes/OCR, one string.
    let folded = fold_structured_context(patient_context.as_ref(), context.as_deref());

    let inner = generate_referral_inner(
        &state,
        Some(&app),
        &recording_id,
        recipient_type.as_deref(),
        urgency.as_deref(),
        context.as_deref(),
        patient_context.as_ref(),
        folded.clone(),
        &cancel_token,
    );
    run_generation_command(&app, &recording_id, "referral", folded.as_deref(), inner).await
}

/// Inner body of [`generate_referral`], callable without an `AppHandle`
/// (tests pass `None` — progress events are skipped; everything else,
/// including the provenance write, runs identically).
#[allow(clippy::too_many_arguments)]
pub(crate) async fn generate_referral_inner(
    state: &AppState,
    app: Option<&tauri::AppHandle>,
    recording_id: &str,
    recipient_type: Option<&str>,
    urgency: Option<&str>,
    raw_context: Option<&str>,
    patient_context: Option<&PatientContext>,
    folded: Option<String>,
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
    ensure_prompt_within_cap(settings.custom_referral_prompt.as_deref(), "referral")?;
    let resolved_specialty = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(AppError::Cancelled),
        res = resolve_specialty_prompt_with_source(state, &config, PackDocType::Referral) => res?,
    };
    let specialty_prompt_digest = super::freshness::specialty_prompt_digest(
        resolved_specialty
            .as_ref()
            .map(|r| (r.body.as_str(), r.source)),
        settings.custom_referral_prompt.as_deref(),
    );
    let specialty_body = resolved_specialty.map(|r| r.body);

    // ── Stage17 E2: capture pre-inference identity snapshot ────────
    // Referral generation only reads `soap_note` (never `transcript`).
    let referral_start = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(AppError::Cancelled),
        res = super::e2_publish::capture_start_snapshot_async(
            &state.db,
            recording.id,
            ContentField::Referral,
            &[ContentField::SoapNote],
            &settings.ai_provider,
            &settings.model,
            "referral",
        ) => res?,
    };

    // C1: prompts/stats read the COHERENT captured snapshot — never the
    // earlier load (a clinician edit between load and capture must not
    // feed stale text to inference).
    let mut captured = referral_start.recording_snapshot.clone();

    let recipient = recipient_type.unwrap_or("Specialist").to_string();
    let urg = urgency.unwrap_or("routine").to_string();
    let ctx2 = folded.clone();
    let text = generate_from_soap(
        state,
        app,
        &mut captured,
        &settings,
        &config,
        medical_core::preflight::CommandKind::GenerateReferral,
        "referral letter",
        "referral",
        cancel,
        move |soap_note, settings| {
            document_generator::build_referral_prompt(
                soap_note,
                &recipient,
                &urg,
                settings.custom_referral_prompt.as_deref(),
                specialty_body.as_deref(),
                ctx2.as_deref(),
            )
        },
        |rec, text| {
            rec.referral = Some(text);
        },
    )
    .await?;

    if cancel.is_cancelled() {
        return Err(AppError::Cancelled);
    }

    // ── Stage17 E2: CAS publish-or-create-draft ────────────────────
    let mut metadata_patch = fresh_stats_patch(&captured, "referral");
    metadata_patch.extend(context_metadata_patch(raw_context, patient_context));
    // C5: the bound payload carries the freshness digests so the
    // in-transaction provenance row is written atomically on Applied (and
    // on a later explicit draft apply). The SOAP source digest describes
    // the CAPTURED soap note — the exact text the model consumed.
    let source_digest = super::freshness::text_digest(captured.soap_note.as_deref());
    let input_digest = super::freshness::referral_input_digest(
        folded.as_deref(),
        recipient_type,
        urgency,
        &config,
        specialty_prompt_digest.as_deref(),
    );
    let output_digest = super::freshness::digest_str(text.trim());
    let bound_metadata_json = serde_json::to_string(&serde_json::json!({
        "metadata_patch": serde_json::to_value(&metadata_patch).unwrap_or(serde_json::json!([])),
        "input_digest": input_digest,
        "output_digest": output_digest,
        "source_digest": source_digest,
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
        referral_start.clone(),
        text.clone(),
        bound_metadata_json.clone(),
        metadata_patch,
        Vec::new(), // metadata_remove
        retry_reservation,
    )
    .await;

    match cas_outcome {
        ProducerPublishOutcome::Applied { .. } => Ok(super::GenerationOutcome::applied(text)),

        ProducerPublishOutcome::DraftRetained {
            draft_id,
            conflict_reason,
            ..
        } => Ok(super::GenerationOutcome::draft_retained(
            text,
            draft_id,
            conflict_reason,
        )),

        ProducerPublishOutcome::PreservationFailed {
            job_id,
            conflict_reason,
            ..
        } => {
            // The coordinator-owned task already stored the draft in
            // bounded retry memory (result surfaced, never ignored).
            Ok(super::GenerationOutcome::preservation_failed(
                text,
                job_id,
                conflict_reason,
            ))
        }
    }
}

#[cfg(test)]
pub(crate) async fn generate_referral_inner_for_test(
    state: &AppState,
    recording_id: &str,
    inputs: &super::freshness::CurrentDocInputs,
) -> AppResult<String> {
    let folded = super::helpers::fold_structured_context(
        inputs.patient_context.as_ref(),
        inputs.context.as_deref(),
    );
    generate_referral_inner(
        state,
        None,
        recording_id,
        inputs.recipient_type.as_deref(),
        inputs.urgency.as_deref(),
        inputs.context.as_deref(),
        inputs.patient_context.as_ref(),
        folded,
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
    async fn generate_referral_returns_endpoint_offline_when_ai_unreachable() {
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
        let result = generate_referral_inner(
            &state,
            None, // app — no AppHandle in tests
            &recording_id,
            None,
            None,
            None,
            None,
            None,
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
    async fn generate_referral_records_stats_and_provenance() {
        let mut config = AppConfig::default();
        config.ai_provider = "ollama".to_string();
        // Loopback → preflight probe is skipped; the mock serves completions.
        config.ollama_host = "localhost".to_string();
        config.ai_model = "llama3".to_string();

        let provider = Arc::new(MockCompletionProvider::new(
            "ollama",
            "Dear Cardiology, please assess this patient for chest pain.",
            64,
        ));
        let (state, recording_id) = build_test_state_with_provider(
            config,
            "Patient reports headache and fatigue.",
            provider,
        )
        .await;

        // generate_from_soap requires an existing SOAP note.
        {
            let uuid = uuid::Uuid::parse_str(&recording_id).expect("uuid");
            let conn = state.db.conn().expect("conn");
            let mut rec =
                medical_db::recordings::RecordingsRepo::get_by_id(&conn, &uuid).expect("recording");
            rec.soap_note = Some("S: Chest pain.\nA: Angina.\nP: Cardiology referral.".to_string());
            medical_db::recordings::RecordingsRepo::update(&conn, &rec).expect("update");
        }

        let pc = PatientContext {
            patient_name: None,
            prior_soap_notes: vec![],
            medications: vec!["Synthetic medication".into()],
            allergies: vec![],
            conditions: vec![],
        };
        let text = generate_referral_inner(
            &state,
            None,
            &recording_id,
            None,
            None,
            Some("Synthetic note"),
            Some(&pc),
            fold_structured_context(Some(&pc), Some("Synthetic note")),
            &CancellationToken::new(),
        )
        .await
        .expect("referral generation succeeds")
        .text;
        assert!(!text.is_empty());

        // Provenance row written with the folded-context input digest.
        let uuid = uuid::Uuid::parse_str(&recording_id).expect("uuid");
        let conn = state.db.conn().expect("conn");
        let prov = medical_db::generation_provenance::GenerationProvenanceRepo::get(
            &conn, uuid, "referral",
        )
        .expect("provenance read")
        .expect("provenance row exists");
        assert_eq!(
            prov.output_digest,
            super::super::freshness::text_digest(Some(&text)).expect("non-empty output")
        );
        assert!(
            prov.source_digest.is_some(),
            "referral binds its SOAP source"
        );
    }
}
