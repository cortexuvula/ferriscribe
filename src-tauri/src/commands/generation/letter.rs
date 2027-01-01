//! `generate_letter` Tauri command — turns a recording's SOAP note into a patient letter.

use medical_core::error::{AppError, AppResult};
use medical_core::types::PatientContext;
use medical_db::content_identity::ContentField;
use medical_db::{DbError, LetterAudiencesRepo};
use medical_processing::document_generator::{self, LetterAudienceContext};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::state::AppState;

use super::super::specialty::resolve_specialty_prompt_with_source;
use super::e2_publish::ProducerPublishOutcome;
use super::helpers::{
    acquire_generation_lock, context_metadata_patch, ensure_audience_prompt_within_cap,
    ensure_prompt_within_cap, fold_structured_context, fresh_stats_patch, generate_from_soap,
    load_recording_and_settings, normalize_letter_type, run_generation_command,
    validate_patient_context,
};

use medical_processing::specialty::DocType as PackDocType;

/// Generate a patient letter from a recording's SOAP note.
///
/// Emits `generation-progress` events with `type: "letter"`.
///
/// F2: structured patient context arrives as `patient_context` and is
/// folded into the prompt context HERE (Rust), not by the caller — the
/// fold is shared with the freshness digest, so it can never drift.
#[tauri::command]
pub async fn generate_letter(
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
    recording_id: String,
    letter_type: Option<String>,
    audience_id: Option<Uuid>,
    context: Option<String>,
    patient_context: Option<PatientContext>,
) -> AppResult<super::GenerationOutcome> {
    // One generation per recording at a time (see acquire_generation_lock).
    let (_generation_lock, cancel_token) = acquire_generation_lock(&state, &recording_id)?;

    if let Some(ref pc) = patient_context {
        validate_patient_context(pc)?;
    }

    let normalized_letter_type = normalize_letter_type(letter_type.as_deref())?;
    // F2 Rust fold: structured lists + freeform notes/OCR, one string.
    let folded = fold_structured_context(patient_context.as_ref(), context.as_deref());

    let inner = generate_letter_inner(
        &state,
        Some(&app),
        &recording_id,
        normalized_letter_type.as_deref(),
        audience_id,
        context.as_deref(),
        patient_context.as_ref(),
        folded.clone(),
        &cancel_token,
    );
    run_generation_command(&app, &recording_id, "letter", folded.as_deref(), inner).await
}

/// Inner body of [`generate_letter`], callable without an `AppHandle`
/// (tests pass `None` — progress events are skipped; everything else,
/// including the provenance write, runs identically).
#[allow(clippy::too_many_arguments)]
pub(crate) async fn generate_letter_inner(
    state: &AppState,
    app: Option<&tauri::AppHandle>,
    recording_id: &str,
    letter_type: Option<&str>,
    audience_id: Option<Uuid>,
    raw_context: Option<&str>,
    patient_context: Option<&PatientContext>,
    folded: Option<String>,
    cancel: &CancellationToken,
) -> AppResult<super::GenerationOutcome> {
    if cancel.is_cancelled() {
        return Err(AppError::Cancelled);
    }

    // Normalize & validate `letter_type` even for internal/test callers.
    let normalized_letter_type = normalize_letter_type(letter_type)?;
    let ltype = normalized_letter_type
        .clone()
        .unwrap_or_else(|| "follow-up".to_string());

    // C2: reserve a bounded retry-capacity slot BEFORE any inference. A
    // full pool refuses the new producer start cleanly here — never an
    // eviction of an unpersisted draft later.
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

    // When an audience is explicitly selected, `build_letter_prompt` ignores
    // both `custom_letter_prompt` and `specialty_body` — skip validating the
    // unused custom prompt and skip the disk specialty lookup.
    let resolved_specialty = if audience_id.is_none() {
        ensure_prompt_within_cap(settings.custom_letter_prompt.as_deref(), "letter")?;
        tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(AppError::Cancelled),
            res = resolve_specialty_prompt_with_source(state, &config, PackDocType::Letter) => res?,
        }
    } else {
        None
    };
    let specialty_prompt_digest = super::freshness::specialty_prompt_digest(
        resolved_specialty
            .as_ref()
            .map(|r| (r.body.as_str(), r.source)),
        settings.custom_letter_prompt.as_deref(),
    );
    let specialty_body = resolved_specialty.map(|r| r.body);

    // ── Stage17 E2: capture pre-inference identity snapshot ────────
    // Letter generation only reads `soap_note` (never `transcript`), so only
    // bind `SoapNote` as its input dependency.
    let letter_start = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(AppError::Cancelled),
        res = super::e2_publish::capture_start_snapshot_async(
            &state.db,
            recording.id,
            ContentField::Letter,
            &[ContentField::SoapNote],
            &settings.ai_provider,
            &settings.model,
            "letter",
        ) => res?,
    };

    // C1: prompts/stats read the COHERENT captured snapshot — never the
    // earlier load.
    let mut captured = letter_start.recording_snapshot.clone();

    // Audience lookup on a blocking worker — rusqlite never runs on the
    // async runtime (the invariant every other generation DB access
    // follows; this one predates the helper layer).
    let audience_context: Option<LetterAudienceContext> = match audience_id {
        Some(id) => {
            let db = std::sync::Arc::clone(&state.db);
            let audience = tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err(AppError::Cancelled),
                res = tokio::task::spawn_blocking(move || -> AppResult<_> {
                    let conn = db.conn()?;
                    LetterAudiencesRepo::get_by_id(&conn, &id).map_err(|e| match e {
                        DbError::NotFound(_) => AppError::InvalidInput(
                            "Selected letter audience no longer exists. Choose another audience or Default."
                                .to_string(),
                        ),
                        other => AppError::from(other),
                    })
                }) => res.map_err(crate::commands::join_err)??,
            };
            // Enforce generation-time cap on audience prompts (covers rows
            // that arrived via sync or direct DB writes).
            ensure_audience_prompt_within_cap(Some(&audience.system_prompt), "system prompt")?;
            ensure_audience_prompt_within_cap(audience.user_template.as_deref(), "user template")?;
            Some(LetterAudienceContext {
                name: audience.name,
                system_prompt: audience.system_prompt,
                user_template: audience.user_template,
            })
        }
        None => None,
    };

    // Retain the resolved audience fields for the post-inference freshness
    // digest so `letter_input_digest` hashes the exact prompt sent to the LLM.
    let audience_for_digest = audience_context.as_ref().map(|a| {
        (
            a.name.clone(),
            a.system_prompt.clone(),
            a.user_template.clone(),
        )
    });

    let lt = ltype;
    let aud = audience_context;
    let ctx2 = folded.clone();
    let text = generate_from_soap(
        state,
        app,
        &mut captured,
        &settings,
        &config,
        medical_core::preflight::CommandKind::GenerateLetter,
        "letter",
        "letter",
        cancel,
        move |soap_note, settings| {
            document_generator::build_letter_prompt(
                soap_note,
                &lt,
                aud.as_ref(),
                settings.custom_letter_prompt.as_deref(),
                specialty_body.as_deref(),
                ctx2.as_deref(),
            )
        },
        |rec, text| {
            rec.letter = Some(text);
        },
    )
    .await?;

    if cancel.is_cancelled() {
        return Err(AppError::Cancelled);
    }

    // ── Stage17 E2: CAS publish-or-create-draft ────────────────────
    let mut metadata_patch = fresh_stats_patch(&captured, "letter");
    metadata_patch.extend(context_metadata_patch(raw_context, patient_context));
    // C5: freshness digests ride the bound payload for the in-transaction
    // provenance write (Applied and later explicit draft apply).
    let source_digest = super::freshness::text_digest(captured.soap_note.as_deref());
    let audience_digest = match (audience_id, audience_for_digest.as_ref()) {
        (Some(id), Some((name, system_prompt, user_template))) => {
            super::freshness::LetterAudienceDigestInput::Resolved {
                id,
                name,
                system_prompt,
                user_template: user_template.as_deref(),
            }
        }
        (Some(id), None) => super::freshness::LetterAudienceDigestInput::Missing { id },
        (None, _) => super::freshness::LetterAudienceDigestInput::None,
    };
    let input_digest = super::freshness::letter_input_digest(
        folded.as_deref(),
        normalized_letter_type.as_deref(),
        &audience_digest,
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
    // CAS → retry-memory conversion); promote reservation to active
    // publication BEFORE spawning so the exit barrier holds until settled.
    retry_reservation.enter_publication();
    let cas_outcome = super::helpers::run_producer_publish(
        state,
        app,
        letter_start.clone(),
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
        } => Ok(super::GenerationOutcome::preservation_failed(
            text,
            job_id,
            conflict_reason,
        )),
    }
}

#[cfg(test)]
pub(crate) async fn generate_letter_inner_for_test(
    state: &AppState,
    recording_id: &str,
    inputs: &super::freshness::CurrentDocInputs,
) -> AppResult<String> {
    let folded = super::helpers::fold_structured_context(
        inputs.patient_context.as_ref(),
        inputs.context.as_deref(),
    );
    generate_letter_inner(
        state,
        None,
        recording_id,
        inputs.letter_type.as_deref(),
        inputs.audience_id,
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
    use super::super::test_helpers::{
        MockCompletionProvider, assert_endpoint_offline, build_test_state_with_provider,
        build_test_state_with_recording,
    };
    use super::*;
    use medical_core::types::settings::AppConfig;
    use std::sync::Arc;

    fn base_config() -> AppConfig {
        let mut config = AppConfig::default();
        config.ai_provider = "ollama".to_string();
        config.ollama_host = "localhost".to_string();
        config.ai_model = "llama3".to_string();
        config
    }

    fn seed_soap_note(state: &AppState, recording_id: &str) {
        let uuid = Uuid::parse_str(recording_id).expect("uuid");
        let conn = state.db.conn().expect("conn");
        let mut rec =
            medical_db::recordings::RecordingsRepo::get_by_id(&conn, &uuid).expect("recording");
        rec.soap_note = Some("S: Headache.\nA: Tension headache.\nP: Follow up.".to_string());
        medical_db::recordings::RecordingsRepo::update(&conn, &rec).expect("update");
    }

    #[tokio::test]
    async fn generate_letter_returns_endpoint_offline_when_ai_unreachable() {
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
        let result = generate_letter_inner(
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

    #[tokio::test]
    async fn generate_letter_maps_missing_audience_to_invalid_input() {
        let provider = Arc::new(MockCompletionProvider::new("ollama", "Dear patient,", 32));
        let (state, recording_id) =
            build_test_state_with_provider(base_config(), "transcript", provider).await;
        seed_soap_note(&state, &recording_id);

        let err = generate_letter_inner(
            &state,
            None,
            &recording_id,
            None,
            Some(Uuid::new_v4()),
            None,
            None,
            None,
            &CancellationToken::new(),
        )
        .await
        .expect_err("missing audience must return InvalidInput");
        assert!(
            matches!(err, AppError::InvalidInput(_)),
            "expected InvalidInput, got: {err:?}"
        );
    }

    #[tokio::test]
    async fn generate_letter_skips_oversized_custom_prompt_when_audience_selected() {
        let mut config = base_config();
        // Oversized custom_letter_prompt would fail if checked, but must be
        // ignored when an audience is selected.
        config.custom_letter_prompt = Some("x".repeat(super::super::MAX_CONTEXT_CHARS + 10));
        let provider = Arc::new(MockCompletionProvider::new(
            "ollama",
            "Dear patient, follow up.",
            32,
        ));
        let (state, recording_id) =
            build_test_state_with_provider(config, "transcript", provider).await;
        seed_soap_note(&state, &recording_id);

        let builtin_patient = Uuid::parse_str("00000000-0000-0000-0000-000000000001").unwrap();
        let outcome = generate_letter_inner(
            &state,
            None,
            &recording_id,
            Some("   "),
            Some(builtin_patient),
            None,
            None,
            None,
            &CancellationToken::new(),
        )
        .await
        .expect("audience letter ignores oversized custom_letter_prompt");
        assert!(outcome.is_applied());
    }

    #[tokio::test]
    async fn generate_letter_rejects_oversized_letter_type() {
        let provider = Arc::new(MockCompletionProvider::new("ollama", "Dear patient,", 32));
        let (state, recording_id) =
            build_test_state_with_provider(base_config(), "transcript", provider).await;
        seed_soap_note(&state, &recording_id);

        let too_long = "a".repeat(super::super::MAX_LETTER_TYPE_CHARS + 1);
        let err = generate_letter_inner(
            &state,
            None,
            &recording_id,
            Some(&too_long),
            None,
            None,
            None,
            None,
            &CancellationToken::new(),
        )
        .await
        .expect_err("oversized letter_type must be rejected");
        assert!(matches!(err, AppError::InvalidInput(_)));
    }

    #[tokio::test]
    async fn generate_letter_pre_inference_reservation_does_not_block_quit() {
        use async_trait::async_trait;
        use futures_util::Stream;
        use medical_core::types::{
            CompletionRequest, CompletionResponse, ModelInfo, StreamChunk, ToolCompletionResponse,
            ToolDef, UsageInfo,
        };
        use tokio::sync::Notify;

        struct GateStreamProvider {
            started: Arc<Notify>,
            release: Arc<Notify>,
        }

        #[async_trait]
        impl medical_core::traits::AiProvider for GateStreamProvider {
            fn name(&self) -> &str {
                "ollama"
            }
            async fn available_models(&self) -> AppResult<Vec<ModelInfo>> {
                Ok(vec![])
            }
            async fn complete(&self, _req: CompletionRequest) -> AppResult<CompletionResponse> {
                unreachable!()
            }
            async fn complete_stream(
                &self,
                _req: CompletionRequest,
            ) -> AppResult<Box<dyn Stream<Item = AppResult<StreamChunk>> + Send + Unpin>>
            {
                let started = Arc::clone(&self.started);
                let release = Arc::clone(&self.release);
                let stream = async_stream::stream! {
                    started.notify_one();
                    release.notified().await;
                    yield Ok(StreamChunk::Delta {
                        text: "Dear patient, follow up in 2 weeks.".into(),
                    });
                    yield Ok(StreamChunk::Usage(UsageInfo {
                        prompt_tokens: 10,
                        completion_tokens: 8,
                        total_tokens: 18,
                        decode_tokens_per_second: None,
                    }));
                    yield Ok(StreamChunk::Done);
                };
                Ok(Box::new(Box::pin(stream)))
            }
            async fn complete_with_tools(
                &self,
                _req: CompletionRequest,
                _tools: Vec<ToolDef>,
            ) -> AppResult<ToolCompletionResponse> {
                unreachable!()
            }
        }

        let started = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let provider = Arc::new(GateStreamProvider {
            started: Arc::clone(&started),
            release: Arc::clone(&release),
        });
        let (state, recording_id) =
            build_test_state_with_provider(base_config(), "transcript", provider).await;
        seed_soap_note(&state, &recording_id);

        let state = Arc::new(state);
        let state_task = Arc::clone(&state);
        let rid_task = recording_id.clone();
        let handle = tokio::spawn(async move {
            generate_letter_inner(
                &state_task,
                None,
                &rid_task,
                None,
                None,
                None,
                None,
                None,
                &CancellationToken::new(),
            )
            .await
        });

        // Wait until LLM inference is actually in flight.
        started.notified().await;

        // While in pre-inference, coordinated quit MUST see 0 blocking active
        // publishes / retry drafts (never falsely refuse with RetryDraftsUnpersisted).
        assert_eq!(
            state.edit_coordinator.persist_all_retry_drafts().await,
            0,
            "pre-inference letter generation must not block coordinated quit"
        );

        // Release inference and confirm clean completion.
        release.notify_one();
        let outcome = handle
            .await
            .expect("join")
            .expect("letter generation succeeds");
        assert!(outcome.is_applied());
    }
}
