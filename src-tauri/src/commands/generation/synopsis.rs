//! `generate_synopsis` Tauri command — produces a brief synopsis from a recording's SOAP note.

use medical_core::error::{AppError, AppResult};
use medical_db::content_identity::ContentField;
use medical_processing::document_generator;
use tokio_util::sync::CancellationToken;
use tracing::debug;

use crate::state::AppState;

use super::super::specialty::resolve_specialty_prompt;
use super::e2_publish::ProducerPublishOutcome;
use super::helpers::{
    acquire_generation_lock, build_completion_request, ensure_nonempty_output,
    ensure_prompt_within_cap, fresh_stats_patch, load_recording_and_settings, require_soap_note,
    run_generation_command, stream_with_events,
};

use medical_processing::specialty::DocType as PackDocType;

/// Generate a brief synopsis from a recording's SOAP note.
///
/// The synopsis is returned directly and stored in the recording's metadata
/// (the `Recording` struct does not have a dedicated `synopsis` field).
#[tauri::command]
pub async fn generate_synopsis(
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
    recording_id: String,
) -> AppResult<super::GenerationOutcome> {
    // One generation per recording at a time (see acquire_generation_lock).
    let (_generation_lock, cancel_token) = acquire_generation_lock(&state, &recording_id)?;

    // Same started/completed/failed lifecycle every other generator emits —
    // previously only the live "generating" stats events went out, so a
    // listener keying on the terminal statuses never saw one for synopsis.
    run_generation_command(
        &app,
        &recording_id,
        "synopsis",
        None,
        generate_synopsis_inner_cancellable(&state, Some(&app), &recording_id, &cancel_token),
    )
    .await
}

#[cfg(test)]
pub(crate) async fn generate_synopsis_inner(
    state: &AppState,
    app: Option<&tauri::AppHandle>,
    recording_id: &str,
) -> AppResult<super::GenerationOutcome> {
    generate_synopsis_inner_cancellable(state, app, recording_id, &CancellationToken::new()).await
}

pub(crate) async fn generate_synopsis_inner_cancellable(
    state: &AppState,
    app: Option<&tauri::AppHandle>,
    recording_id: &str,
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
    ensure_prompt_within_cap(settings.custom_synopsis_prompt.as_deref(), "synopsis")?;

    // Capture frozen dispatch FIRST and preflight that exact bound target.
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
            medical_core::preflight::CommandKind::GenerateSynopsis,
            &config,
            &dispatch,
        ) => res?,
    };
    let provider = dispatch.provider;

    // ── Stage17 E2: capture pre-inference identity snapshot ────────
    let model_name = settings.model.clone();
    let synopsis_start = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(AppError::Cancelled),
        res = super::e2_publish::capture_start_snapshot_async(
            &state.db,
            recording.id,
            ContentField::Synopsis,
            &[ContentField::SoapNote],
            &settings.ai_provider,
            &model_name,
            "synopsis",
        ) => res?,
    };

    // C1: prompts/stats read the COHERENT captured snapshot — never the
    // earlier load.
    let mut captured = synopsis_start.recording_snapshot.clone();

    let soap_note = require_soap_note(&synopsis_start.recording_snapshot)?;

    let specialty_body = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(AppError::Cancelled),
        res = resolve_specialty_prompt(state, &config, PackDocType::Synopsis) => res?,
    };

    let (system_prompt, user_prompt) = document_generator::build_synopsis_prompt(
        soap_note,
        settings.custom_synopsis_prompt.as_deref(),
        specialty_body.as_deref(),
        None,
    );

    debug!(
        "generate_synopsis: provider='{}', recording='{}'",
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

    let (response, generation_elapsed) =
        stream_with_events(&provider, app, "synopsis", recording_id, request, cancel).await?;

    if cancel.is_cancelled() {
        return Err(AppError::Cancelled);
    }

    // Same plain-text safety net referral/letter get — the stored synopsis
    // (metadata) and the UI render plain text.
    let synopsis_text = document_generator::strip_markdown(&response.content);
    ensure_nonempty_output(&synopsis_text, "synopsis")?;

    // Record the stats on the in-memory recording (the patch source), then
    // persist ONLY the fresh metadata — the synopsis text and this run's
    // stats. A whole-row update on the stale snapshot would revert
    // concurrent column writes (editor saves, another generator's output).
    medical_core::types::recording::record_completion_stat(
        &mut captured.metadata,
        "synopsis",
        provider.name(),
        &model_name,
        &response.usage,
        generation_elapsed,
    );
    let mut metadata_patch = vec![(
        "synopsis".to_string(),
        serde_json::Value::String(synopsis_text.clone()),
    )];
    metadata_patch.extend(fresh_stats_patch(&captured, "synopsis"));

    // ── Stage17 E2: CAS publish-or-create-draft ────────────────────
    // C5: freshness digests ride the bound payload for the in-transaction
    // provenance write. Synopsis's effective input is the SOAP note it
    // summarizes (captured coherently above).
    let soap_digest = super::freshness::text_digest(Some(soap_note)).unwrap_or_default();
    let output_digest = super::freshness::digest_str(synopsis_text.trim());
    let bound_metadata_json = serde_json::to_string(&serde_json::json!({
        "metadata_patch": serde_json::to_value(&metadata_patch).unwrap_or(serde_json::json!([])),
        "input_digest": soap_digest,
        "output_digest": output_digest,
        "source_digest": soap_digest,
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
        synopsis_start.clone(),
        synopsis_text.clone(),
        bound_metadata_json.clone(),
        metadata_patch,
        Vec::new(), // metadata_remove
        retry_reservation,
    )
    .await;

    match cas_outcome {
        ProducerPublishOutcome::Applied { .. } => {
            Ok(super::GenerationOutcome::applied(synopsis_text))
        }

        ProducerPublishOutcome::DraftRetained {
            draft_id,
            conflict_reason,
            ..
        } => Ok(super::GenerationOutcome::draft_retained(
            synopsis_text,
            draft_id,
            conflict_reason,
        )),

        ProducerPublishOutcome::PreservationFailed {
            job_id,
            conflict_reason,
            ..
        } => Ok(super::GenerationOutcome::preservation_failed(
            synopsis_text,
            job_id,
            conflict_reason,
        )),
    }
}

#[cfg(test)]
mod preflight_tests {
    use super::super::test_helpers::{assert_endpoint_offline, build_test_state_with_recording};
    use super::*;
    use medical_core::types::settings::AppConfig;

    #[tokio::test]
    async fn generate_synopsis_returns_endpoint_offline_when_ai_unreachable() {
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
        let result = generate_synopsis_inner(&state, None, &recording_id).await;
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
    async fn generate_synopsis_records_generation_stats() {
        let mut config = AppConfig::default();
        config.ai_provider = "ollama".to_string();
        config.ollama_host = "localhost".to_string();
        config.ai_model = "llama3".to_string();

        let provider = Arc::new(MockCompletionProvider::new(
            "ollama",
            "Brief synopsis: tension headache, plan follow-up.",
            32,
        ));
        let (state, recording_id) = build_test_state_with_provider(
            config,
            "Patient reports headache and fatigue.",
            provider,
        )
        .await;

        // Synopsis generation reads recording.soap_note.
        {
            let uuid = uuid::Uuid::parse_str(&recording_id).expect("uuid");
            let conn = state.db.conn().expect("conn");
            let mut rec =
                medical_db::recordings::RecordingsRepo::get_by_id(&conn, &uuid).expect("recording");
            rec.soap_note = Some("S: Headache.\nA: Tension headache.\nP: Follow up.".to_string());
            medical_db::recordings::RecordingsRepo::update(&conn, &rec).expect("update");
        }

        let synopsis = generate_synopsis_inner(&state, None, &recording_id)
            .await
            .expect("synopsis generation succeeds")
            .text;
        assert!(!synopsis.is_empty());

        let uuid = uuid::Uuid::parse_str(&recording_id).expect("uuid");
        let conn = state.db.conn().expect("conn");
        let rec = medical_db::recordings::RecordingsRepo::get_by_id(&conn, &uuid)
            .expect("recording persisted");
        assert_eq!(
            rec.metadata["generation_stats"]["synopsis"]["completion_tokens"],
            serde_json::json!(32)
        );
        assert_eq!(
            rec.metadata["generation_stats"]["synopsis"]["model"],
            serde_json::json!("llama3")
        );
        // The synopsis text itself stays where it always was.
        assert!(rec.metadata["synopsis"].is_string());
    }

    /// Regression (generate-pipeline review 2026-09-04): the synopsis never
    /// ran the markdown-stripping safety net referral/letter get, so a model
    /// that emitted markdown leaked it into the stored metadata.
    #[tokio::test]
    async fn generate_synopsis_strips_markdown() {
        let mut config = AppConfig::default();
        config.ai_provider = "ollama".to_string();
        config.ollama_host = "localhost".to_string();
        config.ai_model = "llama3".to_string();

        let provider = Arc::new(MockCompletionProvider::new(
            "ollama",
            "## Synopsis\n\n- **Tension headache**, plan follow-up",
            32,
        ));
        let (state, recording_id) = build_test_state_with_provider(
            config,
            "Patient reports headache and fatigue.",
            provider,
        )
        .await;

        // Synopsis generation reads recording.soap_note.
        {
            let uuid = uuid::Uuid::parse_str(&recording_id).expect("uuid");
            let conn = state.db.conn().expect("conn");
            let mut rec =
                medical_db::recordings::RecordingsRepo::get_by_id(&conn, &uuid).expect("recording");
            rec.soap_note = Some("S: Headache.\nA: Tension headache.\nP: Follow up.".to_string());
            medical_db::recordings::RecordingsRepo::update(&conn, &rec).expect("update");
        }

        let synopsis = generate_synopsis_inner(&state, None, &recording_id)
            .await
            .expect("synopsis generation succeeds")
            .text;
        assert!(
            !synopsis.contains("##"),
            "headings uppercased, not kept: {synopsis}"
        );
        assert!(
            !synopsis.contains("**"),
            "bold markers stripped: {synopsis}"
        );
        assert!(
            synopsis.contains("Tension headache"),
            "content survives: {synopsis}"
        );
    }
}
