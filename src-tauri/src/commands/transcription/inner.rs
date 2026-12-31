//! `transcribe_recording_inner` — the cancel-aware body of [`super::transcribe_recording`],
//! plus the speaker-attributed transcript formatter it relies on.

use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use tauri::Emitter;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use medical_core::error::{AppError, AppResult};
use medical_core::types::recording::ProcessingStatus;
use medical_core::types::stt::{
    AudioData, PrecomputedDiarization, PrecomputedSpeakerTurn, SttConfig, Transcript,
    TranscriptSegment,
};
use medical_db::audio_artifacts::{AudioArtifactsRepo, AudioLifecycle, EvidenceCategory};
use medical_db::content_identity::ContentField;
use medical_db::ownership::{ArtifactAccess, ArtifactGuardError, try_acquire_artifact_guard};
use medical_db::recordings::RecordingsRepo;
use medical_db::vocabulary::VocabularyRepo;
use medical_processing::vocabulary_corrector;

use crate::commands::generation::e2_publish::{
    ProducerPublishOutcome, ProducerStartSnapshot, capture_start_snapshot, publish_or_create_draft,
};
use crate::commands::providers::{Dispatch, capture_dispatch, language_guard};
use crate::commands::resolve_recordings_dir;
use crate::commands::unwrap_app_error_message;
use crate::state::AppState;

use super::helpers::{
    emit_transcription_stage, emit_transcription_stage_only, filter_cross_segment_repetitions,
    filter_segment_repetitions, format_transcript_with_speakers, is_cohere_transcript,
    is_repeated_phrase_hallucination, load_wav_to_audio_data_checked, mark_recording_failed,
    mark_recording_failed_db_only,
};

/// Outcome of the transcription persist step.
#[derive(Debug, Clone)]
#[allow(dead_code)]
pub enum TranscriptionOutcomeKind {
    /// Auto-apply succeeded.
    Applied,
    /// Conflict detected — draft saved in encrypted DB.
    DraftRetained,
    /// DB error during draft preservation — stored in retry memory.
    PreservationFailed,
}

/// Returned by [`transcribe_recording_inner`], carrying the text and the
/// persist outcome so the caller (pipeline) can decide whether to proceed
/// to Stage 2.
#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct TranscribeResult {
    pub text: String,
    pub outcome_kind: TranscriptionOutcomeKind,
    /// The retained conflict draft (DraftRetained).
    pub draft_id: Option<Uuid>,
    /// The unpersisted job held in retry memory (PreservationFailed).
    pub job_id: Option<Uuid>,
    /// Why the output was not applied (DraftRetained/PreservationFailed).
    pub conflict_reason: Option<String>,
}

/// Everything that must hold before a recording is marked Processing for
/// transcription: the engine that will transcribe can handle the language,
/// and the endpoint is reachable. Both run before any status write, so a
/// refusal leaves the recording exactly as it was.
pub(crate) async fn transcription_preflight(
    state: &AppState,
    dispatch: &mut Dispatch,
    config: &medical_core::types::settings::AppConfig,
    language: Option<&str>,
) -> AppResult<()> {
    language_guard(dispatch, config, language).await?;
    crate::commands::providers::preflight_for_command(
        state,
        medical_core::preflight::CommandKind::Transcribe,
        config,
    )
    .await
}

/// Inner implementation of [`super::transcribe_recording`] that accepts an
/// optional cancel token. The token is forwarded into the STT provider's
/// `transcribe` call so providers that support in-flight cancellation
/// (e.g. the remote HTTP provider) can abort immediately; in addition we keep
/// the checkpoint-based bail-outs at stage boundaries (before the STT call and
/// before vocabulary correction) so callers without a real in-flight hook
/// still cancel promptly between stages.
pub async fn transcribe_recording_inner(
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
    recording_id: String,
    language: Option<String>,
    diarize: Option<bool>,
    cancel: Option<CancellationToken>,
) -> AppResult<TranscribeResult> {
    tracing::info!(
        language = language.as_deref().unwrap_or("auto"),
        diarize = diarize.unwrap_or(false),
        "Transcription requested"
    );

    // --- emit: loading ---
    emit_transcription_stage(&app, &recording_id, "loading");

    // Parse the recording ID.
    let uuid = Uuid::parse_str(&recording_id)
        .map_err(|e| AppError::Other(format!("invalid recording id: {e}")))?;

    // Per-recording mutual exclusion & cancellation: `process_recording`
    // acquires the `pipeline_cancels` slot itself and passes `Some(token)`.
    // Standalone `transcribe_recording` passes `None`, so we register a slot
    // here — rejecting concurrent transcription/pipeline runs on the same
    // recording and allowing `cancel_pipeline` and coordinated Quit to cancel
    // standalone transcriptions cleanly.
    let (cancel_token, _standalone_cancel_guard) = match cancel {
        Some(token) => (token, None),
        None => {
            let (token, guard) = crate::commands::pipeline::acquire_pipeline_cancel_slot(
                &state.pipeline_cancels,
                &recording_id,
            )?;
            (token, Some(guard))
        }
    };

    // Step 1: Load AppConfig (needed for pre-flight; no recording mutation yet).
    let app_config = crate::commands::load_app_config(&state.db, "preflight").await?;

    // Step 2: Pre-flight — refuse a language the engine that will ACTUALLY
    // upload cannot transcribe, then probe the STT endpoint, all before
    // mutating the recording's status. For local whisper users stt_remote_host
    // is empty so the probe is a no-op. Placed BEFORE the Processing write so
    // a failure leaves the recording in its original (Pending) state instead
    // of stuck in Processing forever.
    //
    // The providers are captured here, checked, and used for the upload
    // itself: a settings save or a provider rebuild in between changes what
    // LATER recordings use, never this one.
    let mut dispatch = capture_dispatch(&state).await;
    transcription_preflight(&state, &mut dispatch, &app_config, language.as_deref()).await?;

    // C2 / P1-27 / #9.4: atomically reserve a bounded retry-capacity slot in
    // pre-inference mode BEFORE setting the recording to `Processing`. A full
    // pool refuses the new transcription cleanly without stranding the DB row,
    // and atomic pre-inference mode prevents any transient spike in
    // `outstanding_publish_reservations()` during concurrent Quit/Close/Restart.
    let retry_reservation = state
        .edit_coordinator
        .reserve_retry_capacity_with_mode(true)
        .map_err(AppError::Other)?;

    // Step 3: Load the recording and mark as Processing — on a blocking thread.
    // Pre-flight passed, so it is now safe to advance the recording's status.
    //
    // Stage14 E1a: NARROW status mutation, not the whole-row
    // `RecordingsRepo::update` this used to be. That whole-row write
    // carried a stale snapshot and could revert a clinician's concurrent
    // text edit column-by-column; `set_processing_status` writes ONLY the
    // status column (+ LWW-rider `updated_at`) and stamps the
    // processing_status revision strictly in the SAME transaction. Status
    // is not content: no text identity advances here.
    let db = Arc::clone(&state.db);
    let mut recording = tokio::task::spawn_blocking(move || {
        let conn = db.conn()?;
        let recording = RecordingsRepo::get_by_id(&conn, &uuid)?;

        RecordingsRepo::set_processing_status(
            &conn,
            &uuid,
            &ProcessingStatus::Processing {
                started_at: Utc::now(),
            },
        )?;
        Ok::<_, AppError>(recording)
    })
    .await
    .map_err(crate::commands::join_err)??;

    // #9.12 + #9.2: run all filesystem `exists()` / `metadata()` checks and
    // any stale-path relocation inside `spawn_blocking` (never on Tokio async
    // workers), failing closed if a previously `FINALIZED` artifact cannot pass
    // full AEAD verification and re-finalization at the relocated path.
    let resolved_audio_path = {
        let db = Arc::clone(&state.db);
        let data_dir = state.data_dir.clone();
        let current_path = recording.audio_path.clone();
        let rec_id = uuid;
        tokio::task::spawn_blocking(move || {
            resolve_and_relocate_stale_audio_path(&db, &data_dir, rec_id, &current_path)
        })
        .await
    };
    match resolved_audio_path {
        Ok(Ok(Some(relocated))) => {
            recording.audio_path = relocated;
        }
        Ok(Ok(None)) => {}
        Ok(Err(e)) => {
            let err_msg = unwrap_app_error_message(e);
            return Err(AppError::processing(
                mark_recording_failed(&app, &state.db, recording, err_msg).await,
            ));
        }
        Err(e) => {
            let err_msg = format!("Task join error: {e}");
            return Err(AppError::Other(
                mark_recording_failed(&app, &state.db, recording, err_msg).await,
            ));
        }
    }

    // Stop-time encryption may still own Mutation. Defer the read without
    // blocking a worker or marking a transient conflict as Failed.
    let audio = match load_audio_data_guarded_with_retry(
        &state.db,
        &state.data_dir,
        &recording,
        &cancel_token,
        ARTIFACT_CAPTURE_WAIT_BUDGET,
        ARTIFACT_CAPTURE_POLL_INTERVAL,
        || tracing::debug!(access = ?ArtifactAccess::Capture, "Transcription deferred while audio artifacts are busy"),
    )
    .await
    {
        Ok(audio) => audio,
        Err(AppError::Cancelled) => {
            let err_msg = "Transcription cancelled before STT start".to_string();
            mark_recording_failed_db_only(&state.db, recording, err_msg).await;
            emit_transcription_stage(&app, &recording_id, "cancelled");
            return Err(AppError::Cancelled);
        }
        Err(AppError::Other(err_msg)) => {
            return Err(AppError::Other(
                mark_recording_failed(&app, &state.db, recording, err_msg).await,
            ));
        }
        Err(e) => {
            let err_msg = unwrap_app_error_message(e);
            return Err(AppError::processing(
                mark_recording_failed(&app, &state.db, recording, err_msg).await,
            ));
        }
    };

    // Compute audio signal stats to detect silent/corrupt recordings. Non-finite
    // samples are treated as 0.0 so a corrupt float WAV cannot poison `rms` to
    // `NaN` and bypass the silence / hallucination guards.
    let (peak, rms) = compute_signal_stats(&audio.samples);

    tracing::info!(
        samples = audio.samples.len(),
        sample_rate = audio.sample_rate,
        channels = audio.channels,
        duration_secs = %format!("{:.1}", audio.duration_seconds()),
        peak_amplitude = %format!("{:.6}", peak),
        rms_level = %format!("{:.6}", rms),
        "Loaded WAV audio data"
    );

    // Detect near-silent recordings: RMS below -60 dBFS (~0.001) means the
    // microphone likely captured no speech.  Warn but proceed — Whisper's
    // empty-segment filter will catch it if there truly is no speech.
    if !audio.samples.is_empty() && is_silent_rms(rms) {
        tracing::warn!(
            peak = %format!("{:.6}", peak),
            rms = %format!("{:.6}", rms),
            "Recording appears to be silent or near-silent — transcription may produce no text"
        );
    }

    if audio.samples.is_empty() {
        let err_msg = "WAV file contains no audio samples".to_string();
        tracing::error!(recording_id = %uuid, "WAV file contains no audio samples");
        return Err(AppError::processing(
            mark_recording_failed(&app, &state.db, recording.clone(), err_msg).await,
        ));
    }

    // Build STT config from caller parameters.
    // Diarize: an explicit per-call override (the pipeline stage forwards
    // `None`; a direct transcribe command may forward `Some(_)`) falls back
    // to the persisted AppConfig `diarize` flag (Settings → Audio / STT),
    // which defaults to OFF.
    // Default language to the app's configured language (e.g. "en-US") when
    // the caller doesn't specify one — whisper.cpp's auto-detect is unreliable
    // on short clips and frequently misdetects as Chinese.
    let effective_language = language
        .or_else(|| Some(app_config.language.clone()))
        .filter(|l| !l.is_empty());
    let diarize_effective = diarize.unwrap_or(app_config.diarize);
    let precomputed_diarization = if diarize_effective {
        state.live_diarization.take_precomputed(&uuid)
    } else {
        // Drain any stale precomputed entry when diarization is turned off.
        let _ = state.live_diarization.take_precomputed(&uuid);
        None
    };
    if let Some(ref pre) = precomputed_diarization {
        tracing::info!(
            recording_id = %uuid,
            engine = %pre.engine,
            turns = pre.turns.len(),
            "Using precomputed live streaming diarization"
        );
    }
    let config = SttConfig {
        language: effective_language,
        diarize: diarize_effective,
        num_speakers: app_config.max_speakers,
        precomputed_diarization,
        ..SttConfig::default()
    };

    // Checkpoint: bail before the (potentially 30s+) STT call if cancelled.
    if cancel_token.is_cancelled() {
        let err_msg = "Transcription cancelled before STT start".to_string();
        tracing::info!("{err_msg}");
        mark_recording_failed_db_only(&state.db, recording, err_msg).await;
        emit_transcription_stage(&app, &recording_id, "cancelled");
        return Err(AppError::Cancelled);
    }

    // ── Capture pre-STT identity snapshot for CAS publish ─────────────
    // Provider/model are placeholders; the snapshot is cloned with the
    // actual provider info after STT, before the publish call. Route errors
    // (e.g. concurrent soft-delete / DB failure) through `mark_recording_failed`
    // so the row is never stranded in `Processing` and the UI spinner clears
    // (P1-27).
    let pre_stt_snapshot: ProducerStartSnapshot = {
        let db = Arc::clone(&state.db);
        let rid = uuid;
        let empty_inputs: Vec<ContentField> = vec![];
        match tokio::task::spawn_blocking(move || -> AppResult<ProducerStartSnapshot> {
            capture_start_snapshot(
                &db,
                &rid,
                ContentField::Transcript,
                &empty_inputs,
                "pending",
                "",
                "transcript",
            )
        })
        .await
        {
            Ok(Ok(snap)) => snap,
            Ok(Err(e)) => {
                let err_msg = unwrap_app_error_message(e);
                return Err(AppError::processing(
                    mark_recording_failed(&app, &state.db, recording, err_msg).await,
                ));
            }
            Err(e) => {
                let err_msg = format!("Task join error: {e}");
                return Err(AppError::Other(
                    mark_recording_failed(&app, &state.db, recording, err_msg).await,
                ));
            }
        }
    };

    // --- emit: transcribing ---
    emit_transcription_stage(&app, &recording_id, "transcribing");

    // The provider captured at pre-flight — the one the checks described.
    let stt: Arc<dyn medical_core::traits::SttProvider + Send + Sync> = {
        match dispatch.stt.clone() {
            Some(stt) => stt,
            None => {
                let err_msg = "No STT provider configured. Download a Whisper model in Settings → Audio / STT.".to_string();
                tracing::error!("{err_msg}");
                return Err(AppError::stt_provider(
                    mark_recording_failed(&app, &state.db, recording, err_msg).await,
                ));
            }
        }
    };
    let token = cancel_token.clone();
    // Did the USER (per-call override or persisted config) ask for speaker
    // labels? Distinct from `config.diarize` being effective: the provider
    // may still skip the run when models are missing — that gap is what the
    // outcome distinction below reports on.
    let diarize_requested = config.diarize;
    // Pass clones so the originals stay in scope for the beam-search retry
    // at the empty-text guard below: re-loading the WAV would re-read and
    // re-decrypt the audio from disk.
    let transcript = match transcribe_with_wait_stage(
        &app,
        &recording_id,
        &stt,
        audio.clone(),
        config.clone(),
        token.clone(),
    )
    .await
    {
        Ok(t) => t,
        Err(e) => {
            return Err(handle_stt_transcribe_error(
                &state.db,
                recording,
                uuid,
                e,
                false,
                |stage| {
                    emit_transcription_stage(&app, &recording_id, stage);
                },
            )
            .await);
        }
    };

    tracing::info!(
        provider = %transcript.provider,
        text_len = transcript.text.len(),
        segments = transcript.segments.len(),
        "Transcription complete"
    );

    // Guard (High #10-1): run the silent-source repeated-phrase hallucination
    // check BEFORE the repetition filters! Running `filter_segment_repetitions`
    // or `filter_cross_segment_repetitions` first collapsed single-segment
    // `"Thank you. Thank you. Thank you."` down to `"Thank you."` (bypassing
    // the 3-phrase guard and feeding a bogus SOAP) and emptied multi-segment
    // loops into `""` (wasting a full beam-search retry on digital silence).
    if is_silent_whisper_hallucination(&transcript, rms) {
        let err_msg = format!(
            "Transcription rejected: the audio was effectively silent (rms={rms:.6}) and the model returned a repeated-phrase hallucination. Check your microphone or audio routing."
        );
        // PHI guardrail: log structural metadata only — never the transcript text.
        tracing::warn!(
            provider = %transcript.provider,
            rms = %format!("{:.6}", rms),
            text_len = transcript.text.chars().count(),
            segments = transcript.segments.len(),
            "Rejecting likely Whisper hallucination from silent source"
        );
        return Err(AppError::processing(
            mark_recording_failed(&app, &state.db, recording, err_msg).await,
        ));
    }

    // Preserve any pass-1 diarization turns BEFORE repetition filters potentially
    // empty `transcript.segments`, so a beam-search retry never runs local ONNX
    // diarization twice on the same audio.
    let retry_config_base = if config.diarize && config.precomputed_diarization.is_none() {
        let mut cfg = config.clone();
        cfg.precomputed_diarization = extract_precomputed_diarization_from_transcript(&transcript);
        cfg
    } else {
        config.clone()
    };

    // Collapse whisper.cpp repetition loops ("okay okay okay all right all
    // right all right") before formatting. This is a decoding pathology, not
    // real speech; the filter conservatively only collapses when a short
    // token pattern repeats 3+ times and dominates the segment.
    let mut transcript = transcript;
    filter_segment_repetitions(&mut transcript);
    // Drop runs of 3+ consecutive identical short segments — whisper.cpp
    // trailing-silence hallucination (e.g., 6× separate "so" segments after
    // the conversation ends). Rebuilds transcript.text from survivors.
    filter_cross_segment_repetitions(&mut transcript);

    // Build speaker-attributed text when diarization segments are available.
    let mut display_text = format_transcript_with_speakers(&transcript);

    // Guard: if transcription produced no text (after the anti-hallucination
    // filters above), retry once with beam-search decode params before
    // failing — see [`retry_empty_first_pass_with_beam_search`] for why.
    // The retry decision lives in that helper (unit-testable with a fake
    // provider); this match owns all the DB/event side-effect routing its
    // outcomes need.
    let app_for_beam_wait = app.clone();
    let rec_id_for_beam_wait = recording_id.clone();
    let beam_wait_observer = Arc::new(move |_ev: medical_stt_providers::client::SttWaitEvent| {
        emit_transcription_stage_only(&app_for_beam_wait, &rec_id_for_beam_wait, "waiting");
    });
    match medical_stt_providers::client::with_stt_wait_observer(
        beam_wait_observer,
        retry_empty_first_pass_with_beam_search(
            &stt,
            &audio,
            &retry_config_base,
            &token,
            &transcript,
            &display_text,
            rms,
        ),
    )
    .await
    {
        Ok(BeamSearchRetryOutcome::NotNeeded) => {}
        Ok(BeamSearchRetryOutcome::CancelledBeforeRetry) => {
            let err_msg = "Transcription cancelled before STT retry".to_string();
            tracing::info!("{err_msg}");
            mark_recording_failed_db_only(&state.db, recording, err_msg).await;
            emit_transcription_stage(&app, &recording_id, "cancelled");
            return Err(AppError::Cancelled);
        }
        Ok(BeamSearchRetryOutcome::Rescued {
            transcript: retried,
            display_text: retried_display,
        }) => {
            // The retry rescued the recording — continue down the normal path
            // with the retry's transcript, exactly as a first-pass success
            // would.
            tracing::info!(
                provider = %retried.provider,
                segments = retried.segments.len(),
                text_len = retried.text.len(),
                "beam-search retry produced text"
            );
            transcript = retried;
            display_text = retried_display;
        }
        Ok(BeamSearchRetryOutcome::StillEmpty { provider, segments }) => {
            let err_msg =
                "Transcription produced no text — the recording may be silent or too short."
                    .to_string();
            tracing::warn!(provider = %provider, segments, "{err_msg}");
            return Err(AppError::processing(
                mark_recording_failed(&app, &state.db, recording, err_msg).await,
            ));
        }
        Err(e) => {
            return Err(handle_stt_transcribe_error(
                &state.db,
                recording,
                uuid,
                e,
                true,
                |stage| {
                    emit_transcription_stage(&app, &recording_id, stage);
                },
            )
            .await);
        }
    }

    // Checkpoint: bail before refinement & vocabulary correction if cancelled mid-STT.
    if cancel_token.is_cancelled() {
        let err_msg = "Transcription cancelled after STT completion".to_string();
        tracing::info!("{err_msg}");
        mark_recording_failed_db_only(&state.db, recording, err_msg).await;
        emit_transcription_stage(&app, &recording_id, "cancelled");
        return Err(AppError::Cancelled);
    }

    // Phase P5: Opt-in local-LLM turn-seam cleanup (TPST verbatim-verified)
    // and conservative clinical role tagging (Clinician / Patient). Runs only
    // when diarization produced speaker labels and at least one opt-in toggle
    // is enabled; never fails transcription if the local LLM is unavailable.
    if diarize_requested
        && !transcript.segments.is_empty()
        && transcript.segments.iter().any(|s| s.speaker.is_some())
        && (app_config.diarization_llm_refine || app_config.diarization_role_labels)
    {
        let refine_model = app_config.ai_model.trim().to_string();
        if refine_model.is_empty() {
            tracing::debug!(
                recording_id = %uuid,
                "Skipping opt-in diarization LLM refinement: no local AI model configured"
            );
        } else {
            emit_transcription_stage_only(&app, &recording_id, "refining");
            match crate::commands::providers::capture_ai_dispatch(&state, &app_config.ai_provider)
                .await
            {
                Ok(ai_dispatch) => {
                    let original_segments = std::mem::take(&mut transcript.segments);
                    let run_seams = app_config.diarization_llm_refine;
                    let run_roles = app_config.diarization_role_labels;
                    let (refined_segments, changed) = apply_opt_in_diarization_refinement(
                        ai_dispatch.provider.as_ref(),
                        &refine_model,
                        original_segments.clone(),
                        run_seams,
                        run_roles,
                        &cancel_token,
                    )
                    .await;
                    if cancel_token.is_cancelled() {
                        transcript.segments = original_segments;
                        let err_msg =
                            "Transcription cancelled during diarization refinement".to_string();
                        tracing::info!("{err_msg}");
                        mark_recording_failed_db_only(&state.db, recording, err_msg).await;
                        emit_transcription_stage(&app, &recording_id, "cancelled");
                        return Err(AppError::Cancelled);
                    }
                    transcript.segments = refined_segments;
                    if changed {
                        display_text = format_transcript_with_speakers(&transcript);
                    }
                }
                Err(e) => {
                    tracing::debug!(
                        recording_id = %uuid,
                        error_kind = crate::phi_safe_log::app_error_kind(&e),
                        "Skipping opt-in diarization LLM refinement: local AI provider unavailable"
                    );
                }
            }
        }
    }

    // Diarization outcome reporting (computed & emitted ONCE after all
    // filtering, hallucination guards, retry, and cancel checkpoints settle
    // on the final transcript — never prematurely on a discarded first pass).
    let outcome = diarization_outcome(&transcript, diarize_requested);
    emit_diarization_outcome_warnings(&app, &recording_id, &outcome);

    // Apply vocabulary corrections if enabled.
    //
    // Reuse the `app_config` already loaded at step 1 instead of re-reading
    // SQLite. When paired with an office server that exposes the vocab API,
    // fetch only enabled entries (`?enabled=1`) so disabled rules are not
    // serialized over the LAN. On failure (server unreachable, transient HTTP
    // error), fall back to the LOCAL rules (warned in the log) rather than
    // aborting the whole transcription or shipping an uncorrected transcript —
    // corrections are best-effort polish on top of the already-successful
    // STT output.
    let vocab_enabled = app_config.vocabulary_enabled;

    let mut is_paired = false;
    let remote_entries: Option<Vec<medical_core::types::vocabulary::VocabularyEntry>> =
        if vocab_enabled {
            emit_transcription_stage_only(&app, &recording_id, "correcting");
            if let Some(conn) = state.pairing_cache.load_paired_connection().await {
                is_paired = true;
                if conn.ports.vocab.is_some() {
                    let bearer = state.pairing_cache.load_sharing_bearer().await;
                    if let Some(remote) = crate::vocab_remote::VocabRemote::from(
                        &conn,
                        bearer,
                        state.http_client.clone(),
                    ) {
                        // #9.8: make remote vocab HTTP fetch cancellable via
                        // `tokio::select!` so cancellation never hangs waiting
                        // on a slow/unreachable LAN vocab server.
                        let fetch_res = tokio::select! {
                            biased;
                            _ = cancel_token.cancelled() => {
                                let err_msg = "Transcription cancelled during vocabulary fetch".to_string();
                                tracing::info!(recording_id = %uuid, "{err_msg}");
                                mark_recording_failed_db_only(&state.db, recording, err_msg).await;
                                emit_transcription_stage(&app, &recording_id, "cancelled");
                                return Err(AppError::Cancelled);
                            }
                            res = remote.list_enabled() => res,
                        };
                        match fetch_res {
                            Ok(list) => Some(list),
                            Err(e) => {
                                tracing::warn!(
                                    error_kind = crate::phi_safe_log::app_error_kind(&e),
                                    "remote vocab fetch failed; falling back to local rules"
                                );
                                None
                            }
                        }
                    } else {
                        None
                    }
                } else {
                    None
                }
            } else {
                None
            }
        } else {
            None
        };

    let (display_text, transcript) = if !vocab_enabled {
        (display_text, transcript)
    } else {
        let db_vocab = Arc::clone(&state.db);
        match tokio::task::spawn_blocking(move || {
            let entries = match remote_entries {
                Some(remote) => remote,
                None => {
                    // Paired but the server rules are unavailable (fetch failed,
                    // or the server predates the vocab API). Fall back to the
                    // local rules rather than skipping — some corrections beat
                    // none — and log loudly so the staleness is visible.
                    if is_paired {
                        tracing::warn!(
                            "vocabulary: server rules unavailable (fetch failed or server predates the vocab API) — falling back to local rules, which may be stale"
                        );
                    }
                    let conn = db_vocab.conn()?;
                    VocabularyRepo::list_enabled(&conn)?
                }
            };
            if entries.is_empty() {
                return Ok::<_, AppError>((display_text, transcript));
            }
            // Correct BOTH representations: each segment's text (the
            // speaker-labeled editor view reads transcript_segments from
            // metadata) AND the flat text — format_transcript_with_speakers
            // falls back to the FLAT text whenever no segment carries a
            // speaker label (diarization off / no speakers detected), and
            // corrections applied to segments alone were silently discarded
            // on that path.
            let total_replacements =
                vocabulary_corrector::apply_to_transcript(&mut transcript, &entries);
            if total_replacements > 0 {
                tracing::info!(
                    replacements = total_replacements,
                    "Applied vocabulary corrections to transcript"
                );
            }
            let display_text = format_transcript_with_speakers(&transcript);
            Ok((display_text, transcript))
        })
        .await
        {
            Ok(Ok(pair)) => pair,
            Ok(Err(e)) => {
                let err_msg = unwrap_app_error_message(e);
                return Err(AppError::processing(
                    mark_recording_failed(&app, &state.db, recording, err_msg).await,
                ));
            }
            Err(e) => {
                let err_msg = format!("Task join error: {e}");
                return Err(AppError::Other(
                    mark_recording_failed(&app, &state.db, recording, err_msg).await,
                ));
            }
        }
    };

    // #9.8: final cancellation checkpoint immediately BEFORE promoting
    // `retry_reservation.enter_publication()` in `publish_transcript_output`.
    // Cancelling during vocabulary fetch/correction must never publish or
    // create a conflict draft / hold Quit.
    if cancel_token.is_cancelled() {
        let err_msg = "Transcription cancelled before saving transcript".to_string();
        tracing::info!(recording_id = %uuid, "{err_msg}");
        mark_recording_failed_db_only(&state.db, recording, err_msg).await;
        emit_transcription_stage(&app, &recording_id, "cancelled");
        return Err(AppError::Cancelled);
    }

    // Persist the transcript and mark as Completed via the CAS publish path
    // (C2: retryable persistence failures are held in bounded process-owned
    // retry memory rather than plaintext files).
    emit_transcription_stage_only(&app, &recording_id, "saving");
    recording.transcript = Some(display_text.clone());
    recording.stt_provider = Some(transcript.provider.clone());
    recording.status = ProcessingStatus::Completed {
        completed_at: Utc::now(),
    };

    let persist_id = recording.id;
    let outcome = publish_transcript_output(
        &state,
        Some(&app),
        pre_stt_snapshot,
        transcript,
        display_text.clone(),
        outcome,
        retry_reservation,
    )
    .await;

    match outcome {
        ProducerPublishOutcome::Applied { .. } => {
            // The Processing→Completed transition landed ATOMICALLY inside
            // the publish transaction (C5.6) — no split post-tx write.
            emit_transcription_stage(&app, &recording_id, "complete");
            Ok(TranscribeResult {
                text: display_text,
                outcome_kind: TranscriptionOutcomeKind::Applied,
                draft_id: None,
                job_id: None,
                conflict_reason: None,
            })
        }
        ProducerPublishOutcome::DraftRetained {
            draft_id,
            conflict_reason,
            ..
        } => {
            // The Processing→Completed recovery landed ATOMICALLY inside
            // the conflict transaction (C5.6) — the recording is never
            // stranded in Processing by a retained draft.
            tracing::info!(
                recording_id = %persist_id.to_string(),
                draft_id = %draft_id.to_string(),
                conflict_reason = %conflict_reason,
                "Transcription conflict — draft retained"
            );
            emit_transcription_stage(&app, &recording_id, "draft_retained");
            Ok(TranscribeResult {
                text: display_text,
                outcome_kind: TranscriptionOutcomeKind::DraftRetained,
                draft_id: Some(draft_id),
                job_id: None,
                conflict_reason: Some(conflict_reason),
            })
        }
        ProducerPublishOutcome::PreservationFailed {
            job_id,
            conflict_reason,
            ..
        } => {
            // For retryable preservation failures, the coordinator-owned task
            // stored the transcript in bounded retry memory (terminal
            // lifecycle refusals "not_active" / "incarnation" are NOT enqueued
            // per #9.1). A Branch-C transaction rolled back, so recover the
            // owned `Processing` status via one narrow best-effort
            // `Processing`-qualified write — skipping mutation on
            // `zero_row_update` / `not_active` / `incarnation` and
            // transitioning to `Failed` when no transcript persisted (P1-28).
            {
                let db = Arc::clone(&state.db);
                let rid = persist_id;
                let reason = conflict_reason.clone();
                let _ = tokio::task::spawn_blocking(move || {
                    if let Ok(conn) = db.conn() {
                        let _ = recover_processing_status_after_preservation_failure(
                            &conn, &rid, &reason,
                        );
                    }
                })
                .await;
            }
            emit_transcription_stage(&app, &recording_id, "preservation_failed");
            // Return the text and a PreservationFailed outcome so the
            // pipeline stops before Stage 2 and the UI can offer Retry.
            Ok(TranscribeResult {
                text: display_text,
                outcome_kind: TranscriptionOutcomeKind::PreservationFailed,
                draft_id: None,
                job_id: Some(job_id),
                conflict_reason: Some(conflict_reason),
            })
        }
    }
}

/// Blocking stale-path check and artifact binding relocation (#9.2 + #9.12).
///
/// Returns:
/// - `Ok(None)` when `current_path` already exists (no relocation needed);
/// - `Ok(Some(candidate))` when `current_path` was missing and a same-basename
///   file in the current recordings directory was resolved (and relocated under
///   the artifact mutation guard);
/// - `Err(AppError)` when no file exists OR when the prior artifact state was
///   `Finalized` and the candidate fails full AEAD verification or
///   re-finalization (fail closed — never downgrades `FINALIZED` to `PENDING`
///   with plaintext fallback).
fn resolve_and_relocate_stale_audio_path(
    db: &medical_db::Database,
    data_dir: &std::path::Path,
    rec_id: Uuid,
    current_path: &std::path::Path,
) -> AppResult<Option<std::path::PathBuf>> {
    if current_path.exists() {
        return Ok(None);
    }
    let dir = resolve_recordings_dir(db, data_dir)
        .map_err(|_| AppError::processing("WAV file not found for recording"))?;
    let Some(filename) = current_path.file_name() else {
        return Err(AppError::processing("WAV file not found for recording"));
    };
    let candidate = dir.join(filename);
    if !candidate.exists() {
        return Err(AppError::processing("WAV file not found for recording"));
    }

    tracing::info!(
        recording_id = %rec_id,
        "Resolved stale audio_path to current recordings directory"
    );
    let size = std::fs::metadata(&candidate).ok().map(|m| m.len());

    let _guard = match try_acquire_artifact_guard(data_dir, ArtifactAccess::Mutation) {
        Ok(guard) => guard,
        Err(e) => {
            // Busy/failed acquisition defers the repair to the next retry —
            // this transcription still uses the resolved path (and any prior
            // `Finalized` artifact state stays intact for
            // `load_audio_data_guarded_with_retry` to enforce).
            tracing::info!(
                error_kind = crate::phi_safe_log::artifact_guard_error_kind(&e),
                io_kind = crate::phi_safe_log::artifact_guard_io_kind(&e),
                recording_id = %rec_id,
                "transcription: artifact guard busy; stale-path repair deferred"
            );
            return Ok(Some(candidate));
        }
    };

    let conn = db.conn()?;
    // #9.2: inspect prior artifact lifecycle BEFORE calling `relocate_binding`
    // (which resets `lifecycle` to `PENDING` and NULLs `ciphertext_sha256`).
    let prior_state = AudioArtifactsRepo::state(&conn, &rec_id).map_err(AppError::from)?;
    let was_finalized = prior_state
        .as_ref()
        .is_some_and(|s| s.lifecycle == AudioLifecycle::Finalized);

    if was_finalized {
        // Fail closed BEFORE mutating `audio_artifact_state`: verify the
        // relocated file via `read_file_nofollow` + full AEAD decryption so a
        // plaintext or tampered file can never downgrade a `FINALIZED` row to
        // `PENDING` and slip through plaintext fallback.
        let raw_bytes =
            medical_security::secure_fs::read_file_nofollow(&candidate).map_err(|_| {
                AppError::processing(
                    "Refusing stale-path relocation: cannot read finalized audio artifact",
                )
            })?;
        let _plaintext = zeroize::Zeroizing::new(
            medical_security::file_crypto::decrypt_bytes(&raw_bytes).map_err(|_| {
                AppError::processing(
                    "Refusing stale-path relocation of finalized audio artifact: candidate failed AEAD verification",
                )
            })?,
        );
    }

    let generation = AudioArtifactsRepo::relocate_binding(
        &conn,
        &rec_id,
        &candidate,
        size,
        EvidenceCategory::Relocation,
    )
    .map_err(AppError::from)?;

    let finalized = crate::commands::audio::verify_and_finalize_local(
        &conn,
        rec_id,
        &candidate,
        &generation,
        EvidenceCategory::Relocation,
    );
    if was_finalized && !finalized {
        return Err(AppError::processing(
            "Refusing stale-path relocation of finalized audio artifact: re-finalization failed",
        ));
    }

    Ok(Some(candidate))
}

const ARTIFACT_CAPTURE_WAIT_BUDGET: Duration = Duration::from_secs(60);
const ARTIFACT_CAPTURE_POLL_INTERVAL: Duration = Duration::from_millis(100);

/// Route an `stt.transcribe` error (first pass or beam-search retry) with
/// consistent DB status, progress event, and `AppError` preservation:
///
/// - `AppError::Cancelled`: log at `info!`, flip the DB row out of `Processing`
///   via `mark_recording_failed_db_only`, emit `transcription-progress: "failed"`
///   to clear the spinner (matching the cancel checkpoints in
///   `transcribe_recording_inner`), and return `AppError::Cancelled` so
///   `pipeline.rs` reports `"cancelled"` instead of `"failed"`.
/// - `AppError::EndpointOffline { .. }`: flip the DB row out of `Processing`
///   without emitting `"failed"` (the offline dialog owns the UX) and preserve
///   the `EndpointOffline` variant.
/// - Any other error: log at `error!` with a PHI-safe `error_kind`, mark the
///   DB row failed, emit `"failed"`, and wrap in `AppError::Processing`.
async fn handle_stt_transcribe_error(
    db: &Arc<medical_db::Database>,
    recording: medical_core::types::recording::Recording,
    recording_id: Uuid,
    err: AppError,
    is_retry: bool,
    emit_progress: impl FnOnce(&str),
) -> AppError {
    if matches!(err, AppError::Cancelled) {
        let err_msg = if is_retry {
            "Transcription cancelled during STT retry".to_string()
        } else {
            "Transcription cancelled during STT".to_string()
        };
        tracing::info!(recording_id = %recording_id, "{err_msg}");
        mark_recording_failed_db_only(db, recording, err_msg).await;
        emit_progress("cancelled");
        return AppError::Cancelled;
    }
    if matches!(err, AppError::EndpointOffline { .. }) {
        mark_recording_failed_db_only(
            db,
            recording,
            "Transcription failed: AI/STT endpoint offline".to_string(),
        )
        .await;
        return err;
    }
    let err_msg = if is_retry {
        format!("Transcription retry failed: {err}")
    } else {
        format!("Transcription failed: {err}")
    };
    tracing::error!(
        recording_id = %recording_id,
        error_kind = crate::phi_safe_log::app_error_kind(&err),
        is_retry,
        "STT transcription failed"
    );
    mark_recording_failed_db_only(db, recording, err_msg.clone()).await;
    emit_progress("failed");
    AppError::processing(err_msg)
}

/// Only contention is retryable. Once Capture succeeds, recheck membership,
/// read the latest evidence and decode under that same lease. The deadline
/// bounds contention, not a successful read of a large recording.
async fn load_audio_data_guarded_with_retry(
    db: &Arc<medical_db::Database>,
    data_dir: &std::path::Path,
    recording: &medical_core::types::recording::Recording,
    cancel_token: &CancellationToken,
    wait_budget: Duration,
    poll_interval: Duration,
    on_first_busy: impl FnOnce(),
) -> AppResult<AudioData> {
    enum CaptureAttempt {
        Busy,
        Loaded(AudioData),
    }

    let mut on_first_busy = Some(on_first_busy);
    let deadline = tokio::time::Instant::now() + wait_budget;
    loop {
        if cancel_token.is_cancelled() {
            return Err(AppError::Cancelled);
        }
        let db = Arc::clone(db);
        let data_dir = data_dir.to_owned();
        let rec_id = recording.id;
        let wav_path = recording.audio_path.clone();
        let attempt = tokio::task::spawn_blocking(move || -> AppResult<CaptureAttempt> {
            let _capture_guard =
                match try_acquire_artifact_guard(&data_dir, ArtifactAccess::Capture) {
                    Ok(guard) => guard,
                    Err(ArtifactGuardError::Busy) => return Ok(CaptureAttempt::Busy),
                    Err(other) => {
                        return Err(AppError::audio(format!("Cannot guard audio read: {other}")));
                    }
                };
            let conn = db.conn()?;
            let active = RecordingsRepo::get_by_id_active(&conn, &rec_id)?;
            // Prefer the freshly-committed path under Capture (picks up any
            // relocation while waiting), falling back to the pre-resolved path
            // only if a stale-path relocation was deferred earlier.
            let effective_path = if active.audio_path.exists() {
                active.audio_path
            } else {
                wav_path
            };
            let artifact = AudioArtifactsRepo::state(&conn, &rec_id)?;
            let require_encrypted = artifact
                .as_ref()
                .is_some_and(|s| s.lifecycle == AudioLifecycle::Finalized);
            let expected_ciphertext_sha256 = artifact.and_then(|s| s.ciphertext_sha256);
            load_wav_to_audio_data_checked(
                &effective_path,
                require_encrypted,
                expected_ciphertext_sha256.as_deref(),
            )
            .map(CaptureAttempt::Loaded)
        })
        .await
        .map_err(crate::commands::join_err)??;

        if let CaptureAttempt::Loaded(audio) = attempt {
            return Ok(audio);
        }
        if let Some(notify) = on_first_busy.take() {
            notify();
        }
        tokio::select! {
            biased;
            _ = cancel_token.cancelled() => return Err(AppError::Cancelled),
            _ = tokio::time::sleep_until(deadline) => return Err(AppError::audio(
                "Audio files are temporarily busy with maintenance — please try again in a moment.",
            )),
            _ = tokio::time::sleep(poll_interval) => {}
        }
    }
}

/// Narrow, `Processing`-qualified status recovery after a `PreservationFailed`
/// transcription publish (P1-28):
/// - On `"zero_row_update"`, another writer already transitioned the row out of
///   `Processing` (or trashed it) — skip mutation so `e2_publish`'s ownership
///   guard is never defeated.
/// - Otherwise, only update a row that is STILL active and in `Processing`:
///   - If a non-empty transcript already exists on the row (re-transcription),
///     transition to `Completed`.
///   - If no transcript persisted on the row, transition to `Failed` (never
///     falsely marking an untranscribed recording `Completed`).
/// - Stamps the `processing_status` LWW revision in the same `IMMEDIATE`
///   transaction when a row is actually updated.
fn recover_processing_status_after_preservation_failure(
    conn: &rusqlite::Connection,
    recording_id: &Uuid,
    conflict_reason: &str,
) -> medical_db::DbResult<bool> {
    if conflict_reason == "zero_row_update"
        || ProducerPublishOutcome::is_terminal_lifecycle_reason(conflict_reason)
    {
        return Ok(false);
    }

    let id_str = recording_id.to_string();
    let tx = medical_db::unchecked_transaction_immediate(conn)?;

    let existing_transcript: Option<Option<String>> = match tx.query_row(
        "SELECT transcript FROM recordings
          WHERE id = ?1 AND deleted_at IS NULL
            AND processing_status LIKE '%\"status\":\"processing\"%'",
        [&id_str],
        |r| r.get(0),
    ) {
        Ok(val) => Some(val),
        Err(rusqlite::Error::QueryReturnedNoRows) => None,
        Err(e) => return Err(medical_db::DbError::Sqlite(e)),
    };

    let Some(transcript_opt) = existing_transcript else {
        let _ = tx.rollback();
        return Ok(false);
    };

    let has_persisted_transcript = transcript_opt
        .as_deref()
        .is_some_and(|t| !t.trim().is_empty());

    let now = Utc::now();
    let now_rfc3339 = now.to_rfc3339();
    let next_status = if has_persisted_transcript {
        ProcessingStatus::Completed { completed_at: now }
    } else {
        ProcessingStatus::Failed {
            error: "Transcript could not be saved; retry from the editor banner.".to_string(),
            retry_count: 0,
        }
    };
    let status_json = serde_json::to_string(&next_status)
        .map_err(|e| medical_db::DbError::Migration(e.to_string()))?;

    let affected = tx.execute(
        "UPDATE recordings SET processing_status = ?1, updated_at = ?2
          WHERE id = ?3 AND deleted_at IS NULL
            AND processing_status LIKE '%\"status\":\"processing\"%'",
        rusqlite::params![status_json, now_rfc3339, id_str],
    )?;
    if affected != 1 {
        let _ = tx.rollback();
        return Ok(false);
    }

    medical_db::content_sync::ContentSyncRepo::upsert_revision(
        &tx,
        recording_id,
        "processing_status",
        &now_rfc3339,
        None,
    )?;
    tx.commit()?;
    Ok(true)
}

/// Actual STT post-inference publication core. Metadata assembly and the
/// detached reservation owner are shared with synthetic boundary tests;
/// no alternate hand-built draft path or native AppHandle is needed.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn publish_transcript_output(
    state: &AppState,
    app: Option<&tauri::AppHandle>,
    pre_stt_snapshot: ProducerStartSnapshot,
    transcript: Transcript,
    display_text: String,
    outcome: DiarizationOutcome,
    mut retry_reservation: crate::edit_coordinator::RetryReservation,
) -> ProducerPublishOutcome {
    // Store structured segment data (with speaker labels and timestamps) in
    // the recording's metadata JSON so the frontend can render a rich speaker
    // display without re-parsing the formatted text. Applied as a persist-time
    // PATCH (merged into the row's CURRENT metadata) — see the producer
    // persist below.
    let segments_json: serde_json::Value = serde_json::Value::Array(
        transcript
            .segments
            .iter()
            .map(|s| {
                serde_json::json!({
                    "speaker": s.speaker,
                    "text": s.text,
                    "start": s.start,
                    "end": s.end,
                })
            })
            .collect(),
    );

    // Persist the diarization outcome (from THIS run's requested options) into
    // the recordings.metadata JSON column, in the same atomic
    // persist_producer_update write as the transcript. The frontend reads this
    // key to render diarization state instead of inferring it from
    // `speaker: null`. The backend NEVER writes "unknown" — that value exists
    // only in the frontend for legacy rows with absent metadata.
    // to_frontend_string is evaluated against the POST-filter transcript: the
    // completed/completed-with-unassigned distinction must describe the
    // segments actually being saved.
    let diarization_outcome_json =
        serde_json::Value::String(outcome.to_frontend_string(&transcript).to_string());
    // Bounded reason code (short stable identifier only — NEVER raw provider
    // error text, stderr, or file paths: they leak paths and can carry PHI).
    // Missing/unrecognised codes fall back to generic UI wording; the outcome
    // itself always stands.
    let diarization_reason_json = outcome.reason_json();

    let persist_transcript = display_text.clone();
    let persist_stt_provider = transcript.provider.clone();

    // Build the final start snapshot with the actual STT provider info.
    let start_snapshot = ProducerStartSnapshot {
        provider_name: persist_stt_provider.clone(),
        model_name: "".to_string(),
        ..pre_stt_snapshot.clone()
    };

    // Build bound_metadata_json for draft storage. This carries all
    // metadata that must install only if the draft is later applied
    // (never applied to clinician-retained text on conflict).
    let bound_metadata_obj = serde_json::json!({
        "transcript_segments": segments_json,
        "diarization_outcome": diarization_outcome_json,
        "diarization_reason": diarization_reason_json,
        // C5.3: the format version and stale-key removals ride the bound
        // payload so an explicit draft apply installs them atomically with
        // the text (a clean publish installs them via metadata_patch).
        "transcript_format_version": serde_json::json!(2),
        "metadata_remove": serde_json::json!(["diarization_fold_evidence"]),
        "stt_provider": serde_json::Value::String(persist_stt_provider.clone()),
    });
    let bound_metadata_json =
        serde_json::to_string(&bound_metadata_obj).unwrap_or_else(|_| "{}".to_string());

    // metadata_patch is used by Branch A (auto-apply) to write metadata
    // into the recordings row; metadata_remove cleans stale keys.
    // `stt_provider` rides `bound_metadata_obj` for the real
    // `recordings.stt_provider` column — never a shadow metadata key (C5.2).
    let metadata_patch: Vec<(String, serde_json::Value)> = vec![
        ("transcript_segments".into(), segments_json),
        ("diarization_outcome".into(), diarization_outcome_json),
        ("diarization_reason".into(), diarization_reason_json),
        ("transcript_format_version".into(), serde_json::json!(2)),
    ];
    let metadata_remove: Vec<String> = vec!["diarization_fold_evidence".into()];

    let now_rfc3339 = Utc::now().to_rfc3339();

    // Promote from cancellable pre-inference to active post-inference publish
    // BEFORE spawning the detached publish task so coordinated Quit/Restart
    // waits/refuses until this output is durably persisted.
    retry_reservation.enter_publication();

    // ── Stage17 R3 (C1/C2): CAS publish in a coordinator-owned task ────
    // The full sequence — bounded live-editor rendezvous → shared
    // cross-writer admission → IMMEDIATE CAS publish (with the atomic
    // Processing→Completed status recovery for both clean apply and
    // conflict) → retry-memory conversion on failure — runs in a
    // backend-owned task: cancelling the transcription future (pipeline
    // cancel) never orphans the output, and a join error is converted to
    // a PreservationFailed result instead of discarding the transcript.
    let coordinator = state.edit_coordinator.clone();
    let db_for_publish = Arc::clone(&state.db);
    let app_for_publish = app.cloned();
    let start_snapshot_for_task = start_snapshot.clone();
    let body_for_task = persist_transcript.clone();
    let meta_json_for_task = bound_metadata_json.clone();
    let meta_patch_for_task = metadata_patch.clone();
    let meta_remove_for_task = metadata_remove.clone();
    let now_for_task = now_rfc3339.clone();
    let input_fields: Vec<ContentField> = Vec::new();

    let publish_handle = tokio::spawn(async move {
        // C2a (R5): the reservation moves into this backend publish task; it
        // is released only when publish/preserve finishes, so a cancelled
        // transcription caller cannot drop it while the output is in flight.
        #[cfg(test)]
        let _completion = coordinator.publication_pause_for_test().await;
        let _reservation = retry_reservation;
        // Bounded live-editor rendezvous OUTSIDE every DB lock.
        let rendezvous_clean = coordinator
            .producer_frontier_check(
                app_for_publish.as_ref(),
                start_snapshot_for_task.recording_id,
                start_snapshot_for_task.incarnation,
                start_snapshot_for_task.target_field,
                &input_fields,
            )
            .await;
        // Shared cross-writer admission.
        let admission = coordinator
            .acquire_producer_admission(
                start_snapshot_for_task.recording_id,
                start_snapshot_for_task.incarnation,
                start_snapshot_for_task.target_field,
            )
            .await;
        // C1b (R4): authoritative recheck UNDER the held admission.
        let frontier_clean = rendezvous_clean.is_clean()
            && coordinator
                .producer_frontier_recheck(
                    start_snapshot_for_task.recording_id,
                    start_snapshot_for_task.incarnation,
                    start_snapshot_for_task.target_field,
                    &input_fields,
                )
                .await;
        // The IMMEDIATE CAS publish while holding the admission.
        let outcome = {
            let db = Arc::clone(&db_for_publish);
            let snap = start_snapshot_for_task.clone();
            let body = body_for_task.clone();
            let meta_json = meta_json_for_task.clone();
            let meta_patch = meta_patch_for_task.clone();
            let meta_remove = meta_remove_for_task.clone();
            let now_local = now_for_task.clone();
            match tokio::task::spawn_blocking(move || {
                let _admission = admission; // moved in: held for the tx
                publish_or_create_draft(
                    &db,
                    &snap,
                    &body,
                    &meta_json,
                    meta_patch,
                    meta_remove,
                    frontier_clean,
                    &now_local,
                )
            })
            .await
            {
                Ok(outcome) => outcome,
                Err(join_err) => ProducerPublishOutcome::PreservationFailed {
                    job_id: start_snapshot_for_task.job_id,
                    recording_id: start_snapshot_for_task.recording_id,
                    incarnation: start_snapshot_for_task.incarnation,
                    field: start_snapshot_for_task.target_field,
                    conflict_reason: "task_panic".into(),
                    error: format!("publish worker panicked: {join_err}"),
                },
            }
        };
        if matches!(&outcome, ProducerPublishOutcome::Applied { .. }) {
            coordinator.notify_content_committed(&start_snapshot_for_task.recording_id.to_string());
        }
        // PreservationFailed → bounded process-owned retry memory ONLY for
        // retryable failures (#9.1). Terminal lifecycle refusals ("not_active",
        // "incarnation") MUST NOT enter retry_drafts.
        if let ProducerPublishOutcome::PreservationFailed {
            job_id,
            recording_id,
            incarnation,
            field,
            conflict_reason,
            error,
        } = &outcome
        {
            if ProducerPublishOutcome::is_terminal_lifecycle_reason(conflict_reason) {
                tracing::info!(
                    recording_id = %recording_id,
                    job_id = %job_id,
                    conflict_reason = %conflict_reason,
                    "skipping retry memory for terminal transcript lifecycle refusal"
                );
            } else {
                match coordinator.store_retry_draft(
                    *job_id,
                    *recording_id,
                    *incarnation,
                    *field,
                    "transcript",
                    &body_for_task,
                    &meta_json_for_task,
                    start_snapshot_for_task.captured_target_generation,
                    &start_snapshot_for_task.captured_inputs_json,
                    &start_snapshot_for_task.provider_name,
                    &start_snapshot_for_task.model_name,
                    conflict_reason,
                    error,
                ) {
                    Ok(()) => {
                        tracing::warn!(
                            recording_id = %recording_id,
                            job_id = %job_id,
                            "transcript preserved in process retry memory"
                        );
                    }
                    Err(capacity_err) => {
                        tracing::error!(
                            recording_id = %recording_id,
                            job_id = %job_id,
                            error = %capacity_err,
                            "transcript could not be preserved: retry memory at capacity"
                        );
                    }
                }
            }
        }
        outcome
    });

    match publish_handle.await {
        Ok(outcome) => outcome,
        Err(join_err) => ProducerPublishOutcome::PreservationFailed {
            job_id: start_snapshot.job_id,
            recording_id: start_snapshot.recording_id,
            incarnation: start_snapshot.incarnation,
            field: start_snapshot.target_field,
            conflict_reason: "publish_task_panic".into(),
            error: format!("publish task panicked: {join_err}"),
        },
    }
}

/// Outcome of [`retry_empty_first_pass_with_beam_search`].
#[derive(Debug)]
enum BeamSearchRetryOutcome {
    /// The first pass produced text — nothing to retry; the caller keeps its
    /// own transcript/display text.
    NotNeeded,
    /// The retry was due but the caller's cancel token had already fired —
    /// route like the other stage-boundary checkpoints (db-only failure
    /// mark, `failed` progress event, `AppError::Cancelled`).
    CancelledBeforeRetry,
    /// The retry produced text — continue down the normal path with the
    /// retry's transcript, exactly as a first-pass success would.
    Rescued {
        transcript: Transcript,
        display_text: String,
    },
    /// The retry also produced no text — the caller must mark the recording
    /// Failed rather than storing an empty transcript as Completed. Carries
    /// the retry's provider/segment count for the PHI-safe failure log.
    StillEmpty { provider: String, segments: usize },
}

/// Guard + single beam-search retry for a first-pass transcription whose
/// text collapsed to empty: decides whether to retry, with which decode
/// params, and classifies the retry's result.
///
/// WHY THE BEAM-SEARCH RETRY: whisper.cpp 1.8.3 collapses low-energy (but
/// valid) audio into a full repetition loop; the anti-hallucination filters
/// in the caller then drop every segment and the empty-text guard fires
/// even though the recording contains real speech. whisper-rs 0.16.0 is the
/// latest release and still bundles 1.8.3, so a version bump is not
/// available. One beam-search pass (best_of=5) with cross-segment context
/// enabled (no_context=false) decodes such recordings correctly — retry
/// once before failing, and report [`BeamSearchRetryOutcome::StillEmpty`]
/// only when the retry also produces no text.
///
/// Extracted from `transcribe_recording_inner`'s empty-text guard (which
/// needs a Tauri runtime and a DB) so the retry decision is unit-testable
/// against a fake [`medical_core::traits::SttProvider`] — see
/// [`retry_tests`]. Provider errors propagate as-is so the caller keeps its
/// EndpointOffline routing.
/// Compute `(peak, rms)` amplitude stats for PCM samples, treating non-finite
/// samples (`NaN`/`Inf`) as `0.0` so corrupt float32 WAVs cannot poison `rms`
/// to `NaN` and bypass silence/hallucination checks.
fn compute_signal_stats(samples: &[f32]) -> (f32, f32) {
    if samples.is_empty() {
        return (0.0, 0.0);
    }
    let mut peak = 0.0f32;
    let mut sum_sq = 0.0f64;
    for &raw in samples {
        let s = if raw.is_finite() { raw } else { 0.0 };
        let abs = s.abs();
        if abs > peak {
            peak = abs;
        }
        sum_sq += (s as f64) * (s as f64);
    }
    let rms = (sum_sq / samples.len() as f64).sqrt() as f32;
    (peak, rms)
}

/// True when `rms` represents an effectively silent or corrupt/non-finite
/// audio source (below -60 dBFS, ~0.001, or `NaN`/`Inf`).
fn is_silent_rms(rms: f32) -> bool {
    !rms.is_finite() || rms < 0.001
}

/// True when a Whisper transcript from a silent source is a repeated-phrase
/// hallucination (must be checked BEFORE `filter_segment_repetitions` and
/// `filter_cross_segment_repetitions`, which otherwise collapse or empty the
/// repetition loop and defeat the guard).
fn is_silent_whisper_hallucination(transcript: &Transcript, rms: f32) -> bool {
    !is_cohere_transcript(transcript)
        && is_silent_rms(rms)
        && is_repeated_phrase_hallucination(&transcript.text)
}

/// Parse a neutral 1-based `"Speaker N"` label into a 0-based speaker cluster
/// index for [`PrecomputedSpeakerTurn`].
fn parse_speaker_label_index(label: &str) -> Option<usize> {
    let rest = label.trim().strip_prefix("Speaker ")?;
    let one_based = rest.trim().parse::<usize>().ok()?;
    one_based.checked_sub(1)
}

/// Extract reusable [`PrecomputedDiarization`] turns from a first-pass
/// [`Transcript`] that already ran diarization cleanly, so a beam-search retry
/// never pays for ONNX diarization twice.
fn extract_precomputed_diarization_from_transcript(
    transcript: &Transcript,
) -> Option<PrecomputedDiarization> {
    let attempted = transcript
        .metadata
        .get("diarization_attempted")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    if !attempted {
        return None;
    }
    if transcript
        .metadata
        .get("diarization_failed")
        .is_some_and(|v| !v.is_null())
    {
        return None;
    }
    // Prefer the exact raw acoustic diarization output (preserving both
    // `turns` and `exclusive_turns` even if pass-1 Whisper collapsed to empty
    // or unreliable segments).
    if let Some(raw_val) = transcript.metadata.get("diarization_raw")
        && !raw_val.is_null()
        && let Ok(raw) = serde_json::from_value::<PrecomputedDiarization>(raw_val.clone())
        && !raw.turns.is_empty()
    {
        return Some(raw);
    }
    let mut turns = Vec::new();
    for seg in &transcript.segments {
        if let Some(label) = seg.speaker.as_deref()
            && let Some(speaker_id) = parse_speaker_label_index(label)
            && seg.start.is_finite()
            && seg.end.is_finite()
            && seg.end > seg.start
        {
            turns.push(PrecomputedSpeakerTurn {
                speaker_id,
                start: seg.start,
                end: seg.end,
            });
        }
    }
    if turns.is_empty() {
        return None;
    }
    let engine = transcript
        .metadata
        .get("diarization_engine")
        .and_then(|v| v.as_str())
        .unwrap_or("pyannote-3.0")
        .to_string();
    Some(PrecomputedDiarization {
        turns,
        exclusive_turns: None,
        engine,
    })
}

/// Apply opt-in Phase P5 local-LLM diarization refinement:
/// 1. `refine_turn_seams` (TPST verbatim-verified boundary cleanup) when `run_seam_refine` is true.
/// 2. `infer_clinical_roles` (strictly conservative `"Clinician"` / `"Patient"` relabeling)
///    when `run_role_labels` is true.
///
/// Returns `(segments, any_change_applied)`. On any provider error, malformed
/// response, ambiguity, or verbatim violation, the underlying helpers return
/// the original segments untouched.
async fn apply_opt_in_diarization_refinement(
    provider: &dyn medical_core::traits::AiProvider,
    model: &str,
    segments: Vec<TranscriptSegment>,
    run_seam_refine: bool,
    run_role_labels: bool,
    cancel: &CancellationToken,
) -> (Vec<TranscriptSegment>, bool) {
    use medical_processing::diar_refine::{
        RoleTaggingConfig, RoleTaggingOutcome, SeamRefinementConfig, SeamRefinementOutcome,
        infer_clinical_roles_cancellable, refine_turn_seams_cancellable,
    };

    let mut current = segments;
    let mut changed = false;

    if run_seam_refine {
        let cfg = SeamRefinementConfig::new(model);
        let res = refine_turn_seams_cancellable(provider, current, &cfg, cancel).await;
        if res.outcome == SeamRefinementOutcome::Cancelled || cancel.is_cancelled() {
            return (res.segments, false);
        }
        if res.outcome == SeamRefinementOutcome::Applied {
            changed = true;
        }
        current = res.segments;
    }

    if run_role_labels && !cancel.is_cancelled() {
        let cfg = RoleTaggingConfig::new(model);
        let res = infer_clinical_roles_cancellable(provider, current, &cfg, cancel).await;
        if res.outcome == RoleTaggingOutcome::Cancelled || cancel.is_cancelled() {
            return (res.segments, false);
        }
        if res.outcome == RoleTaggingOutcome::Applied {
            changed = true;
        }
        current = res.segments;
    }

    (current, changed)
}

/// Run `stt.transcribe(...)` under a PHI-safe wait observer that emits
/// `transcription-stage` `"waiting"` whenever a remote STT server responds
/// with `429`/`503` and enters busy backoff, restoring `"transcribing"` if
/// transcription proceeds after waiting.
async fn transcribe_with_wait_stage<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    recording_id: &str,
    stt: &Arc<dyn medical_core::traits::SttProvider + Send + Sync>,
    audio: AudioData,
    config: SttConfig,
    token: CancellationToken,
) -> AppResult<Transcript> {
    let emitted_waiting = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let emitted_flag = Arc::clone(&emitted_waiting);
    let app_for_wait = app.clone();
    let rec_id_for_wait = recording_id.to_string();
    let observer = Arc::new(move |_ev: medical_stt_providers::client::SttWaitEvent| {
        emitted_flag.store(true, std::sync::atomic::Ordering::Relaxed);
        emit_transcription_stage_only(&app_for_wait, &rec_id_for_wait, "waiting");
    });

    let res = medical_stt_providers::client::with_stt_wait_observer(
        observer,
        stt.transcribe(audio, config, token),
    )
    .await;

    if res.is_ok() && emitted_waiting.load(std::sync::atomic::Ordering::Relaxed) {
        emit_transcription_stage_only(app, recording_id, "transcribing");
    }
    res
}

async fn retry_empty_first_pass_with_beam_search(
    stt: &Arc<dyn medical_core::traits::SttProvider + Send + Sync>,
    audio: &AudioData,
    config: &SttConfig,
    token: &CancellationToken,
    first_pass: &Transcript,
    first_pass_display: &str,
    rms: f32,
) -> AppResult<BeamSearchRetryOutcome> {
    if !first_pass_display.trim().is_empty() {
        return Ok(BeamSearchRetryOutcome::NotNeeded);
    }

    if is_cohere_transcript(first_pass) || is_silent_rms(rms) {
        return Ok(BeamSearchRetryOutcome::StillEmpty {
            provider: first_pass.provider.clone(),
            segments: first_pass.segments.len(),
        });
    }
    // PHI guardrail: log structural metadata only — never transcript
    // content.
    tracing::warn!(
        provider = %first_pass.provider,
        segments = first_pass.segments.len(),
        text_len = first_pass.text.len(),
        "transcription retried with beam search after empty first pass"
    );

    // Checkpoint: bail before the retry STT call if cancelled. The caller's
    // `token` is the cancel token when one was passed and a fresh (never
    // cancelled) default otherwise, so checking it directly is equivalent
    // to the Option-wrapped check the other checkpoints use.
    if token.is_cancelled() {
        return Ok(BeamSearchRetryOutcome::CancelledBeforeRetry);
    }

    // Reuse precomputed diarization (from live streaming P4 or extracted from
    // pass 1) so beam-search retry never re-runs ONNX diarization.
    let reused_precomputed = config.precomputed_diarization.clone().or_else(|| {
        config
            .diarize
            .then(|| extract_precomputed_diarization_from_transcript(first_pass))
            .flatten()
    });
    let retry_config = SttConfig {
        best_of: Some(5),
        no_context: Some(false),
        precomputed_diarization: reused_precomputed,
        ..config.clone()
    };
    let mut retried = stt
        .transcribe(audio.clone(), retry_config, token.clone())
        .await?;

    // Defensive raw silence-hallucination guard on retry output too.
    if is_silent_whisper_hallucination(&retried, rms) {
        return Ok(BeamSearchRetryOutcome::StillEmpty {
            provider: retried.provider,
            segments: retried.segments.len(),
        });
    }

    // Identical post-processing to the first pass.
    filter_segment_repetitions(&mut retried);
    filter_cross_segment_repetitions(&mut retried);
    let retried_display = format_transcript_with_speakers(&retried);

    if retried_display.trim().is_empty() {
        Ok(BeamSearchRetryOutcome::StillEmpty {
            provider: retried.provider,
            segments: retried.segments.len(),
        })
    } else {
        Ok(BeamSearchRetryOutcome::Rescued {
            transcript: retried,
            display_text: retried_display,
        })
    }
}

/// Outcome of the (optional) speaker-diarization stage, reconstructed from
/// the provider's transcript metadata. Distinguishes the states a user who
/// explicitly enabled diarization must not have silently conflated:
///
/// - `NotRequested` — diarize is off (default); nothing to report.
/// - `Skipped` — requested, but the provider never attempted a run because
///   the pyannote models are absent (`diarization_attempted == false` and no
///   `diarization_failed`). Degrades to unlabeled text; surfaced as
///   `diarization-warning`.
/// - `Failed` — requested and errored/panicked or could not align words.
///   The providers deliberately swallow the error so the transcription
///   still completes, but report it via metadata `diarization_failed`.
///   Surfaced as `diarization-failed`.
/// - `SucceededNoSpeakers` — attempted, did NOT fail, and no segment got a
///   speaker label: the diarizer produced zero speaker turns (note: normal
///   1-speaker recordings emit `"Speaker 1"` and classify as `Succeeded`;
///   zero turns occurs only on very short/unattributable audio). NOT a failure.
/// - `Succeeded` — at least one segment carries a speaker label.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum DiarizationOutcome {
    NotRequested,
    Skipped,
    Failed(String),
    SucceededNoSpeakers,
    Succeeded,
}

/// Classify the diarization outcome from the transcript the provider
/// returned. Pure function over (metadata, segments) so it is directly
/// unit-testable without a Tauri runtime.
pub(crate) fn diarization_outcome(
    transcript: &medical_core::types::stt::Transcript,
    diarize_requested: bool,
) -> DiarizationOutcome {
    if !diarize_requested {
        return DiarizationOutcome::NotRequested;
    }
    // Check explicit failure BEFORE `!attempted`: a provider that reports a
    // failure (e.g. `word_alignment_incomplete` or init error before turning
    // `diarization_attempted` true) must surface as `Failed`, never `Skipped`
    // (`models_unavailable`).
    if let Some(reason) = transcript
        .metadata
        .get("diarization_failed")
        .filter(|v| !v.is_null())
    {
        let reason = match reason.as_str() {
            Some(s) => s.to_string(),
            None => reason.to_string(),
        };
        return DiarizationOutcome::Failed(reason);
    }
    // Attempted: models were present and the provider invoked the diarizer.
    let attempted = transcript
        .metadata
        .get("diarization_attempted")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    if !attempted {
        return DiarizationOutcome::Skipped;
    }
    // Attempted and not failed — did any segment get a label?
    if transcript.segments.iter().any(|s| s.speaker.is_some()) {
        DiarizationOutcome::Succeeded
    } else {
        DiarizationOutcome::SucceededNoSpeakers
    }
}

/// Surface diarization problems to the user: a requested-but-skipped run
/// emits `diarization-warning`, a failed run emits `diarization-failed` (see
/// [`diarization_outcome`] for the state definitions). Called once after
/// filtering and any beam-search retry settle on the final transcript.
fn emit_diarization_outcome_warnings(
    app: &tauri::AppHandle,
    recording_id: &str,
    outcome: &DiarizationOutcome,
) {
    match outcome {
        DiarizationOutcome::NotRequested | DiarizationOutcome::Succeeded => {}
        DiarizationOutcome::Skipped => {
            tracing::warn!(
                recording_id = %recording_id,
                "Diarization requested but skipped (models missing) — emitting diarization-warning"
            );
            let _ = app.emit("diarization-warning", recording_id);
        }
        DiarizationOutcome::Failed(_) => {
            // PHI guardrail: log ONLY the bounded reason code — never the raw
            // provider error string (which can embed paths/stderr/PHI).
            tracing::error!(
                recording_id = %recording_id,
                reason_code = outcome.reason_code().unwrap_or("unknown"),
                "Diarization could not produce reliable labels — emitting diarization-failed"
            );
            let _ = app.emit("diarization-failed", recording_id);
        }
        DiarizationOutcome::SucceededNoSpeakers => {
            // Attempted, did not fail, and every segment is unlabeled (zero
            // diarizer turns — normal 1-speaker recordings emit "Speaker 1").
            tracing::info!(
                recording_id = %recording_id,
                "Diarization ran but produced no speaker turns — no labels"
            );
        }
    }
}

pub(crate) const REASON_MODELS_UNAVAILABLE: &str = "models_unavailable";
pub(crate) const REASON_PROVIDER_ERROR: &str = "provider_error";

impl DiarizationOutcome {
    /// Map to frontend string value. Backend MUST NEVER return "unknown".
    pub(crate) fn to_frontend_string(
        &self,
        transcript: &medical_core::types::stt::Transcript,
    ) -> &'static str {
        match self {
            DiarizationOutcome::NotRequested => "off",
            DiarizationOutcome::Skipped => "skipped",
            DiarizationOutcome::Failed(_) => "failed",
            DiarizationOutcome::SucceededNoSpeakers => "completed-with-unassigned",
            DiarizationOutcome::Succeeded => {
                if transcript.segments.iter().all(|s| s.speaker.is_some()) {
                    "completed"
                } else {
                    "completed-with-unassigned"
                }
            }
        }
    }

    /// Bounded reason code for skipped/failed outcomes.
    pub(crate) fn reason_code(&self) -> Option<&'static str> {
        match self {
            DiarizationOutcome::NotRequested => None,
            DiarizationOutcome::Skipped => Some(REASON_MODELS_UNAVAILABLE),
            DiarizationOutcome::Failed(reason) if reason == "word_alignment_incomplete" => {
                Some("word_alignment_incomplete")
            }
            DiarizationOutcome::Failed(_) => Some(REASON_PROVIDER_ERROR),
            DiarizationOutcome::SucceededNoSpeakers => None,
            DiarizationOutcome::Succeeded => None,
        }
    }

    /// The exact JSON value persisted as `diarization_reason`: the bounded
    /// code when one applies, JSON null otherwise. Always emitting the key
    /// (never omitting it) is what stops a stale reason from surviving a
    /// retranscription that resolved the earlier skip/failure.
    pub(crate) fn reason_json(&self) -> serde_json::Value {
        match self.reason_code() {
            Some(code) => serde_json::Value::String(code.to_string()),
            None => serde_json::Value::Null,
        }
    }
}

#[cfg(test)]
mod capture_wait_tests {
    use super::*;
    use medical_core::types::recording::Recording;
    use medical_db::audio_artifacts::{AudioObligation, AudioPlacement};

    struct Fixture {
        rt: tokio::runtime::Runtime,
        dir: tempfile::TempDir,
        db: Arc<medical_db::Database>,
        rec: Recording,
        cancel: CancellationToken,
    }

    impl Fixture {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let db = Arc::new(medical_db::Database::open_in_memory().unwrap());
            let rec = Recording::new("stop.wav", dir.path().join("stop.wav"));
            RecordingsRepo::insert(&db.conn().unwrap(), &rec).unwrap();
            Self {
                rt: tokio::runtime::Builder::new_current_thread()
                    .enable_time()
                    .build()
                    .unwrap(),
                dir,
                db,
                rec,
                cancel: CancellationToken::new(),
            }
        }

        fn mutation(&self) -> medical_db::ownership::ArtifactLease {
            try_acquire_artifact_guard(self.dir.path(), ArtifactAccess::Mutation).unwrap()
        }

        // Pause the current-thread runtime only after a real Busy, not after an
        // arbitrary sleep. The writer and mock guard stay in synchronous code.
        fn load_after_busy(
            &self,
            poll: Duration,
            after_busy: impl FnOnce(),
        ) -> AppResult<AudioData> {
            let (tx, rx) = tokio::sync::oneshot::channel();
            let mut load = std::pin::pin!(load_audio_data_guarded_with_retry(
                &self.db,
                self.dir.path(),
                &self.rec,
                &self.cancel,
                Duration::from_secs(30),
                poll,
                || tx.send(()).unwrap(),
            ));
            self.rt.block_on(async {
                tokio::select! {
                    biased;
                    result = rx => result.expect("first Busy"),
                    result = &mut load => panic!("load returned before deferring: {result:?}"),
                    _ = tokio::time::sleep(Duration::from_secs(5)) => panic!("no Busy observed"),
                }
            });
            after_busy();
            self.rt.block_on(async {
                tokio::time::timeout(Duration::from_secs(3), load)
                    .await
                    .expect("load stalled")
            })
        }
    }

    #[test]
    fn capture_wait_loads_finalized_wav_and_checks_digest() {
        let _mock = crate::testutil::KeychainMockGuard::fixed_db_key([0xCC; 32]);
        let samples = [0.0_f32, -0.25, 0.5, 1.0];
        for (tamper, relocate) in [(false, false), (true, false), (false, true)] {
            let f = Fixture::new();
            let mutation = f.mutation();
            let path = &f.rec.audio_path;
            let spec = hound::WavSpec {
                channels: 1,
                sample_rate: 16_000,
                bits_per_sample: 32,
                sample_format: hound::SampleFormat::Float,
            };
            let mut writer = hound::WavWriter::create(path, spec).unwrap();
            for sample in samples {
                writer.write_sample(sample).unwrap();
            }
            writer.finalize().unwrap();
            let id = f.rec.id;
            let category = EvidenceCategory::LocalCapture;
            let generation = {
                let conn = f.db.conn().unwrap();
                let reservation = AudioArtifactsRepo::reserve(
                    &conn,
                    &id,
                    AudioObligation::Required,
                    AudioPlacement::RequiredHere,
                    category,
                    None,
                )
                .unwrap();
                AudioArtifactsRepo::publish_binding(
                    &conn,
                    &id,
                    path,
                    Some(path.metadata().unwrap().len()),
                    &reservation.generation,
                    category,
                    None,
                )
                .unwrap()
            };
            let result = f.load_after_busy(Duration::from_millis(10), || {
                medical_security::file_crypto::encrypt_file_in_place(path).unwrap();
                assert!(crate::commands::audio::verify_and_finalize_local(
                    &f.db.conn().unwrap(),
                    id,
                    path,
                    &generation,
                    category,
                ));
                if tamper {
                    let mut bytes = std::fs::read(path).unwrap();
                    *bytes.last_mut().unwrap() ^= 1;
                    std::fs::write(path, bytes).unwrap();
                }
                if relocate {
                    let moved = f.dir.path().join("moved.wav");
                    std::fs::rename(path, &moved).unwrap();
                    let conn = f.db.conn().unwrap();
                    let generation = AudioArtifactsRepo::relocate_binding(
                        &conn,
                        &id,
                        &moved,
                        Some(moved.metadata().unwrap().len()),
                        EvidenceCategory::Relocation,
                    )
                    .unwrap();
                    assert!(crate::commands::audio::verify_and_finalize_local(
                        &conn,
                        id,
                        &moved,
                        &generation,
                        EvidenceCategory::Relocation,
                    ));
                }
                drop(mutation);
            });
            if tamper {
                assert!(matches!(result, Err(AppError::Processing { message, .. })
                    if message.contains("ciphertext digest mismatch")));
            } else {
                let audio = result.unwrap();
                assert_eq!(audio.samples, samples);
                assert_eq!(audio.sample_rate, spec.sample_rate);
                assert_eq!(audio.channels, spec.channels);
            }
        }
    }

    #[test]
    fn capture_wait_reports_busy_at_deadline() {
        let f = Fixture::new();
        let _mutation = f.mutation();
        let budget = Duration::from_millis(80);
        let start = std::time::Instant::now();
        let result = f.rt.block_on(async {
            let load = load_audio_data_guarded_with_retry(
                &f.db,
                f.dir.path(),
                &f.rec,
                &f.cancel,
                budget,
                Duration::from_millis(10),
                || {},
            );
            tokio::time::timeout(Duration::from_secs(3), load)
                .await
                .expect("load stalled")
        });
        assert!(start.elapsed() >= budget);
        assert!(matches!(result, Err(AppError::Audio { message, .. })
            if message == "Audio files are temporarily busy with maintenance — please try again in a moment."));
    }

    #[test]
    fn capture_wait_cancellation_interrupts_long_poll() {
        let f = Fixture::new();
        let _mutation = f.mutation();
        let result = f.load_after_busy(Duration::from_secs(15), || f.cancel.cancel());
        assert!(matches!(result, Err(AppError::Cancelled)));
    }

    #[test]
    fn capture_wait_rejects_recording_trashed_while_busy() {
        let f = Fixture::new();
        let mutation = f.mutation();
        let result = f.load_after_busy(Duration::from_millis(10), || {
            RecordingsRepo::soft_delete(&f.db.conn().unwrap(), &f.rec.id).unwrap();
            drop(mutation);
        });
        assert!(
            matches!(result, Err(AppError::Database { message, .. }) if message.contains("is deleted"))
        );
    }
}

#[cfg(test)]
mod format_tests {
    use medical_core::types::stt::{Transcript, TranscriptSegment};

    fn make_transcript(segments: Vec<TranscriptSegment>) -> Transcript {
        let text = segments
            .iter()
            .map(|s| s.text.as_str())
            .collect::<Vec<_>>()
            .join(" ");
        Transcript {
            text,
            segments,
            language: None,
            duration_seconds: None,
            provider: "test".into(),
            metadata: serde_json::json!({}),
        }
    }

    fn seg(text: &str, speaker: Option<&str>) -> TranscriptSegment {
        TranscriptSegment {
            text: text.into(),
            start: 0.0,
            end: 1.0,
            speaker: speaker.map(Into::into),
            confidence: None,
        }
    }

    #[test]
    fn incomplete_alignment_never_recommends_downloading_models() {
        let transcript = medical_core::types::Transcript {
            text: "synthetic".into(),
            segments: vec![],
            language: None,
            duration_seconds: None,
            provider: "remote".into(),
            metadata: serde_json::json!({"diarization_attempted":false,"diarization_failed":"word_alignment_incomplete"}),
        };
        let outcome = super::diarization_outcome(&transcript, true);
        assert_eq!(outcome.reason_code(), Some("word_alignment_incomplete"));
        assert_ne!(outcome, super::DiarizationOutcome::Skipped);
    }

    #[test]
    fn no_speakers_returns_raw_text() {
        let t = make_transcript(vec![seg("Hello", None), seg("World", None)]);
        assert_eq!(super::format_transcript_with_speakers(&t), "Hello World");
    }

    // ── Slice 2c: diarization outcome → metadata string mapping ──────────

    #[test]
    fn outcome_not_requested_maps_to_off() {
        let t = make_transcript(vec![]);
        let outcome = super::diarization_outcome(&t, false);
        assert_eq!(outcome.to_frontend_string(&t), "off");
    }

    #[test]
    fn outcome_skipped_maps_to_skipped_not_failed() {
        // The exact defect this workstream eliminates: "requested but did
        // not run" must never be conflated with "attempted and errored".
        let mut t = make_transcript(vec![seg("Hi", None)]);
        t.metadata = serde_json::json!({"diarization_attempted": false});
        let outcome = super::diarization_outcome(&t, true);
        assert_eq!(outcome, super::DiarizationOutcome::Skipped);
        assert_eq!(outcome.to_frontend_string(&t), "skipped");
        assert_ne!(outcome.to_frontend_string(&t), "failed");
    }

    #[test]
    fn outcome_failed_maps_to_failed() {
        let mut t = make_transcript(vec![seg("Hi", None)]);
        t.metadata =
            serde_json::json!({"diarization_attempted": true, "diarization_failed": "synthetic"});
        let outcome = super::diarization_outcome(&t, true);
        assert_eq!(outcome.to_frontend_string(&t), "failed");
    }

    #[test]
    fn outcome_succeeded_no_speakers_maps_to_completed_with_unassigned() {
        let mut t = make_transcript(vec![seg("Hi", None)]);
        t.metadata = serde_json::json!({"diarization_attempted": true});
        let outcome = super::diarization_outcome(&t, true);
        assert_eq!(outcome.to_frontend_string(&t), "completed-with-unassigned");
    }

    #[test]
    fn outcome_succeeded_all_labeled_maps_to_completed() {
        let mut t = make_transcript(vec![
            seg("Hello", Some("Speaker 1")),
            seg("there", Some("Speaker 2")),
        ]);
        t.metadata = serde_json::json!({"diarization_attempted": true});
        let outcome = super::diarization_outcome(&t, true);
        assert_eq!(outcome.to_frontend_string(&t), "completed");
    }

    #[test]
    fn outcome_succeeded_partial_labels_maps_to_completed_with_unassigned() {
        let mut t = make_transcript(vec![seg("Hello", Some("Speaker 1")), seg("Hi", None)]);
        t.metadata = serde_json::json!({"diarization_attempted": true});
        let outcome = super::diarization_outcome(&t, true);
        assert_eq!(outcome.to_frontend_string(&t), "completed-with-unassigned");
    }

    #[test]
    fn outcome_diarize_off_ignores_stale_speaker_labels() {
        // The outcome reflects THIS run's requested options: a diarize-off
        // run classifies as "off" even if segments carry stale labels from a
        // prior run — settings at read time never rewrite history.
        let mut t = make_transcript(vec![seg("Hi", Some("Speaker 1"))]);
        t.metadata = serde_json::json!({"diarization_attempted": true});
        let outcome = super::diarization_outcome(&t, false);
        assert_eq!(outcome, super::DiarizationOutcome::NotRequested);
        assert_eq!(outcome.to_frontend_string(&t), "off");
    }

    #[test]
    fn outcome_never_maps_to_unknown() {
        // "unknown" is a frontend-only sentinel for legacy rows with absent
        // metadata — the backend must never write it.
        let cases: Vec<(super::DiarizationOutcome, Transcript)> = vec![
            (
                super::DiarizationOutcome::NotRequested,
                make_transcript(vec![seg("a", None)]),
            ),
            (
                super::DiarizationOutcome::Skipped,
                make_transcript(vec![seg("a", None)]),
            ),
            (
                super::DiarizationOutcome::Failed("synthetic".into()),
                make_transcript(vec![seg("a", None)]),
            ),
            (
                super::DiarizationOutcome::SucceededNoSpeakers,
                make_transcript(vec![seg("a", None)]),
            ),
            (
                super::DiarizationOutcome::Succeeded,
                make_transcript(vec![seg("a", Some("Speaker 1"))]),
            ),
        ];
        for (outcome, t) in cases {
            assert_ne!(
                outcome.to_frontend_string(&t),
                "unknown",
                "backend must never write 'unknown' (got {:?})",
                outcome
            );
        }
    }

    #[test]
    fn reason_codes_are_bounded_identifiers_only() {
        // Skipped/failed carry a reason ONLY as a short stable identifier —
        // never raw provider error text, stderr, or file paths (those leak
        // paths and can carry PHI). Everything else has no reason.
        let path_like_error = format!(
            "/Users/{}/models/pyannote/segmentation-3.0.onnx: permission denied",
            "synthetic_user"
        );
        let failed = super::DiarizationOutcome::Failed(path_like_error);
        let code = failed.reason_code().expect("failed must carry a reason");
        assert_eq!(code, "provider_error");
        assert!(
            !code.contains('/') && !code.contains(':'),
            "reason code must not contain path fragments"
        );

        let skipped = super::DiarizationOutcome::Skipped;
        assert_eq!(skipped.reason_code(), Some("models_unavailable"));

        // The persisted JSON: a code when one applies, JSON null otherwise —
        // never an empty string, so the key is always meaningfully present.
        assert_eq!(
            skipped.reason_json(),
            serde_json::json!("models_unavailable")
        );
        assert_eq!(failed.reason_json(), serde_json::json!("provider_error"));
        for outcome in [
            super::DiarizationOutcome::NotRequested,
            super::DiarizationOutcome::SucceededNoSpeakers,
            super::DiarizationOutcome::Succeeded,
        ] {
            assert_eq!(
                outcome.reason_json(),
                serde_json::Value::Null,
                "reason JSON must be null for {:?}",
                outcome
            );
        }

        for outcome in [
            super::DiarizationOutcome::NotRequested,
            super::DiarizationOutcome::SucceededNoSpeakers,
            super::DiarizationOutcome::Succeeded,
        ] {
            assert_eq!(outcome.reason_code(), None, "no reason for {:?}", outcome);
        }

        // Bounded-set shape: every code the enum can emit is a short ASCII
        // identifier. A raw message can never satisfy this.
        for outcome in [
            super::DiarizationOutcome::NotRequested,
            super::DiarizationOutcome::Skipped,
            super::DiarizationOutcome::Failed("any synthetic error".into()),
            super::DiarizationOutcome::SucceededNoSpeakers,
            super::DiarizationOutcome::Succeeded,
        ] {
            if let Some(code) = outcome.reason_code() {
                assert!(
                    code.len() <= 32 && code.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'),
                    "reason code {code:?} must be a short identifier"
                );
            }
        }
    }

    #[test]
    fn all_labeled_groups_by_speaker() {
        let t = make_transcript(vec![
            seg("Hi", Some("Speaker 1")),
            seg("there", Some("Speaker 1")),
            seg("Hello", Some("Speaker 2")),
        ]);
        let result = super::format_transcript_with_speakers(&t);
        // Each segment gets its own SRT-style block with timestamp + speaker.
        // B3: labels are 1-based and pass through UNCHANGED from merge.rs
        // ("Speaker 1"/"Speaker 2") — stored text must match the rich view.
        assert!(
            result.contains("[Speaker 1]"),
            "first speaker; got: {result}"
        );
        assert!(
            result.contains("[Speaker 2]"),
            "second speaker; got: {result}"
        );
        assert!(
            !result.contains("[Speaker 0]"),
            "no 0-based labels; got: {result}"
        );
        assert!(result.contains("Hi"), "first text; got: {result}");
        assert!(result.contains("Hello"), "third text; got: {result}");
        assert!(result.contains("-->"), "timestamps present; got: {result}");
    }

    #[test]
    fn unlabeled_segments_included_not_dropped() {
        let t = make_transcript(vec![
            seg("Doctor speaking", Some("Speaker 1")),
            seg("mm-hmm", None), // unlabeled — must NOT be dropped
            seg("I see", Some("Speaker 2")),
        ]);
        let result = super::format_transcript_with_speakers(&t);
        assert!(
            result.contains("mm-hmm"),
            "unlabeled segment must appear in output; got: {result}"
        );
        assert!(result.contains("[Speaker 1]"));
        assert!(result.contains("[Speaker 2]"));
        assert!(
            result.contains(medical_processing::transcript_markers::SPEAKER_UNASSIGNED_MARKER),
            "unlabeled segment must carry the unassigned marker; got: {result}"
        );
    }

    #[test]
    fn unlabeled_before_first_speaker_marked_unassigned() {
        let t = make_transcript(vec![
            seg("Background noise", None),
            seg("Hello", Some("Speaker 1")),
        ]);
        let result = super::format_transcript_with_speakers(&t);
        assert!(
            result.contains("Background noise"),
            "unlabeled prefix must appear in output; got: {result}"
        );
        assert!(
            result.contains("[Speaker 1]"),
            "labeled segment follows; got: {result}"
        );
        assert!(
            result.contains(medical_processing::transcript_markers::SPEAKER_UNASSIGNED_MARKER),
            "unlabeled prefix must carry the unassigned marker; got: {result}"
        );
    }

    /// Review contract line A (transcript-render-2026-09-13): given
    /// Speaker 1 → null → Speaker 2, every representation must retain a
    /// separate unassigned middle span — no last-speaker inheritance, no
    /// dropped words. This pins the formatter's EXACT output bytes so the
    /// persisted format cannot drift from what TranscriptView parses and
    /// what the prompt legend describes.
    #[test]
    fn unassigned_middle_span_marked_not_inherited_exact_output() {
        let t = make_transcript(vec![
            seg("Alpha", Some("Speaker 1")),
            seg("Gap", None),
            seg("Beta", Some("Speaker 2")),
        ]);
        let result = super::format_transcript_with_speakers(&t);
        let expected = format!(
            "00:00:00,000 --> 00:00:01,000 [Speaker 1] \nAlpha\n\n\
             00:00:00,000 --> 00:00:01,000 {} \nGap\n\n\
             00:00:00,000 --> 00:00:01,000 [Speaker 2] \nBeta",
            medical_processing::transcript_markers::SPEAKER_UNASSIGNED_MARKER
        );
        assert_eq!(result, expected);
    }

    /// The stored format must keep the three spans as separate blocks in
    /// reading order — the marker block must never merge into a neighbor.
    #[test]
    fn unassigned_middle_span_stays_a_separate_block_in_reading_order() {
        let t = make_transcript(vec![
            seg("Alpha", Some("Speaker 1")),
            seg("Gap", None),
            seg("Beta", Some("Speaker 2")),
        ]);
        let result = super::format_transcript_with_speakers(&t);
        let blocks: Vec<&str> = result.split("\n\n").collect();
        assert_eq!(blocks.len(), 3, "three spans, three blocks; got: {result}");
        assert!(blocks[0].contains("[Speaker 1]"));
        assert!(
            blocks[1].contains(medical_processing::transcript_markers::SPEAKER_UNASSIGNED_MARKER)
        );
        assert!(blocks[2].contains("[Speaker 2]"));
        assert!(
            !blocks[1].contains("[Speaker 1]") && !blocks[1].contains("[Speaker 2]"),
            "marker block must not carry a real speaker label; got: {}",
            blocks[1]
        );
    }

    /// LEGACY RESIDUAL, deliberately NOT re-derived: recordings persisted
    /// before this change keep their stored text verbatim (hand edits must
    /// not be clobbered). This test documents that the formatter is not
    /// applied retroactively — re-derivation is a separate opt-in tool
    /// (ticketed, not built here).
    #[test]
    fn formatter_is_not_a_migration_stored_text_is_written_once() {
        // The formatter runs only at transcription time; nothing in this
        // module rewrites stored transcripts. What it writes is what lands:
        let t = make_transcript(vec![seg("Solo", None), seg("Two", None)]);
        assert_eq!(
            super::format_transcript_with_speakers(&t),
            "Solo Two",
            "all-null transcripts still take the raw-text path (no markers)"
        );
    }

    /// Fixture generator: writes the EXACT formatter output for a fixed
    /// synthetic segment set to the checked-in fixture consumed by the
    /// TranscriptView Vitest round-trip test (writer/reader symmetry,
    /// review contract line I). Run via
    /// `cargo test -p rust-medical-assistant regenerate_formatter_fixture -- --ignored`
    /// whenever the stored format changes intentionally; the equality
    /// test below fails first if the bytes drifted.
    #[test]
    #[ignore = "fixture generator — run explicitly to regenerate"]
    fn regenerate_formatter_fixture() {
        let t = make_transcript(vec![
            seg("Alpha turn.", Some("Speaker 1")),
            seg("Unattributable gap.", None),
            seg("Beta turn.", Some("Speaker 2")),
        ]);
        let out = super::format_transcript_with_speakers(&t);
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../src/lib/components/__fixtures__/formatter-speaker-unassigned.txt"
        );
        std::fs::write(path, out).expect("write fixture");
    }

    /// Writer/reader symmetry half 1: the checked-in fixture must equal the
    /// formatter's actual output byte-for-byte. If the stored format
    /// changes without regenerating the fixture, this fails BEFORE the
    /// frontend test can green-light a parser that never matches real
    /// formatter output.
    #[test]
    fn checked_in_fixture_equals_formatter_output() {
        let t = make_transcript(vec![
            seg("Alpha turn.", Some("Speaker 1")),
            seg("Unattributable gap.", None),
            seg("Beta turn.", Some("Speaker 2")),
        ]);
        let expected = super::format_transcript_with_speakers(&t);
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../src/lib/components/__fixtures__/formatter-speaker-unassigned.txt"
        );
        let fixture = std::fs::read_to_string(path)
            .unwrap_or_else(|e| panic!("fixture missing ({e}) — run regenerate_formatter_fixture"));
        assert_eq!(
            fixture, expected,
            "fixture drifted from formatter output — regenerate intentionally, never by hand"
        );
    }

    #[test]
    fn empty_segments_handled() {
        let t = make_transcript(vec![]);
        assert_eq!(super::format_transcript_with_speakers(&t), "");
    }

    /// B8 regression: a single-speaker collapse — diarization attempted,
    /// succeeded, but produced ZERO speaker turns (empty turns merge into
    /// unlabeled segments) — must produce NO speaker labels and NO brackets.
    #[test]
    fn single_speaker_collapse_yields_no_labels() {
        let t = make_transcript(vec![seg("Solo monologue", None), seg("part two", None)]);
        let result = super::format_transcript_with_speakers(&t);
        assert_eq!(result, "Solo monologue part two");
        assert!(!result.contains('['), "no labels expected; got: {result}");
    }

    /// B8 regression: an explicitly-requested diarization run that the
    /// provider skipped (models missing) classifies as Skipped.
    #[test]
    fn diarization_outcome_skipped_when_models_missing() {
        let t = make_transcript(vec![seg("Hi", None)]);
        assert_eq!(
            super::diarization_outcome(&t, true),
            super::DiarizationOutcome::Skipped
        );
    }

    /// B8 regression: an explicitly-requested run that errored mid-flight
    /// (provider swallowed the error, reported it via metadata) classifies
    /// as Failed and carries the reason.
    #[test]
    fn diarization_outcome_failed_when_provider_reports_failure() {
        let mut t = make_transcript(vec![seg("Hi", None)]);
        t.metadata = serde_json::json!({
            "diarization_attempted": true,
            "diarization_failed": "diarization failed: model corrupted",
        });
        assert_eq!(
            super::diarization_outcome(&t, true),
            super::DiarizationOutcome::Failed("diarization failed: model corrupted".to_string())
        );
    }

    /// B8 regression: an explicitly-requested run that attempted, did not
    /// fail, but found no speakers (single-speaker collapse) classifies as
    /// SucceededNoSpeakers — NOT Failed, NOT Skipped.
    #[test]
    fn diarization_outcome_single_speaker_collapse_is_not_a_failure() {
        let mut t = make_transcript(vec![seg("Solo", None)]);
        t.metadata = serde_json::json!({
            "diarization_attempted": true,
            "diarization_failed": null,
        });
        assert_eq!(
            super::diarization_outcome(&t, true),
            super::DiarizationOutcome::SucceededNoSpeakers
        );
    }

    /// B8 regression: diarize off (the default) never reports anything.
    #[test]
    fn diarization_outcome_not_requested_when_off() {
        let mut t = make_transcript(vec![seg("Hi", Some("Speaker 1"))]);
        t.metadata = serde_json::json!({
            "diarization_attempted": false,
            "diarization_failed": null,
        });
        assert_eq!(
            super::diarization_outcome(&t, false),
            super::DiarizationOutcome::NotRequested
        );
    }

    /// Sanity: attempted + labeled segments = Succeeded.
    #[test]
    fn diarization_outcome_succeeded_with_labels() {
        let mut t = make_transcript(vec![seg("Hi", Some("Speaker 1"))]);
        t.metadata = serde_json::json!({
            "diarization_attempted": true,
            "diarization_failed": null,
        });
        assert_eq!(
            super::diarization_outcome(&t, true),
            super::DiarizationOutcome::Succeeded
        );
    }

    #[test]
    fn diarization_failed_beats_unattempted_for_non_alignment_errors() {
        let mut t = make_transcript(vec![seg("Hi", None)]);
        t.metadata = serde_json::json!({
            "diarization_attempted": false,
            "diarization_failed": "onnx runtime initialization failed",
        });
        assert_eq!(
            super::diarization_outcome(&t, true),
            super::DiarizationOutcome::Failed("onnx runtime initialization failed".to_string())
        );
    }
}

/// Integration tests for the pre-flight gate added by Task 8.
///
/// `transcribe_recording_inner` takes a `tauri::AppHandle` which cannot be
/// easily constructed outside the Tauri runtime.  The tests below validate the
/// pre-flight path in isolation: they call `preflight_for_command` directly
/// with an `AppConfig` that matches what the inner function loads from the DB,
/// confirming that the gate fires correctly for the Transcribe kind.
/// The pre-upload language check is about the provider that will ACTUALLY
/// upload — never about saved configuration — and an upload is bound to the
/// engine the check resolved. Every test here asserts on the real outgoing
/// request.
#[cfg(test)]
mod dispatch_guard_tests {
    use super::transcription_preflight;
    use crate::commands::generation::test_helpers::build_test_state_with_recording;
    use crate::commands::providers::{Dispatch, capture_dispatch, language_guard};
    use crate::commands::sharing::lifecycle::point_remote_stt_at_local_upstream;
    use crate::commands::sharing::{stop_sharing_inner, test_app_data_guard};
    use crate::state::AppState;
    use medical_core::error::AppResult;
    use medical_core::types::settings::{AppConfig, LocalSttEngine, SttMode};
    use medical_core::types::stt::Transcript;
    use medical_core::types::{AudioData, RemoteEndpoint, SttConfig};
    use tokio_util::sync::CancellationToken;
    use wiremock::matchers::{header, header_exists, method, path};
    use wiremock::{Mock, MockServer, Request, ResponseTemplate};

    struct Rig {
        state: AppState,
        server: MockServer,
        _data: tempfile::TempDir,
    }

    /// A test state whose LIVE dispatch provider is a remote provider built
    /// for `cfg` and following `endpoint`.
    async fn state_with_remote(
        cfg: AppConfig,
        endpoint: Option<RemoteEndpoint>,
    ) -> (AppState, tempfile::TempDir) {
        let (mut state, _) = build_test_state_with_recording(cfg.clone(), "synthetic").await;
        let data = tempfile::tempdir().expect("tempdir");
        state.data_dir = data.path().to_owned();
        let handles = crate::state::init_stt_providers_with_config(data.path(), &cfg, endpoint);
        let mutation =
            std::sync::Arc::new(medical_stt_providers::models::cohere_settings_lock().await);
        crate::commands::providers::publish_stt_locked(&state, handles, &mutation).await;
        drop(mutation);
        (state, data)
    }

    /// This machine's own upstream, as Office Sharing routes to it.
    fn local_upstream(server: &MockServer) -> RemoteEndpoint {
        RemoteEndpoint {
            lan: Some("127.0.0.1".into()),
            tailscale: None,
            port: server.address().port(),
            bearer: None,
            tls_fingerprint: None,
        }
    }

    /// A test state whose LIVE dispatch provider is a remote provider built
    /// for a wiremock "office server" — `paired` makes that server the
    /// pairing's own endpoint (authenticating with `bearer`); `engine` is the
    /// preference it was built with.
    async fn rig_with(paired: bool, engine: Option<LocalSttEngine>, bearer: Option<&str>) -> Rig {
        let server = MockServer::start().await;
        let port = server.address().port();
        let cfg = AppConfig {
            stt_mode: SttMode::Remote,
            stt_remote_host: "127.0.0.1".into(),
            stt_remote_port: port,
            stt_remote_engine: engine,
            ..Default::default()
        };
        let endpoint = paired.then(|| RemoteEndpoint {
            lan: Some("127.0.0.1".into()),
            tailscale: None,
            port,
            bearer: bearer.map(str::to_owned),
            tls_fingerprint: None,
        });
        let (state, data) = state_with_remote(cfg, endpoint).await;
        Rig {
            state,
            server,
            _data: data,
        }
    }

    async fn rig(paired: bool, engine: Option<LocalSttEngine>) -> Rig {
        rig_with(paired, engine, None).await
    }

    /// What the settings on disk say.
    fn saved(rig: &Rig, engine: Option<LocalSttEngine>) -> AppConfig {
        saved_for(&rig.server, engine)
    }

    /// Settings that transcribe remotely on `server`, asking for `engine`.
    fn saved_for(server: &MockServer, engine: Option<LocalSttEngine>) -> AppConfig {
        AppConfig {
            stt_mode: SttMode::Remote,
            stt_remote_host: "127.0.0.1".into(),
            stt_remote_port: server.address().port(),
            stt_remote_engine: engine,
            ..Default::default()
        }
    }

    fn ok() -> ResponseTemplate {
        ResponseTemplate::new(200).set_body_json(serde_json::json!({"text": "ok", "segments": []}))
    }

    /// What an office proxy does with an engine selection: a request naming
    /// `accepted` is served; any other selection is refused.
    async fn serve_only(server: &MockServer, accepted: Option<LocalSttEngine>) {
        if let Some(engine) = accepted {
            Mock::given(method("POST"))
                .and(path("/v1/audio/transcriptions"))
                .and(header("x-ferriscribe-stt-engine", engine.as_str()))
                .respond_with(ok())
                .mount(server)
                .await;
        }
        Mock::given(method("POST"))
            .and(path("/v1/audio/transcriptions"))
            .and(header_exists("x-ferriscribe-stt-engine"))
            .respond_with(ResponseTemplate::new(500))
            .mount(server)
            .await;
        if accepted.is_none() {
            Mock::given(method("POST"))
                .and(path("/v1/audio/transcriptions"))
                .respond_with(ok())
                .mount(server)
                .await;
        }
    }

    /// `GET /v1/stt/capabilities` on the mock server: the server's own
    /// engine, or a failure status.
    async fn advertise(server: &MockServer, reply: Result<&str, u16>) {
        let response = match reply {
            Ok(engine) => ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({"active_engine": engine, "engines": []})),
            Err(status) => ResponseTemplate::new(status),
        };
        Mock::given(method("GET"))
            .and(path("/v1/stt/capabilities"))
            .respond_with(response)
            .mount(server)
            .await;
    }

    /// Nothing may even ask this server which engine it runs.
    async fn forbid_discovery(server: &MockServer) {
        Mock::given(method("GET"))
            .and(path("/v1/stt/capabilities"))
            .respond_with(ResponseTemplate::new(500))
            .expect(0)
            .mount(server)
            .await;
    }

    fn audio() -> AudioData {
        AudioData {
            samples: vec![0.0; 16_000],
            sample_rate: 16_000,
            channels: 1,
        }
    }

    async fn uploads(server: &MockServer) -> Vec<Request> {
        server
            .received_requests()
            .await
            .expect("recorded requests")
            .into_iter()
            .filter(|request| request.method == "POST")
            .collect()
    }

    /// The engine selection one upload actually carried on the wire.
    fn engine_header(request: &Request) -> Option<String> {
        request
            .headers
            .get("x-ferriscribe-stt-engine")
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned)
    }

    /// Check, then upload through the checked providers.
    async fn checked_upload(
        state: &AppState,
        dispatch: &mut Dispatch,
        config: &AppConfig,
        language: Option<&str>,
    ) -> AppResult<Transcript> {
        transcription_preflight(state, dispatch, config, language).await?;
        let stt_config = SttConfig {
            language: language.map(str::to_owned),
            ..SttConfig::default()
        };
        dispatch
            .stt
            .as_ref()
            .expect("a dispatch provider")
            .transcribe(audio(), stt_config, CancellationToken::new())
            .await
    }

    const ACTIONABLE: &str = "Choose a supported explicit transcription language";

    /// Settings are saved before the providers are rebuilt. Until the rebuild
    /// lands the LIVE provider is still the one built before the save — and
    /// it is the one that uploads. The check must follow it in both
    /// directions: no Hindi to a provider still pinned to Cohere, and no
    /// false refusal from a provider already on Whisper.
    #[tokio::test]
    async fn the_check_follows_the_provider_that_uploads_not_the_saved_settings() {
        for (live, on_disk, refused) in [
            (LocalSttEngine::Cohere, LocalSttEngine::Whisper, true),
            (LocalSttEngine::Whisper, LocalSttEngine::Cohere, false),
        ] {
            let rig = rig(true, Some(live)).await;
            serve_only(&rig.server, Some(live)).await;
            forbid_discovery(&rig.server).await;
            let mut dispatch = capture_dispatch(&rig.state).await;

            let outcome = checked_upload(
                &rig.state,
                &mut dispatch,
                &saved(&rig, Some(on_disk)),
                Some("hi-IN"),
            )
            .await;

            assert_eq!(
                outcome.is_err(),
                refused,
                "live {live:?}, saved {on_disk:?}: {:?}",
                outcome.as_ref().err()
            );
            let posts = uploads(&rig.server).await;
            if refused {
                let err = outcome.unwrap_err().to_string();
                assert!(err.contains(ACTIONABLE), "the refusal is actionable: {err}");
                assert!(posts.is_empty(), "refused before anything was uploaded");
                continue;
            }
            // Allowed — and the upload names the LIVE provider's engine.
            assert_eq!(posts.len(), 1, "one upload");
            assert_eq!(
                engine_header(&posts[0]).as_deref(),
                Some(live.as_str()),
                "the REAL outgoing engine header is the live provider's"
            );
        }
    }

    /// The shape of a failed rebuild: the snapshot built from the saved
    /// settings never published, so the live provider is still the old one.
    #[tokio::test]
    async fn a_rebuild_that_did_not_land_cannot_make_the_check_vouch_for_another_engine() {
        use crate::commands::providers::{capture_provider_snapshot, publish_stt_snapshot};
        use crate::commands::sharing::test_app_data_guard;
        use medical_db::settings::SettingsRepo;
        let _serial = test_app_data_guard().await;
        let rig = rig(true, Some(LocalSttEngine::Cohere)).await;
        serve_only(&rig.server, Some(LocalSttEngine::Cohere)).await;

        // Whisper is saved, and a rebuild is started from the saved settings…
        let on_disk = saved(&rig, Some(LocalSttEngine::Whisper));
        {
            let conn = rig.state.db.conn().expect("conn");
            SettingsRepo::save_config(&conn, &on_disk).expect("save");
        }
        let stale = capture_provider_snapshot(&rig.state)
            .await
            .expect("snapshot");
        // …but a newer action supersedes it before it publishes.
        rig.state
            .stt_generation
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        assert!(
            !publish_stt_snapshot(&rig.state, stale).await,
            "the rebuild does not land"
        );
        assert_eq!(
            rig.state
                .remote_stt_provider
                .read()
                .await
                .as_ref()
                .expect("remote handle")
                .dispatch_target()
                .await
                .engine,
            Some(LocalSttEngine::Cohere),
            "the live provider is still the one built before the save"
        );

        let mut dispatch = capture_dispatch(&rig.state).await;
        let err = checked_upload(&rig.state, &mut dispatch, &on_disk, Some("hi-IN"))
            .await
            .expect_err("the upload would go to the live Cohere provider, whatever is saved");

        assert!(err.to_string().contains(ACTIONABLE), "{err}");
        assert!(uploads(&rig.server).await.is_empty());
    }

    /// Following the paired server, the engine is whatever the server runs
    /// itself — and it can change between a check and an upload. The upload
    /// is therefore bound to the engine the check resolved: it NAMES it on
    /// the wire, so the server routes to what was checked or refuses outright.
    #[tokio::test]
    async fn a_followed_server_engine_resolved_by_the_check_is_what_the_upload_asks_for() {
        let rig = rig(true, None).await;
        advertise(&rig.server, Ok("whisper")).await;
        // A headerless upload would be refused here: only one that names
        // Whisper is served.
        serve_only(&rig.server, Some(LocalSttEngine::Whisper)).await;

        let mut dispatch = capture_dispatch(&rig.state).await;
        checked_upload(
            &rig.state,
            &mut dispatch,
            &AppConfig::default(),
            Some("hi-IN"),
        )
        .await
        .expect("the server's engine is Whisper");

        let posts = uploads(&rig.server).await;
        assert_eq!(posts.len(), 1, "one upload");
        assert_eq!(
            engine_header(&posts[0]).as_deref(),
            Some("whisper"),
            "the upload is pinned to the engine the check resolved"
        );
    }

    /// The pin is for the request whose check resolved it. A later request,
    /// in a supported language, is not pinned — nothing was resolved for it,
    /// and the earlier pin does not leak into it.
    #[tokio::test]
    async fn a_pin_only_ever_applies_to_the_upload_whose_check_resolved_it() {
        let rig = rig(true, None).await;
        advertise(&rig.server, Ok("whisper")).await;
        // Hindi: the check resolves the server's engine, and the upload is
        // pinned to it — only a request naming Whisper is served.
        serve_only(&rig.server, Some(LocalSttEngine::Whisper)).await;
        let mut dispatch = capture_dispatch(&rig.state).await;
        checked_upload(
            &rig.state,
            &mut dispatch,
            &AppConfig::default(),
            Some("hi-IN"),
        )
        .await
        .expect("Hindi, on the server's Whisper");
        assert_eq!(
            engine_header(uploads(&rig.server).await.first().unwrap()).as_deref(),
            Some("whisper"),
            "the request whose check resolved the engine is pinned to it"
        );

        // A LATER request, on a fresh capture, in a supported language: no
        // discovery, and no pin — it would be served even headerless.
        rig.server.reset().await;
        advertise(&rig.server, Ok("whisper")).await;
        serve_only(&rig.server, None).await;
        forbid_discovery(&rig.server).await;
        let mut dispatch = capture_dispatch(&rig.state).await;
        checked_upload(
            &rig.state,
            &mut dispatch,
            &AppConfig::default(),
            Some("en-US"),
        )
        .await
        .expect("nothing to check");
        let posts = uploads(&rig.server).await;
        assert_eq!(posts.len(), 1, "a fresh capture starts the count over");
        assert_eq!(
            engine_header(&posts[0]),
            None,
            "the earlier pin does not leak into a later request"
        );
    }

    #[tokio::test]
    async fn a_followed_cohere_server_is_refused_before_any_upload() {
        let rig = rig(true, None).await;
        advertise(&rig.server, Ok("cohere")).await;
        serve_only(&rig.server, None).await;

        let mut dispatch = capture_dispatch(&rig.state).await;
        let err = checked_upload(
            &rig.state,
            &mut dispatch,
            &AppConfig::default(),
            Some("hi-IN"),
        )
        .await
        .expect_err("Hindi cannot be transcribed by the server's Cohere");

        assert!(err.to_string().contains(ACTIONABLE), "{err}");
        assert!(uploads(&rig.server).await.is_empty());
    }

    /// A paired engine that cannot be established is never treated as "no
    /// Cohere evidence": the upload is refused, explicitly, with the reason.
    #[tokio::test]
    async fn an_unresolved_paired_engine_is_refused_explicitly() {
        for (reply, reason) in [
            (Err(503), "could not confirm"),
            (Ok("some-other-engine"), "does not know"),
        ] {
            let rig = rig(true, None).await;
            advertise(&rig.server, reply).await;
            serve_only(&rig.server, None).await;

            let mut dispatch = capture_dispatch(&rig.state).await;
            let err = checked_upload(
                &rig.state,
                &mut dispatch,
                &AppConfig::default(),
                Some("hi-IN"),
            )
            .await
            .expect_err("an unresolved engine must not pass silently");

            assert!(err.to_string().contains(reason), "{reply:?}: {err}");
            assert!(uploads(&rig.server).await.is_empty());
        }
    }

    /// A language Cohere can transcribe needs no answer from the server: no
    /// discovery round trip.
    #[tokio::test]
    async fn a_supported_language_asks_the_server_nothing() {
        let rig = rig(true, None).await;
        forbid_discovery(&rig.server).await;
        serve_only(&rig.server, None).await;

        let mut dispatch = capture_dispatch(&rig.state).await;
        checked_upload(
            &rig.state,
            &mut dispatch,
            &AppConfig::default(),
            Some("fr-CA"),
        )
        .await
        .expect("nothing to check");

        assert_eq!(uploads(&rig.server).await.len(), 1);
    }

    /// A preference chosen for the paired server is no evidence about a
    /// server the user typed in: that server is asked nothing and assumed to
    /// be nothing — Hindi and Auto-detect are allowed again.
    #[tokio::test]
    async fn a_custom_server_is_never_assumed_to_be_cohere_however_the_preference_reads() {
        let rig = rig(false, Some(LocalSttEngine::Cohere)).await;
        forbid_discovery(&rig.server).await;
        serve_only(&rig.server, None).await;
        let dispatch = capture_dispatch(&rig.state).await;
        let target = dispatch.remote.expect("remote handle").target();
        assert_eq!(
            target.engine, None,
            "the retained preference is not the custom server's to honour"
        );
        assert!(target.endpoint.is_none(), "and it is not a paired one");

        let auto_detect = AppConfig {
            language: String::new(),
            ..AppConfig::default()
        };
        for (config, language) in [(AppConfig::default(), Some("hi-IN")), (auto_detect, None)] {
            let mut dispatch = capture_dispatch(&rig.state).await;
            checked_upload(&rig.state, &mut dispatch, &config, language)
                .await
                .expect("the guard never blocks a custom server");
        }
        let posts = uploads(&rig.server).await;
        assert_eq!(posts.len(), 2, "both uploads went out");
        assert!(
            posts.iter().all(|post| engine_header(post).is_none()),
            "and neither carried a stale engine"
        );
    }

    /// A per-call language override is the language the run uses.
    #[tokio::test]
    async fn a_per_call_language_override_decides_and_the_upload_follows_it() {
        let rig = rig(true, Some(LocalSttEngine::Cohere)).await;
        forbid_discovery(&rig.server).await;
        serve_only(&rig.server, Some(LocalSttEngine::Cohere)).await;

        // The app is set to Hindi, this run says French: allowed, and the
        // upload names the live provider's Cohere.
        let hindi_app = AppConfig {
            language: "hi-IN".into(),
            ..AppConfig::default()
        };
        let mut dispatch = capture_dispatch(&rig.state).await;
        checked_upload(&rig.state, &mut dispatch, &hindi_app, Some("fr-CA"))
            .await
            .expect("the override is honoured");
        assert_eq!(
            engine_header(&uploads(&rig.server).await[0]).as_deref(),
            Some("cohere")
        );

        // The other way round: English app, Hindi run.
        let mut dispatch = capture_dispatch(&rig.state).await;
        assert!(
            checked_upload(&rig.state, &mut dispatch, &AppConfig::default(), Some("hi"))
                .await
                .is_err()
        );
    }

    /// Local recognition has no remote engine to reason about.
    #[tokio::test]
    async fn local_recognition_is_never_asked_anything() {
        let (state, _) = build_test_state_with_recording(AppConfig::default(), "synthetic").await;
        let mut dispatch = capture_dispatch(&state).await;
        assert!(dispatch.remote.is_none());
        language_guard(
            &mut dispatch,
            &AppConfig {
                language: "hi-IN".into(),
                ..AppConfig::default()
            },
            None,
        )
        .await
        .expect("nothing to check for a local provider");
    }

    /// A dispatch is checked against ONE server and uploads to that same
    /// one — destination, credential and engine — even when the provider it
    /// was captured from is rewired while the audio is prepared (Office
    /// Sharing starting or stopping on this machine).
    #[tokio::test]
    async fn a_checked_dispatch_uploads_to_the_server_it_was_checked_against() {
        let rig = rig_with(true, None, Some("pairing-token")).await;
        advertise(&rig.server, Ok("whisper")).await;
        // The checked server: exactly the request the check approved is
        // served — Whisper named, the pairing's bearer presented.
        Mock::given(method("POST"))
            .and(path("/v1/audio/transcriptions"))
            .and(header("x-ferriscribe-stt-engine", "whisper"))
            .and(header("authorization", "Bearer pairing-token"))
            .respond_with(ok())
            .expect(1)
            .mount(&rig.server)
            .await;
        Mock::given(method("POST"))
            .and(path("/v1/audio/transcriptions"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&rig.server)
            .await;
        // The local upstream serves anything: an upload that followed the
        // rewiring would succeed silently, so its count is what is asserted.
        let local = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/audio/transcriptions"))
            .respond_with(ok())
            .expect(0)
            .mount(&local)
            .await;

        let mut dispatch = capture_dispatch(&rig.state).await;
        language_guard(&mut dispatch, &AppConfig::default(), Some("hi-IN"))
            .await
            .expect("the check resolves Whisper on the paired server");

        // Office Sharing starts on this machine while the audio is prepared:
        // the LIVE provider is pointed at the local upstream.
        point_remote_stt_at_local_upstream(
            &rig.state,
            local.address().port(),
            LocalSttEngine::Whisper,
            false,
        )
        .await
        .expect("rewire");

        dispatch
            .stt
            .as_ref()
            .expect("a dispatch provider")
            .transcribe(
                audio(),
                SttConfig {
                    language: Some("hi-IN".into()),
                    ..SttConfig::default()
                },
                CancellationToken::new(),
            )
            .await
            .expect("the checked upload");

        let posts = uploads(&rig.server).await;
        assert_eq!(
            posts.len(),
            1,
            "one upload — to the server that was checked"
        );
        assert_eq!(engine_header(&posts[0]).as_deref(), Some("whisper"));
        assert_eq!(
            posts[0]
                .headers
                .get("authorization")
                .and_then(|value| value.to_str().ok()),
            Some("Bearer pairing-token"),
            "with the credential the check approved"
        );
        local.verify().await;
    }

    /// Nothing was resolved for this dispatch — a supported language on a
    /// custom server — so no pin replaced what was captured. What was
    /// captured is the BOUND routing: rewiring the live provider afterwards
    /// (Office Sharing starting here) moves the provider, not this upload.
    #[tokio::test]
    async fn an_unpinned_dispatch_uploads_to_the_server_it_was_captured_against() {
        // A server the user typed in.
        let rig = rig(false, None).await;
        Mock::given(method("POST"))
            .and(path("/v1/audio/transcriptions"))
            .respond_with(ok())
            .expect(1)
            .mount(&rig.server)
            .await;
        let local = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/audio/transcriptions"))
            .respond_with(ok())
            .expect(0)
            .mount(&local)
            .await;

        let mut dispatch = capture_dispatch(&rig.state).await;
        transcription_preflight(
            &rig.state,
            &mut dispatch,
            &AppConfig::default(),
            Some("en-US"),
        )
        .await
        .expect("nothing to check for a supported language");
        assert!(
            uploads(&rig.server).await.is_empty(),
            "the check uploads nothing"
        );

        point_remote_stt_at_local_upstream(
            &rig.state,
            local.address().port(),
            LocalSttEngine::Whisper,
            false,
        )
        .await
        .expect("rewire");

        dispatch
            .stt
            .as_ref()
            .expect("a dispatch provider")
            .transcribe(
                audio(),
                SttConfig {
                    language: Some("en-US".into()),
                    ..SttConfig::default()
                },
                CancellationToken::new(),
            )
            .await
            .expect("the upload");

        assert_eq!(
            uploads(&rig.server).await.len(),
            1,
            "one upload — to the server the dispatch was captured against"
        );
        local.verify().await;
    }

    /// Starting Office Sharing on a machine that is ALSO paired elsewhere
    /// rewires the provider to this machine's own upstream. The engine it
    /// was built to ask the paired server for is not that server's to answer
    /// for: the check must follow the routing to the engine that serves NOW.
    /// Here that is Whisper, so Hindi is allowed.
    #[tokio::test]
    async fn starting_office_sharing_moves_the_check_to_this_machines_engine() {
        // Built for a paired Cohere server.
        let rig = rig(true, Some(LocalSttEngine::Cohere)).await;
        let local = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/audio/transcriptions"))
            .respond_with(ok())
            .expect(1)
            .mount(&local)
            .await;
        forbid_discovery(&local).await;
        forbid_discovery(&rig.server).await;

        // …then Office Sharing starts here, with Whisper as this machine's
        // own engine.
        point_remote_stt_at_local_upstream(
            &rig.state,
            local.address().port(),
            LocalSttEngine::Whisper,
            false,
        )
        .await
        .expect("rewire");

        let mut dispatch = capture_dispatch(&rig.state).await;
        checked_upload(
            &rig.state,
            &mut dispatch,
            &AppConfig::default(),
            Some("hi-IN"),
        )
        .await
        .expect("this machine's Whisper transcribes Hindi");

        assert!(
            uploads(&rig.server).await.is_empty(),
            "nothing is asked of the server the provider no longer follows"
        );
        local.verify().await;
    }

    /// Office Sharing stops on a machine that is ALSO paired elsewhere while
    /// a recording is in flight. The stop restores pre-sharing routing onto
    /// the SAME provider object — which must not turn a custom server into
    /// the paired one: not for later recordings (a pairing is not authority
    /// over an endpoint the user typed in), and not for a dispatch already
    /// checked against the custom server, whose Hindi exemption was about
    /// THAT server and would upload headerless to a paired Cohere one.
    #[tokio::test]
    async fn stopping_office_sharing_never_hands_a_custom_dispatch_to_the_paired_server() {
        use crate::commands::providers::tests::pair_whisper_to;
        let _serial = test_app_data_guard().await;
        let _strings = crate::testutil::StringSecretMockGuard::empty();
        let custom = MockServer::start().await;
        let paired = MockServer::start().await;
        // The paired server runs Cohere and would accept a headerless
        // upload: exactly what must not arrive.
        Mock::given(method("POST"))
            .and(path("/v1/audio/transcriptions"))
            .respond_with(ok())
            .expect(0)
            .mount(&paired)
            .await;
        Mock::given(method("POST"))
            .and(path("/v1/audio/transcriptions"))
            .respond_with(ok())
            .expect(1)
            .mount(&custom)
            .await;
        let _paired = pair_whisper_to("127.0.0.1", paired.address().port());

        // This client transcribes on a server it typed in — not the paired one.
        let (state, _data) = state_with_remote(
            AppConfig {
                stt_mode: SttMode::Remote,
                stt_remote_host: "127.0.0.1".into(),
                stt_remote_port: custom.address().port(),
                ..Default::default()
            },
            None,
        )
        .await;
        let mut dispatch = capture_dispatch(&state).await;
        language_guard(&mut dispatch, &AppConfig::default(), Some("hi-IN"))
            .await
            .expect("a custom server is assumed nothing");

        // Office Sharing stops mid-recording.
        stop_sharing_inner(&state).await.expect("stop");

        // The dispatch checked against the custom server uploads there.
        dispatch
            .stt
            .as_ref()
            .expect("a dispatch provider")
            .transcribe(
                audio(),
                SttConfig {
                    language: Some("hi-IN".into()),
                    ..SttConfig::default()
                },
                CancellationToken::new(),
            )
            .await
            .expect("the checked upload");
        let posts = uploads(&custom).await;
        assert_eq!(posts.len(), 1, "one upload — to the custom server");
        assert!(engine_header(&posts[0]).is_none());
        paired.verify().await;

        // And later recordings keep the custom server too.
        let target = state
            .remote_stt_provider
            .read()
            .await
            .as_ref()
            .unwrap()
            .dispatch_target()
            .await;
        assert!(target.endpoint.is_none(), "still the user's own server");
        assert_eq!(target.engine, None);
    }

    /// The other way round: a pairing this client still transcribes through
    /// IS restored when Office Sharing stops — together with the engine
    /// choice saved for it, which only that server answers for.
    #[tokio::test]
    async fn stopping_office_sharing_restores_a_pairing_this_client_still_uses() {
        use crate::commands::providers::tests::pair_whisper_to;
        let _serial = test_app_data_guard().await;
        let _strings = crate::testutil::StringSecretMockGuard::empty();
        let office = MockServer::start().await;
        // The paired server serves exactly a request naming its Cohere.
        serve_only(&office, Some(LocalSttEngine::Cohere)).await;
        forbid_discovery(&office).await;
        let _paired = pair_whisper_to("127.0.0.1", office.address().port());
        // This machine's own upstream, once Office Sharing runs here: it is
        // asked for the HOST's engine, like any routing is.
        let local = MockServer::start().await;
        serve_only(&local, Some(LocalSttEngine::Whisper)).await;

        // Paired, with Cohere chosen for the paired server…
        let (state, _data) = state_with_remote(
            saved_for(&office, Some(LocalSttEngine::Cohere)),
            Some(local_upstream(&office)),
        )
        .await;
        // …then Office Sharing runs here, with Whisper as this machine's own
        // engine, and the provider follows the local upstream.
        point_remote_stt_at_local_upstream(
            &state,
            local.address().port(),
            LocalSttEngine::Whisper,
            false,
        )
        .await
        .expect("rewire");
        let moved = capture_dispatch(&state).await;
        checked_upload(
            &state,
            &mut { moved },
            &saved_for(&office, Some(LocalSttEngine::Cohere)),
            Some("en-US"),
        )
        .await
        .expect("while sharing, this machine's own Whisper serves");
        assert!(uploads(&office).await.is_empty());
        let here = uploads(&local).await;
        assert_eq!(here.len(), 1);
        assert_eq!(
            engine_header(&here[0]).as_deref(),
            Some("whisper"),
            "the local upstream is asked for this machine's own engine"
        );

        stop_sharing_inner(&state).await.expect("stop");

        let mut dispatch = capture_dispatch(&state).await;
        checked_upload(
            &state,
            &mut dispatch,
            &saved_for(&office, Some(LocalSttEngine::Cohere)),
            Some("en-US"),
        )
        .await
        .expect("the paired server is back, with the engine saved for it");

        let posts = uploads(&office).await;
        assert_eq!(posts.len(), 1);
        assert_eq!(
            engine_header(&posts[0]).as_deref(),
            Some("cohere"),
            "the saved choice applies again to the server it was made for"
        );
        // …and nothing more goes to the upstream that sharing used.
        assert_eq!(uploads(&local).await.len(), 1);
    }

    /// Source pin (`transcribe_recording_inner` needs a Tauri runtime): the
    /// provider is CAPTURED before the check, and the upload uses that same
    /// capture — never a provider picked up again afterwards — and all of it
    /// precedes the Processing write.
    #[test]
    fn the_upload_uses_the_provider_the_check_was_about() {
        let code: String = include_str!("inner.rs")
            .lines()
            .filter(|l| {
                let t = l.trim_start();
                !(t.starts_with("///") || t.starts_with("//!") || t.starts_with("//"))
            })
            .collect::<Vec<_>>()
            .join("\n");
        let body = code
            .split("pub async fn transcribe_recording_inner(")
            .nth(1)
            .and_then(|rest| rest.split("\n}").next())
            .expect("transcribe_recording_inner must exist");
        let capture = body
            .find("capture_dispatch(&state).await")
            .expect("the providers are captured first");
        let check = body
            .find("transcription_preflight(&state, &mut dispatch,")
            .expect("the check runs on that capture");
        let upload = body
            .find("dispatch.stt.clone()")
            .expect("the upload comes from that same capture");
        let status_write = body
            .find("RecordingsRepo::set_processing_status(")
            .expect("the inner function marks the recording Processing");
        assert!(
            capture < check && check < status_write && status_write < upload,
            "capture, check, (status write), upload — in that order"
        );
        assert!(
            !body.contains("state.stt_providers.lock()"),
            "the upload must not pick the provider up a second time"
        );
    }
}

#[cfg(test)]
mod preflight_tests {
    use medical_core::error::{AppError, OfflineReason, ServiceKind};
    use medical_core::preflight::{CommandKind, preflight_for_command};
    use medical_core::types::settings::AppConfig;

    /// Verify that a non-empty, non-loopback `stt_remote_host` triggers a probe
    /// and produces `EndpointOffline` when the host is unreachable.
    #[tokio::test]
    async fn transcribe_preflight_returns_endpoint_offline_when_stt_unreachable() {
        // 192.0.2.1 is RFC 5737 TEST-NET-1 — guaranteed unrouteable.
        let mut config = AppConfig::default();
        config.stt_mode = medical_core::types::settings::SttMode::Remote;
        config.allow_public_endpoint = true; // Explicit opt-in: exercise transport failure, not policy rejection.
        config.stt_remote_host = "192.0.2.1".to_string();
        config.stt_remote_port = 8080;

        let start = std::time::Instant::now();
        let result = preflight_for_command(CommandKind::Transcribe, &config).await;
        let elapsed = start.elapsed();

        let err = result.expect_err("unrouteable STT host must fail preflight");
        match err {
            AppError::EndpointOffline {
                service, reason, ..
            } => {
                assert_eq!(service, ServiceKind::RemoteStt);
                assert!(
                    matches!(
                        reason,
                        OfflineReason::ConnectionRefused | OfflineReason::Timeout
                    ),
                    "expected ConnectionRefused or Timeout, got {reason:?}"
                );
            }
            other => panic!("expected EndpointOffline, got {other:?}"),
        }

        assert!(
            elapsed < std::time::Duration::from_secs(8),
            "should have short-circuited at ~3s; took {elapsed:?}"
        );
    }

    /// Verify that an empty `stt_remote_host` (local whisper) skips the probe.
    #[tokio::test]
    async fn transcribe_preflight_skips_when_stt_remote_host_is_empty() {
        let mut config = AppConfig::default();
        config.stt_remote_host = String::new(); // local whisper — no probe needed
        config.stt_remote_port = 8080;

        let result = preflight_for_command(CommandKind::Transcribe, &config).await;
        assert!(
            result.is_ok(),
            "empty stt_remote_host must skip preflight; got {result:?}"
        );
    }

    /// Regression test: a pre-flight failure must NOT leave the recording stuck
    /// in `Processing` status.
    ///
    /// `transcribe_recording_inner` requires a `tauri::AppHandle` which can't be
    /// constructed in unit tests. This test validates the invariant directly: it
    /// simulates the pre-flight-before-status-write ordering by running the
    /// pre-flight against an unrouteable host and confirming the error fires
    /// BEFORE any DB mutation would occur. A recording inserted as `Pending`
    /// must still be `Pending` after the pre-flight returns `EndpointOffline`.
    #[tokio::test]
    async fn transcribe_preflight_failure_does_not_leave_recording_processing() {
        use medical_core::types::recording::{ProcessingStatus, Recording};
        use medical_db::Database;
        use medical_db::recordings::RecordingsRepo;
        use std::path::PathBuf;

        // Build an in-memory DB and insert a Pending recording.
        let db = std::sync::Arc::new(Database::open_in_memory().expect("open in-memory db"));
        let recording = {
            let rec = Recording::new("test.wav", PathBuf::from("/tmp/test.wav"));
            // Status is Pending by default (Recording::new).
            let conn = db.conn().expect("conn");
            RecordingsRepo::insert(&conn, &rec).expect("insert");
            rec
        };
        let recording_id = recording.id;

        // Configure an unrouteable STT host — pre-flight will return EndpointOffline.
        let mut config = AppConfig::default();
        config.stt_mode = medical_core::types::settings::SttMode::Remote;
        config.allow_public_endpoint = true; // Explicit opt-in: exercise transport failure, not policy rejection.
        config.stt_remote_host = "192.0.2.1".to_string();
        config.stt_remote_port = 8080;

        // Run pre-flight (mirrors what transcribe_recording_inner does BEFORE
        // the Processing status write after the reorder fix).
        let preflight_result = preflight_for_command(CommandKind::Transcribe, &config).await;

        // Pre-flight must have failed.
        let err = preflight_result.expect_err("unrouteable host must fail preflight");
        assert!(
            matches!(err, AppError::EndpointOffline { .. }),
            "expected EndpointOffline, got {err:?}"
        );

        // The recording must NOT be Processing — it was never mutated.
        let conn = db.conn().expect("conn");
        let loaded = RecordingsRepo::get_by_id(&conn, &recording_id).expect("get");
        assert!(
            !matches!(loaded.status, ProcessingStatus::Processing { .. }),
            "recording must not be Processing after pre-flight failure; status = {:?}",
            loaded.status
        );
    }
}

/// Regression tests for the beam-search retry: when the first pass
/// collapses to empty text after the anti-hallucination filters, the
/// transcription must retry exactly once with beam-search decode params
/// before failing.
///
/// `transcribe_recording_inner` needs a Tauri runtime and a DB, so these
/// drive the extracted retry decision with a fake provider — the real
/// decision path, not a mock of it.
#[cfg(test)]
mod retry_tests {
    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex};

    use medical_core::error::{AppError, AppResult};
    use medical_core::traits::SttProvider;
    use medical_core::types::stt::{AudioData, SttConfig, Transcript, TranscriptSegment};
    use medical_core::types::{AudioStream, TranscriptChunk};
    use tokio_util::sync::CancellationToken;

    use super::filter_cross_segment_repetitions;
    use super::filter_segment_repetitions;
    use super::{BeamSearchRetryOutcome, retry_empty_first_pass_with_beam_search};

    // ---- fixtures ----

    fn seg(text: &str, start: f64) -> TranscriptSegment {
        TranscriptSegment {
            text: text.into(),
            start,
            end: start + 2.0,
            speaker: None,
            confidence: None,
        }
    }

    fn mk_transcript(segments: Vec<TranscriptSegment>) -> Transcript {
        let text = segments
            .iter()
            .map(|s| s.text.clone())
            .collect::<Vec<_>>()
            .join(" ");
        Transcript {
            text,
            segments,
            language: None,
            duration_seconds: None,
            provider: "scripted-test".into(),
            metadata: serde_json::Value::Null,
        }
    }

    /// The field-reported failure shape: whisper.cpp 1.8.3 decodes
    /// low-energy-but-valid audio into an endless repetition loop. The
    /// anti-hallucination filters drop every segment, so the formatted
    /// display text collapses to empty and the retry guard fires.
    fn repetition_loop_transcript() -> Transcript {
        mk_transcript((0..50).map(|i| seg("Thank you.", i as f64 * 2.0)).collect())
    }

    /// Apply the same post-processing the inner function runs before the
    /// empty-text guard and return the display text the guard would see.
    fn first_pass_display(transcript: &mut Transcript) -> String {
        filter_segment_repetitions(transcript);
        filter_cross_segment_repetitions(transcript);
        super::format_transcript_with_speakers(transcript)
    }

    fn dummy_audio() -> AudioData {
        AudioData {
            samples: vec![0.01f32; 160],
            sample_rate: 16_000,
            channels: 1,
        }
    }

    // ---- fake provider ----

    /// Fake [`SttProvider`] scripted with one transcript per expected call.
    /// Records the config of every `transcribe` call so the tests can pin
    /// the retry's decode params and call count; calling past the script
    /// panics, so an unexpected extra call fails the test loudly.
    struct ScriptedStt {
        calls: Mutex<Vec<SttConfig>>,
        script: Mutex<VecDeque<Transcript>>,
    }

    impl ScriptedStt {
        fn new(script: Vec<Transcript>) -> Self {
            Self {
                calls: Mutex::new(Vec::new()),
                script: Mutex::new(script.into()),
            }
        }

        fn call_count(&self) -> usize {
            self.calls.lock().unwrap().len()
        }

        /// The config of each `transcribe` call, in call order.
        fn configs(&self) -> Vec<SttConfig> {
            self.calls.lock().unwrap().clone()
        }
    }

    #[async_trait::async_trait]
    impl SttProvider for ScriptedStt {
        fn name(&self) -> &str {
            "scripted-test"
        }

        fn supports_streaming(&self) -> bool {
            false
        }

        fn supports_diarization(&self) -> bool {
            false
        }

        async fn transcribe(
            &self,
            _audio: AudioData,
            config: SttConfig,
            _cancel: CancellationToken,
        ) -> AppResult<Transcript> {
            self.calls.lock().unwrap().push(config);
            Ok(self
                .script
                .lock()
                .unwrap()
                .pop_front()
                .expect("scripted provider called more times than scripted"))
        }

        async fn transcribe_stream(
            &self,
            _stream: AudioStream,
            _config: SttConfig,
        ) -> AppResult<
            Box<dyn futures_util::Stream<Item = AppResult<TranscriptChunk>> + Send + Unpin>,
        > {
            Err(AppError::stt_provider(
                "streaming not supported by the test fake",
            ))
        }
    }

    // ---- tests ----

    /// Retry contract, assertions 1-3: an empty first pass triggers exactly
    /// one retry, the retry uses beam-search decode params, and the retry's
    /// real content becomes the result instead of a Failed.
    #[tokio::test]
    async fn empty_first_pass_retries_once_with_beam_search_and_is_rescued() {
        let real = mk_transcript(vec![
            seg("Patient reports chest pain that started two days ago.", 0.0),
            seg("Pain radiates to the left arm with exertion.", 4.0),
        ]);
        let provider = Arc::new(ScriptedStt::new(vec![real]));

        // First pass: the repetition loop collapses to empty under the same
        // filters the inner function applies before the guard.
        let mut first_pass = repetition_loop_transcript();
        let first_display = first_pass_display(&mut first_pass);
        assert!(
            first_display.trim().is_empty(),
            "fixture premise: the repetition loop must collapse to empty"
        );

        let stt: Arc<dyn SttProvider + Send + Sync> = provider.clone();
        let config = SttConfig {
            language: Some("en-US".into()),
            ..SttConfig::default()
        };
        let outcome = retry_empty_first_pass_with_beam_search(
            &stt,
            &dummy_audio(),
            &config,
            &CancellationToken::new(),
            &first_pass,
            &first_display,
            0.01,
        )
        .await;

        match outcome {
            Ok(BeamSearchRetryOutcome::Rescued {
                transcript,
                display_text,
            }) => {
                // The retry's real content is the result — not Failed. No
                // speaker labels, so the formatter falls back to the raw
                // joined text.
                assert_eq!(transcript.segments.len(), 2);
                assert_eq!(display_text, transcript.text);
                assert_eq!(
                    display_text,
                    "Patient reports chest pain that started two days ago. \
                     Pain radiates to the left arm with exertion."
                );
            }
            other => panic!("expected Rescued, got {other:?}"),
        }

        // Exactly one retry call.
        assert_eq!(provider.call_count(), 1);

        // The retry used the beam-search decode params, with the rest of
        // the caller's config carried through unchanged.
        let configs = provider.configs();
        assert_eq!(configs.len(), 1);
        assert_eq!(configs[0].best_of, Some(5), "retry must use beam search");
        assert_eq!(
            configs[0].no_context,
            Some(false),
            "retry must keep cross-segment context"
        );
        assert_eq!(configs[0].language, Some("en-US".to_string()));
        assert_eq!(configs[0].diarize, config.diarize);
    }

    /// Retry contract, assertion 4: when the retry ALSO produces no text,
    /// the outcome is StillEmpty (the caller marks the recording Failed)
    /// and there is no second retry.
    #[tokio::test]
    async fn empty_first_pass_with_empty_retry_reports_still_empty() {
        let provider = Arc::new(ScriptedStt::new(vec![repetition_loop_transcript()]));

        let mut first_pass = repetition_loop_transcript();
        let first_display = first_pass_display(&mut first_pass);
        assert!(first_display.trim().is_empty());

        let stt: Arc<dyn SttProvider + Send + Sync> = provider.clone();
        let outcome = retry_empty_first_pass_with_beam_search(
            &stt,
            &dummy_audio(),
            &SttConfig::default(),
            &CancellationToken::new(),
            &first_pass,
            &first_display,
            0.01,
        )
        .await;

        match outcome {
            Ok(BeamSearchRetryOutcome::StillEmpty {
                provider: retry_provider,
                segments,
            }) => {
                assert_eq!(retry_provider, "scripted-test");
                assert_eq!(segments, 0, "the loop's segments were all dropped");
            }
            other => panic!("expected StillEmpty, got {other:?}"),
        }
        assert_eq!(provider.call_count(), 1, "exactly one retry — never a loop");
    }

    /// A non-empty first pass must NOT trigger a retry — the guard is the
    /// empty display text, not the transcript's raw length.
    #[tokio::test]
    async fn nonempty_first_pass_skips_the_retry() {
        // A scripted response exists so an unexpected retry call would fail
        // the test loudly (via the Rescued/StillEmpty mismatch and the call
        // count below).
        let provider = Arc::new(ScriptedStt::new(vec![repetition_loop_transcript()]));

        let mut first_pass = mk_transcript(vec![
            seg("Normal consultation content.", 0.0),
            seg("No repetition pathology here.", 3.0),
        ]);
        let first_display = first_pass_display(&mut first_pass);
        assert!(!first_display.trim().is_empty());

        let stt: Arc<dyn SttProvider + Send + Sync> = provider.clone();
        let outcome = retry_empty_first_pass_with_beam_search(
            &stt,
            &dummy_audio(),
            &SttConfig::default(),
            &CancellationToken::new(),
            &first_pass,
            &first_display,
            0.01,
        )
        .await;

        assert!(matches!(outcome, Ok(BeamSearchRetryOutcome::NotNeeded)));
        assert_eq!(
            provider.call_count(),
            0,
            "no retry when the first pass has text"
        );
    }

    /// A cancelled token with an empty first pass bails BEFORE the retry
    /// STT call — the expensive second decode must not run.
    #[tokio::test]
    async fn cancelled_token_with_empty_first_pass_skips_the_retry_call() {
        let provider = Arc::new(ScriptedStt::new(vec![repetition_loop_transcript()]));

        let mut first_pass = repetition_loop_transcript();
        let first_display = first_pass_display(&mut first_pass);
        assert!(first_display.trim().is_empty());

        let cancel = CancellationToken::new();
        cancel.cancel();

        let stt: Arc<dyn SttProvider + Send + Sync> = provider.clone();
        let outcome = retry_empty_first_pass_with_beam_search(
            &stt,
            &dummy_audio(),
            &SttConfig::default(),
            &cancel,
            &first_pass,
            &first_display,
            0.01,
        )
        .await;

        assert!(matches!(
            outcome,
            Ok(BeamSearchRetryOutcome::CancelledBeforeRetry)
        ));
        assert_eq!(provider.call_count(), 0, "no STT call once cancelled");
    }

    /// High #10-1 regression: silent audio (`rms < 0.001`) and corrupt `NaN`
    /// RMS must NOT run an expensive beam-search retry after an empty first
    /// pass — avoiding wasted compute and preventing hallucination rescue.
    #[tokio::test]
    async fn silent_or_nan_rms_skips_beam_search_retry() {
        for bad_rms in [0.0f32, 0.0005, f32::NAN, f32::INFINITY] {
            let provider = Arc::new(ScriptedStt::new(vec![mk_transcript(vec![seg(
                "Thank you.",
                0.0,
            )])]));
            let mut first_pass = repetition_loop_transcript();
            let first_display = first_pass_display(&mut first_pass);
            let stt: Arc<dyn SttProvider + Send + Sync> = provider.clone();

            let outcome = retry_empty_first_pass_with_beam_search(
                &stt,
                &dummy_audio(),
                &SttConfig::default(),
                &CancellationToken::new(),
                &first_pass,
                &first_display,
                bad_rms,
            )
            .await
            .expect("must return StillEmpty cleanly");
            assert!(
                matches!(outcome, BeamSearchRetryOutcome::StillEmpty { .. }),
                "rms={bad_rms:?} must skip retry, got {outcome:?}"
            );
            assert_eq!(
                provider.call_count(),
                0,
                "rms={bad_rms:?} must make zero retry STT calls"
            );
        }
    }

    #[tokio::test]
    async fn beam_search_retry_preserves_precomputed_diarization_from_config() {
        let precomputed = super::PrecomputedDiarization {
            turns: vec![super::PrecomputedSpeakerTurn {
                speaker_id: 0,
                start: 0.0,
                end: 4.5,
            }],
            exclusive_turns: Some(vec![super::PrecomputedSpeakerTurn {
                speaker_id: 0,
                start: 0.0,
                end: 4.5,
            }]),
            engine: "community-1".to_string(),
        };
        let real = mk_transcript(vec![seg("Rescued speech from beam search.", 0.0)]);
        let provider = Arc::new(ScriptedStt::new(vec![real]));

        let mut first_pass = repetition_loop_transcript();
        let first_display = first_pass_display(&mut first_pass);
        assert!(first_display.trim().is_empty());

        let stt: Arc<dyn SttProvider + Send + Sync> = provider.clone();
        let config = SttConfig {
            diarize: true,
            precomputed_diarization: Some(precomputed.clone()),
            ..SttConfig::default()
        };
        let outcome = retry_empty_first_pass_with_beam_search(
            &stt,
            &dummy_audio(),
            &config,
            &CancellationToken::new(),
            &first_pass,
            &first_display,
            0.02,
        )
        .await
        .expect("retry should succeed");
        assert!(matches!(outcome, BeamSearchRetryOutcome::Rescued { .. }));

        let configs = provider.configs();
        assert_eq!(configs.len(), 1);
        assert_eq!(
            configs[0].precomputed_diarization,
            Some(precomputed),
            "retry SttConfig must carry precomputed_diarization unchanged so diarization never runs twice"
        );
    }

    #[tokio::test]
    async fn beam_search_retry_extracts_turns_from_pass1_when_not_precomputed() {
        let mut raw_pass1 = Transcript {
            text: "".into(),
            segments: vec![
                TranscriptSegment {
                    text: "okay".into(),
                    start: 0.0,
                    end: 2.0,
                    speaker: Some("Speaker 1".into()),
                    confidence: None,
                },
                TranscriptSegment {
                    text: "okay".into(),
                    start: 2.5,
                    end: 5.0,
                    speaker: Some("Speaker 2".into()),
                    confidence: None,
                },
            ],
            language: Some("en".into()),
            duration_seconds: Some(5.0),
            provider: "local".into(),
            metadata: serde_json::json!({
                "diarization_attempted": true,
                "diarization_failed": null,
                "diarization_engine": "community-1"
            }),
        };
        let extracted = super::extract_precomputed_diarization_from_transcript(&raw_pass1)
            .expect("should extract speaker turns from clean pass-1 diarization");
        assert_eq!(extracted.engine, "community-1");
        assert_eq!(extracted.turns.len(), 2);
        assert_eq!(extracted.turns[0].speaker_id, 0);
        assert_eq!(extracted.turns[1].speaker_id, 1);

        raw_pass1.text.clear();
        let real = mk_transcript(vec![seg("Rescued speech.", 0.0)]);
        let provider = Arc::new(ScriptedStt::new(vec![real]));
        let stt: Arc<dyn SttProvider + Send + Sync> = provider.clone();
        let config = SttConfig {
            diarize: true,
            precomputed_diarization: None,
            ..SttConfig::default()
        };
        let outcome = retry_empty_first_pass_with_beam_search(
            &stt,
            &dummy_audio(),
            &config,
            &CancellationToken::new(),
            &raw_pass1,
            "",
            0.02,
        )
        .await
        .expect("retry should succeed");
        assert!(matches!(outcome, BeamSearchRetryOutcome::Rescued { .. }));

        let configs = provider.configs();
        assert_eq!(configs.len(), 1);
        assert_eq!(configs[0].precomputed_diarization, Some(extracted));
    }

    /// High #10-1 regression: the silent-source hallucination guard MUST run
    /// BEFORE `filter_segment_repetitions` and `filter_cross_segment_repetitions`
    /// so single-segment `"Thank you. Thank you. Thank you."` isn't collapsed
    /// to `"Thank you."` and multi-segment loops aren't emptied before rejection.
    #[test]
    fn silent_hallucination_guard_catches_raw_single_and_multi_segment_loops_before_filters() {
        let single_seg = mk_transcript(vec![seg("Thank you. Thank you. Thank you.", 0.0)]);
        assert!(
            super::is_silent_whisper_hallucination(&single_seg, 0.0002),
            "raw single-segment silence hallucination must be caught before filter collapse"
        );
        assert!(
            super::is_silent_whisper_hallucination(&single_seg, f32::NAN),
            "NaN RMS must not bypass silence hallucination rejection"
        );

        let multi_seg = repetition_loop_transcript();
        assert!(
            super::is_silent_whisper_hallucination(&multi_seg, 0.0002),
            "raw multi-segment silence hallucination must be caught before filter drops all segments"
        );

        // Non-silent audio (rms >= 0.001) must NOT trip the silence guard.
        assert!(!super::is_silent_whisper_hallucination(&single_seg, 0.01));

        // Signal stats treat NaN/Inf samples as 0.0 rather than poisoning RMS.
        let (peak, rms) = super::compute_signal_stats(&[f32::NAN, f32::INFINITY, 0.0]);
        assert_eq!(peak, 0.0);
        assert_eq!(rms, 0.0);
        assert!(super::is_silent_rms(rms));
    }
}

#[cfg(test)]
mod cohere_persistence_tests {
    use super::*;
    use medical_core::types::TranscriptSegment;
    use medical_stt_providers::{
        diarization::SpeakerTurn, merge::merge_words_with_speakers, whisper::WhisperSegment,
    };

    #[test]
    fn cohere_repeated_speech_survives_application_cleanup_and_stored_speaker_format() {
        for (text, tokens) in [
            ("Dose: 2 × 5 mg.", vec!["Dose:", "2", "5", "mg."]),
            ("你好，世界。", vec!["你", "好", "世", "界"]),
            (
                "I can't I can't I can't",
                vec!["I", "can't", "I", "can't", "I", "can't"],
            ),
        ] {
            let words = tokens
                .iter()
                .enumerate()
                .map(|(i, word)| WhisperSegment {
                    text: (*word).into(),
                    start: i as f64,
                    end: i as f64 + 1.0,
                })
                .collect::<Vec<_>>();
            let turns = [
                SpeakerTurn {
                    speaker_id: 0,
                    start: 0.0,
                    end: 2.0,
                },
                SpeakerTurn {
                    speaker_id: 1,
                    start: 2.0,
                    end: 10.0,
                },
            ];
            let mut transcript = Transcript {
                text: text.into(),
                segments: merge_words_with_speakers(text, &words, &turns).unwrap(),
                provider: "cohere-local".into(),
                language: None,
                duration_seconds: None,
                metadata: serde_json::Value::Null,
            };
            filter_segment_repetitions(&mut transcript);
            filter_cross_segment_repetitions(&mut transcript);
            assert_eq!(transcript.text, text);
            assert_eq!(
                transcript
                    .segments
                    .iter()
                    .map(|s| s.text.as_str())
                    .collect::<String>(),
                text
            );
            let stored = format_transcript_with_speakers(&transcript);
            let bodies = stored
                .split("\n\n")
                .map(|block| block.split_once('\n').unwrap().1)
                .collect::<String>();
            assert_eq!(bodies, text);
            assert!(stored.contains("[Speaker 2]"));
            // Exercise the production DB writer: both the attributed text and
            // structured source spans must survive persistence unchanged.
            let db = medical_db::Database::open_in_memory().unwrap();
            let conn = db.conn().unwrap();
            let recording = medical_core::types::recording::Recording::new(
                "synthetic.wav",
                std::path::PathBuf::from("synthetic.wav"),
            );
            RecordingsRepo::insert(&conn, &recording).unwrap();
            RecordingsRepo::persist_producer_update(
                &conn,
                &recording.id,
                &medical_db::recordings::ProducerPersist {
                    transcript: Some(stored.clone()),
                    stt_provider: Some(transcript.provider.clone()),
                    metadata_patch: vec![(
                        "transcript_segments".into(),
                        serde_json::to_value(&transcript.segments).unwrap(),
                    )],
                    ..Default::default()
                },
            )
            .unwrap();
            let saved = RecordingsRepo::get_by_id(&conn, &recording.id).unwrap();
            assert_eq!(saved.transcript.as_deref(), Some(stored.as_str()));
            let saved_segments: Vec<TranscriptSegment> =
                serde_json::from_value(saved.metadata["transcript_segments"].clone()).unwrap();
            assert_eq!(
                saved_segments
                    .iter()
                    .map(|segment| segment.text.as_str())
                    .collect::<String>(),
                text
            );
        }
        let text = "I can't I can't I can't";
        let mut transcript = Transcript {
            text: text.into(),
            segments: (0..3)
                .map(|i| TranscriptSegment {
                    text: text.into(),
                    start: i as f64,
                    end: i as f64 + 1.0,
                    speaker: None,
                    confidence: None,
                })
                .collect(),
            provider: "cohere-local".into(),
            language: None,
            duration_seconds: None,
            metadata: serde_json::Value::Null,
        };
        filter_segment_repetitions(&mut transcript);
        filter_cross_segment_repetitions(&mut transcript);
        assert_eq!(transcript.segments.len(), 3);
        assert!(transcript.segments.iter().all(|s| s.text == text));
    }

    /// P1-28 regression: `recover_processing_status_after_preservation_failure`
    /// must:
    /// 1. Skip mutation on `zero_row_update` (never clobbering another writer's
    ///    non-`Processing` status).
    /// 2. Refuse to overwrite any row no longer in `Processing` (even for other
    ///    conflict reasons).
    /// 3. Transition a brand-new `Processing` row with no persisted transcript
    ///    to `Failed` (never `Completed`).
    /// 4. Transition a `Processing` row that already has a persisted transcript
    ///    (re-transcription) to `Completed`.
    #[test]
    fn preservation_failed_status_recovery_respects_processing_guard_and_transcript_presence() {
        let db = medical_db::Database::open_in_memory().unwrap();
        let conn = db.conn().unwrap();

        // Case 1: `zero_row_update` skips mutation even if row is Failed or Processing.
        let mut rec_zero = medical_core::types::recording::Recording::new(
            "zero.wav",
            std::path::PathBuf::from("/tmp/zero.wav"),
        );
        rec_zero.status = ProcessingStatus::Failed {
            error: "concurrent cancel".into(),
            retry_count: 0,
        };
        RecordingsRepo::insert(&conn, &rec_zero).unwrap();
        let updated = recover_processing_status_after_preservation_failure(
            &conn,
            &rec_zero.id,
            "zero_row_update",
        )
        .unwrap();
        assert!(!updated, "zero_row_update must skip status mutation");
        let after_zero = RecordingsRepo::get_by_id(&conn, &rec_zero.id).unwrap();
        assert!(
            matches!(
                after_zero.status,
                ProcessingStatus::Failed { ref error, .. } if error == "concurrent cancel"
            ),
            "existing Failed status must stay untouched: {:?}",
            after_zero.status
        );

        // Case 2: Non-Processing row is never clobbered even on other reasons.
        let updated_non_proc =
            recover_processing_status_after_preservation_failure(&conn, &rec_zero.id, "update")
                .unwrap();
        assert!(
            !updated_non_proc,
            "row not in Processing must not be overwritten"
        );
        let after_non_proc = RecordingsRepo::get_by_id(&conn, &rec_zero.id).unwrap();
        assert!(matches!(
            after_non_proc.status,
            ProcessingStatus::Failed { ref error, .. } if error == "concurrent cancel"
        ));

        // Case 3: Processing row with NO persisted transcript transitions to Failed.
        let mut rec_new = medical_core::types::recording::Recording::new(
            "new.wav",
            std::path::PathBuf::from("/tmp/new.wav"),
        );
        rec_new.status = ProcessingStatus::Processing {
            started_at: Utc::now(),
        };
        RecordingsRepo::insert(&conn, &rec_new).unwrap();
        let updated_new =
            recover_processing_status_after_preservation_failure(&conn, &rec_new.id, "update")
                .unwrap();
        assert!(updated_new, "Processing row should be recovered");
        let after_new = RecordingsRepo::get_by_id(&conn, &rec_new.id).unwrap();
        assert!(
            matches!(after_new.status, ProcessingStatus::Failed { .. }),
            "recording with no persisted transcript must transition to Failed, not Completed: {:?}",
            after_new.status
        );

        // Case 4: Processing row WITH an already-persisted transcript (re-transcription)
        // transitions back to Completed.
        let mut rec_retrans = medical_core::types::recording::Recording::new(
            "retrans.wav",
            std::path::PathBuf::from("/tmp/retrans.wav"),
        );
        rec_retrans.transcript = Some("Existing persisted transcript".into());
        rec_retrans.status = ProcessingStatus::Processing {
            started_at: Utc::now(),
        };
        RecordingsRepo::insert(&conn, &rec_retrans).unwrap();
        let updated_retrans =
            recover_processing_status_after_preservation_failure(&conn, &rec_retrans.id, "update")
                .unwrap();
        assert!(updated_retrans);
        let after_retrans = RecordingsRepo::get_by_id(&conn, &rec_retrans.id).unwrap();
        assert!(
            matches!(after_retrans.status, ProcessingStatus::Completed { .. }),
            "re-transcription with persisted transcript should recover to Completed: {:?}",
            after_retrans.status
        );
    }

    /// P0-4 & P1-27 regression: `transcribe_recording_inner` must never log
    /// `%recording.audio_path.display()`, `%candidate.display()`, or
    /// `wav_path.display()`, must reserve retry capacity before writing
    /// `Processing`, and must offload `AudioArtifactsRepo::state` onto
    /// `spawn_blocking` (P2-24).
    #[test]
    fn transcribe_recording_inner_phi_safe_and_pre_stt_guard_invariants() {
        let src = include_str!("inner.rs");
        let fn_start = src
            .find("pub async fn transcribe_recording_inner(")
            .expect("transcribe_recording_inner present");
        let fn_end = src[fn_start..]
            .find("fn recover_processing_status_after_preservation_failure(")
            .expect("helper present");
        let body = &src[fn_start..fn_start + fn_end];

        // P0-4: no audio_path / candidate / wav_path display in logs or errors.
        assert!(
            !body.contains("audio_path.display()"),
            "transcribe_recording_inner must not format audio_path.display()"
        );
        assert!(
            !body.contains("candidate.display()"),
            "transcribe_recording_inner must not format candidate.display()"
        );
        assert!(
            !body.contains("wav_path.display()"),
            "transcribe_recording_inner must not format wav_path.display()"
        );

        // P1-27: retry capacity must be reserved BEFORE setting Processing.
        let reserve_pos = body
            .find("reserve_retry_capacity")
            .expect("reserve_retry_capacity present");
        let processing_pos = body
            .find("ProcessingStatus::Processing")
            .expect("Processing write present");
        assert!(
            reserve_pos < processing_pos,
            "reserve_retry_capacity must run before setting ProcessingStatus::Processing"
        );

        // P2-24: AudioArtifactsRepo::state runs inside spawn_blocking (not raw state.db.conn()).
        assert!(
            !body.contains("state.db.conn()?"),
            "transcribe_recording_inner must not call state.db.conn() directly on async worker"
        );

        // High #10-4: no raw error Display (`error = %e`, `{e}` in warn) in
        // `transcribe_recording_inner` or `emit_diarization_outcome_warnings`.
        assert!(
            !body.contains("error = %e"),
            "transcribe_recording_inner must log error_kind, never raw error = %e"
        );
        assert!(
            !body.contains("skipping corrections: {e}"),
            "remote vocab warning must log error_kind, never raw {{e}}"
        );

        let warn_start = src
            .find("fn emit_diarization_outcome_warnings(")
            .expect("emit_diarization_outcome_warnings present");
        let warn_end = src[warn_start..]
            .find("pub(crate) const REASON_MODELS_UNAVAILABLE")
            .expect("next const present");
        let warn_body = &src[warn_start..warn_start + warn_end];
        assert!(
            !warn_body.contains("error = %reason"),
            "emit_diarization_outcome_warnings must log bounded reason_code, never raw error = %reason"
        );

        // High #10-1: silent hallucination guard precedes repetition filters.
        let hall_pos = body
            .find("is_silent_whisper_hallucination(&transcript, rms)")
            .expect("silent hallucination check present");
        let seg_filter_pos = body
            .find("filter_segment_repetitions(&mut transcript)")
            .expect("filter_segment_repetitions present");
        assert!(
            hall_pos < seg_filter_pos,
            "silent hallucination guard must run BEFORE filter_segment_repetitions"
        );

        // High #10-2: standalone calls acquire pipeline_cancels slot.
        assert!(
            body.contains("acquire_pipeline_cancel_slot"),
            "transcribe_recording_inner must acquire pipeline_cancels slot for standalone calls"
        );

        // Medium #10-6: WAV read holds ArtifactAccess::Capture.
        assert!(
            body.contains("try_acquire_artifact_guard(&data_dir, ArtifactAccess::Capture)"),
            "transcribe_recording_inner must hold ArtifactAccess::Capture across artifact state + WAV read"
        );
    }

    struct ScriptedLocalAi {
        responses: std::sync::Mutex<std::collections::VecDeque<AppResult<String>>>,
    }

    impl ScriptedLocalAi {
        fn new(responses: Vec<AppResult<String>>) -> Self {
            Self {
                responses: std::sync::Mutex::new(responses.into()),
            }
        }
    }

    #[async_trait::async_trait]
    impl medical_core::traits::AiProvider for ScriptedLocalAi {
        fn name(&self) -> &str {
            "ollama"
        }

        async fn available_models(&self) -> AppResult<Vec<medical_core::types::ModelInfo>> {
            Ok(Vec::new())
        }

        async fn complete(
            &self,
            _request: medical_core::types::CompletionRequest,
        ) -> AppResult<medical_core::types::CompletionResponse> {
            let next = self
                .responses
                .lock()
                .unwrap()
                .pop_front()
                .expect("unexpected extra AI call")?;
            Ok(medical_core::types::CompletionResponse {
                content: next,
                model: "qwen3:8b".into(),
                usage: medical_core::types::UsageInfo::default(),
                tool_calls: Vec::new(),
                finish_reason: None,
            })
        }

        async fn complete_stream(
            &self,
            _request: medical_core::types::CompletionRequest,
        ) -> AppResult<
            Box<
                dyn futures_util::Stream<Item = AppResult<medical_core::types::StreamChunk>>
                    + Send
                    + Unpin,
            >,
        > {
            Err(AppError::ai_provider("unused in test"))
        }

        async fn complete_with_tools(
            &self,
            _request: medical_core::types::CompletionRequest,
            _tools: Vec<medical_core::types::ToolDef>,
        ) -> AppResult<medical_core::types::ToolCompletionResponse> {
            Err(AppError::ai_provider("unused in test"))
        }
    }

    #[tokio::test]
    async fn opt_in_p5_refinement_applies_seam_shift_and_clinical_roles_verbatim() {
        let provider = ScriptedLocalAi::new(vec![
            Ok(r#"{"shifts":[{"boundary_index":0,"shift_words":1}],"reassignments":[]}"#.into()),
            Ok(
                r#"{"roles":{"Speaker 1":"Clinician","Speaker 2":"Patient"},"confidence":"high"}"#
                    .into(),
            ),
        ]);
        let segments = vec![
            TranscriptSegment {
                text: "How long have you had this cough? Since".into(),
                start: 0.0,
                end: 3.0,
                speaker: Some("Speaker 1".into()),
                confidence: None,
            },
            TranscriptSegment {
                text: "Tuesday morning and it gets worse at night.".into(),
                start: 3.0,
                end: 6.0,
                speaker: Some("Speaker 2".into()),
                confidence: None,
            },
        ];

        let (refined, changed) = apply_opt_in_diarization_refinement(
            &provider,
            "qwen3:8b",
            segments.clone(),
            true,
            true,
            &CancellationToken::new(),
        )
        .await;
        assert!(changed);
        assert!(medical_processing::diar_refine::verify_verbatim_text(
            &segments, &refined
        ));
        assert_eq!(refined[0].speaker.as_deref(), Some("Clinician"));
        assert_eq!(refined[0].text, "How long have you had this cough?");
        assert_eq!(refined[1].speaker.as_deref(), Some("Patient"));
        assert_eq!(
            refined[1].text,
            "Since Tuesday morning and it gets worse at night."
        );
    }

    #[tokio::test]
    async fn opt_in_p5_refinement_preserves_original_segments_on_provider_error_or_low_confidence()
    {
        let provider = ScriptedLocalAi::new(vec![
            Err(AppError::ai_provider("local server offline")),
            Ok(
                r#"{"roles":{"Speaker 1":"Clinician","Speaker 2":"Patient"},"confidence":"low"}"#
                    .into(),
            ),
        ]);
        let segments = vec![
            TranscriptSegment {
                text: "Hello there.".into(),
                start: 0.0,
                end: 1.0,
                speaker: Some("Speaker 1".into()),
                confidence: None,
            },
            TranscriptSegment {
                text: "Hi doctor.".into(),
                start: 1.0,
                end: 2.0,
                speaker: Some("Speaker 2".into()),
                confidence: None,
            },
        ];

        let (refined, changed) = apply_opt_in_diarization_refinement(
            &provider,
            "qwen3:8b",
            segments.clone(),
            true,
            true,
            &CancellationToken::new(),
        )
        .await;
        assert!(!changed);
        assert_eq!(refined.len(), 2);
        assert_eq!(refined[0].speaker.as_deref(), Some("Speaker 1"));
        assert_eq!(refined[1].speaker.as_deref(), Some("Speaker 2"));
        assert_eq!(refined[0].text, segments[0].text);
        assert_eq!(refined[1].text, segments[1].text);
    }

    #[test]
    fn extract_precomputed_diarization_prefers_raw_metadata_with_exclusive_turns() {
        let raw = PrecomputedDiarization {
            turns: vec![
                PrecomputedSpeakerTurn {
                    speaker_id: 0,
                    start: 0.0,
                    end: 4.5,
                },
                PrecomputedSpeakerTurn {
                    speaker_id: 1,
                    start: 3.8,
                    end: 8.0,
                },
            ],
            exclusive_turns: Some(vec![
                PrecomputedSpeakerTurn {
                    speaker_id: 0,
                    start: 0.0,
                    end: 4.1,
                },
                PrecomputedSpeakerTurn {
                    speaker_id: 1,
                    start: 4.1,
                    end: 8.0,
                },
            ]),
            engine: "community-1".to_string(),
        };
        // Even if pass-1 Whisper produced empty segments (triggering beam-search
        // retry), raw acoustic turns + exclusive_turns must be preserved intact.
        let transcript = Transcript {
            text: String::new(),
            segments: Vec::new(),
            language: Some("en".into()),
            duration_seconds: Some(8.0),
            provider: "local".into(),
            metadata: serde_json::json!({
                "diarization_attempted": true,
                "diarization_failed": serde_json::Value::Null,
                "diarization_engine": "community-1",
                "diarization_raw": raw,
            }),
        };

        let extracted = extract_precomputed_diarization_from_transcript(&transcript)
            .expect("raw diarization metadata must survive empty pass-1 segments");
        assert_eq!(extracted, raw);
    }

    /// Regression (#26.2): mid-STT `AppError::Cancelled` in both pass-1 and
    /// beam-search retry arms must propagate `AppError::Cancelled` (never
    /// convert to `AppError::Processing`), clear DB `Processing` state, and
    /// emit `"failed"` on `transcription-progress` to clear the UI spinner.
    #[tokio::test]
    async fn handle_stt_transcribe_error_preserves_cancelled_offline_and_wraps_failures() {
        use medical_db::Database;
        use std::path::PathBuf;

        let db = Arc::new(Database::open_in_memory().unwrap());

        let mk_processing_rec = |name: &str| {
            let mut rec = medical_core::types::recording::Recording::new(
                name,
                PathBuf::from(format!("/tmp/{name}")),
            );
            rec.status = ProcessingStatus::Processing {
                started_at: Utc::now(),
            };
            let conn = db.conn().unwrap();
            RecordingsRepo::insert(&conn, &rec).unwrap();
            rec
        };

        // 1. Pass-1 mid-STT cancellation.
        let rec1 = mk_processing_rec("cancel-pass1.wav");
        let mut events1 = Vec::new();
        let err1 = handle_stt_transcribe_error(
            &db,
            rec1.clone(),
            rec1.id,
            AppError::Cancelled,
            false,
            |stage| events1.push(stage.to_string()),
        )
        .await;
        assert!(matches!(err1, AppError::Cancelled), "got {err1:?}");
        assert_eq!(events1, vec!["cancelled"]);
        let saved1 = RecordingsRepo::get_by_id(&db.conn().unwrap(), &rec1.id).unwrap();
        assert!(matches!(
            saved1.status,
            ProcessingStatus::Failed { ref error, .. } if error.contains("cancelled during STT")
        ));

        // 2. Beam-search retry mid-STT cancellation.
        let rec2 = mk_processing_rec("cancel-retry.wav");
        let mut events2 = Vec::new();
        let err2 = handle_stt_transcribe_error(
            &db,
            rec2.clone(),
            rec2.id,
            AppError::Cancelled,
            true,
            |stage| events2.push(stage.to_string()),
        )
        .await;
        assert!(matches!(err2, AppError::Cancelled), "got {err2:?}");
        assert_eq!(events2, vec!["cancelled"]);
        let saved2 = RecordingsRepo::get_by_id(&db.conn().unwrap(), &rec2.id).unwrap();
        assert!(matches!(
            saved2.status,
            ProcessingStatus::Failed { ref error, .. } if error.contains("cancelled during STT retry")
        ));

        // 3. EndpointOffline preserves variant and does NOT emit `"failed"`.
        let rec3 = mk_processing_rec("offline.wav");
        let mut events3 = Vec::new();
        let err3 = handle_stt_transcribe_error(
            &db,
            rec3.clone(),
            rec3.id,
            AppError::EndpointOffline {
                service: medical_core::error::ServiceKind::RemoteStt,
                endpoint: "http://127.0.0.1:8178".into(),
                reason: medical_core::error::OfflineReason::ConnectionRefused,
                provider_name: "remote".into(),
            },
            false,
            |stage| events3.push(stage.to_string()),
        )
        .await;
        assert!(
            matches!(
                err3,
                AppError::EndpointOffline {
                    service: medical_core::error::ServiceKind::RemoteStt,
                    ..
                }
            ),
            "got {err3:?}"
        );
        assert!(events3.is_empty(), "EndpointOffline must not emit failed");
        let saved3 = RecordingsRepo::get_by_id(&db.conn().unwrap(), &rec3.id).unwrap();
        assert!(matches!(saved3.status, ProcessingStatus::Failed { .. }));

        // 4. Generic STT provider failure converts to AppError::Processing and emits `"failed"`.
        let rec4 = mk_processing_rec("provider-err.wav");
        let mut events4 = Vec::new();
        let err4 = handle_stt_transcribe_error(
            &db,
            rec4.clone(),
            rec4.id,
            AppError::stt_provider("whisper crashed"),
            true,
            |stage| events4.push(stage.to_string()),
        )
        .await;
        assert!(
            matches!(
                err4,
                AppError::Processing { ref message, .. } if message.contains("Transcription retry failed:")
            ),
            "got {err4:?}"
        );
        assert_eq!(events4, vec!["failed"]);
    }

    /// Regression (#26.2): cancelling mid-retry inside `stt.transcribe` returns
    /// `Err(AppError::Cancelled)` from `retry_empty_first_pass_with_beam_search`
    /// and routes cleanly to `AppError::Cancelled` via `handle_stt_transcribe_error`.
    #[tokio::test]
    async fn beam_search_retry_mid_stt_cancel_routes_to_cancelled() {
        use medical_core::types::{AudioStream, TranscriptChunk};
        use medical_db::Database;
        use std::path::PathBuf;

        struct CancellingStt;

        #[async_trait::async_trait]
        impl medical_core::traits::SttProvider for CancellingStt {
            fn name(&self) -> &str {
                "local"
            }

            fn supports_streaming(&self) -> bool {
                false
            }

            fn supports_diarization(&self) -> bool {
                false
            }

            async fn transcribe(
                &self,
                _audio: AudioData,
                _config: SttConfig,
                _cancel: CancellationToken,
            ) -> AppResult<Transcript> {
                Err(AppError::Cancelled)
            }

            async fn transcribe_stream(
                &self,
                _stream: AudioStream,
                _config: SttConfig,
            ) -> AppResult<
                Box<dyn futures_util::Stream<Item = AppResult<TranscriptChunk>> + Send + Unpin>,
            > {
                Err(AppError::stt_provider("unused in test"))
            }
        }

        let stt: Arc<dyn medical_core::traits::SttProvider + Send + Sync> = Arc::new(CancellingStt);
        let audio = AudioData {
            samples: vec![0.1; 16_000],
            sample_rate: 16_000,
            channels: 1,
        };
        let first_pass = Transcript {
            text: String::new(),
            segments: Vec::new(),
            language: Some("en".into()),
            duration_seconds: Some(1.0),
            provider: "local".into(),
            metadata: serde_json::Value::Null,
        };

        let retry_err = retry_empty_first_pass_with_beam_search(
            &stt,
            &audio,
            &SttConfig::default(),
            &CancellationToken::new(),
            &first_pass,
            "",
            0.1,
        )
        .await
        .expect_err("mid-retry cancellation must propagate Err");
        assert!(matches!(retry_err, AppError::Cancelled));

        let db = Arc::new(Database::open_in_memory().unwrap());
        let mut rec =
            medical_core::types::recording::Recording::new("r.wav", PathBuf::from("/tmp/r.wav"));
        rec.status = ProcessingStatus::Processing {
            started_at: Utc::now(),
        };
        RecordingsRepo::insert(&db.conn().unwrap(), &rec).unwrap();

        let mut events = Vec::new();
        let routed =
            handle_stt_transcribe_error(&db, rec.clone(), rec.id, retry_err, true, |stage| {
                events.push(stage.to_string())
            })
            .await;
        assert!(matches!(routed, AppError::Cancelled));
        assert_eq!(events, vec!["cancelled"]);
    }

    /// #9.2: stale-path relocation MUST fail closed when the prior artifact
    /// state was `FINALIZED` and the relocated candidate is plaintext or
    /// unverifiable (never downgrading `FINALIZED` to `PENDING` and permitting
    /// plaintext fallback). A genuine FE1 ciphertext relocates and re-finalizes.
    #[test]
    fn stale_path_relocation_fails_closed_for_finalized_plaintext_and_accepts_aead() {
        use medical_db::Database;
        use medical_db::audio_artifacts::{AudioArtifactsRepo, AudioLifecycle, EvidenceCategory};

        let _mock = crate::testutil::KeychainMockGuard::fixed_db_key([0x66u8; 32]);
        let tmp = tempfile::tempdir().expect("tempdir");
        let data_dir = tmp.path().join("data");
        let recordings_dir = data_dir.join("recordings");
        std::fs::create_dir_all(&recordings_dir).unwrap();

        let db = Database::open_in_memory().expect("db");
        let stale_path = tmp.path().join("old_dir").join("visit.wav");

        // 1. Seed a recording with a FINALIZED artifact at the stale path.
        let rec = {
            use medical_db::audio_artifacts::{AudioObligation, AudioPlacement};
            let conn = db.conn().unwrap();
            let rec =
                medical_core::types::recording::Recording::new("visit.wav", stale_path.clone());
            RecordingsRepo::insert(&conn, &rec).unwrap();
            let orig_tmp = tmp.path().join("orig_seed.wav");
            medical_security::file_crypto::encrypt_file(&orig_tmp, b"RIFForig").unwrap();
            let original_cipher = std::fs::read(&orig_tmp).unwrap();
            let reservation = AudioArtifactsRepo::reserve(
                &conn,
                &rec.id,
                AudioObligation::Required,
                AudioPlacement::RequiredHere,
                EvidenceCategory::LocalCapture,
                None,
            )
            .unwrap();
            let generation = AudioArtifactsRepo::publish_binding(
                &conn,
                &rec.id,
                &stale_path,
                Some(original_cipher.len() as u64),
                &reservation.generation,
                EvidenceCategory::LocalCapture,
                None,
            )
            .unwrap();
            let evidence =
                medical_db::audio_artifacts::VerifiedAeadEvidence::from_fully_authenticated_ciphertext(
                    &original_cipher,
                );
            AudioArtifactsRepo::finalize(
                &conn,
                &rec.id,
                &generation,
                &evidence,
                EvidenceCategory::LocalCapture,
            )
            .unwrap();
            rec
        };

        // 2. Place a PLAINTEXT file at the relocated candidate path — must FAIL
        //    CLOSED and keep `audio_artifact_state` in `FINALIZED`.
        let candidate = recordings_dir.join("visit.wav");
        std::fs::write(&candidate, b"RIFFplaintext_tampered_audio").unwrap();

        let err = resolve_and_relocate_stale_audio_path(&db, &data_dir, rec.id, &stale_path)
            .expect_err("finalized artifact must refuse plaintext relocation");
        assert!(
            format!("{err}").contains("AEAD"),
            "expected AEAD refusal, got: {err}"
        );
        {
            let conn = db.conn().unwrap();
            let state = AudioArtifactsRepo::state(&conn, &rec.id).unwrap().unwrap();
            assert_eq!(
                state.lifecycle,
                AudioLifecycle::Finalized,
                "failed relocation must NOT downgrade FINALIZED to PENDING"
            );
            assert!(state.ciphertext_sha256.is_some());
        }

        // 3. Replace candidate with genuine FE1 ciphertext — relocation must
        //    succeed and leave the artifact FINALIZED with updated evidence.
        medical_security::file_crypto::encrypt_file(&candidate, b"RIFFrealencrypted").unwrap();
        let relocated = resolve_and_relocate_stale_audio_path(&db, &data_dir, rec.id, &stale_path)
            .expect("valid AEAD ciphertext must relocate cleanly")
            .expect("expected Some(candidate)");
        assert_eq!(relocated, candidate);
        {
            let conn = db.conn().unwrap();
            let state = AudioArtifactsRepo::state(&conn, &rec.id).unwrap().unwrap();
            assert_eq!(state.lifecycle, AudioLifecycle::Finalized);
            assert!(state.ciphertext_sha256.is_some());
        }
    }

    /// #9.1: `publish_transcript_output` must NOT enqueue terminal lifecycle
    /// refusals (`"not_active"` / `"incarnation"`) into `retry_drafts`, so
    /// `persist_all_retry_drafts()` never deadlocks Quit/Close/Restart.
    #[tokio::test]
    async fn publish_transcript_output_does_not_enqueue_not_active_or_incarnation_in_retry_drafts()
    {
        let (state, rec_id_str) =
            crate::commands::generation::test_helpers::build_test_state_with_recording(
                medical_core::types::settings::AppConfig::default(),
                "",
            )
            .await;
        let rec_id = Uuid::parse_str(&rec_id_str).unwrap();
        let snap = capture_start_snapshot(
            &state.db,
            &rec_id,
            ContentField::Transcript,
            &[],
            "local",
            "",
            "transcript",
        )
        .unwrap();

        // Soft-delete the recording before publish completes -> "not_active".
        {
            let conn = state.db.conn().unwrap();
            RecordingsRepo::soft_delete(&conn, &rec_id).unwrap();
        }

        let res = state
            .edit_coordinator
            .reserve_retry_capacity_with_mode(true)
            .unwrap();
        let transcript = Transcript {
            text: "Hello world".into(),
            segments: vec![],
            language: Some("en".into()),
            duration_seconds: Some(1.0),
            provider: "local".into(),
            metadata: serde_json::Value::Null,
        };
        let out = publish_transcript_output(
            &state,
            None,
            snap.clone(),
            transcript.clone(),
            "Hello world".into(),
            DiarizationOutcome::NotRequested,
            res,
        )
        .await;
        assert!(matches!(
            out,
            ProducerPublishOutcome::PreservationFailed { ref conflict_reason, .. }
                if conflict_reason == "not_active"
        ));
        assert_eq!(
            state.edit_coordinator.retry_draft_count(),
            0,
            "not_active must never be enqueued in retry_drafts"
        );
        assert_eq!(state.edit_coordinator.persist_all_retry_drafts().await, 0);

        // Now purge and reinsert under a new incarnation -> "incarnation".
        {
            let conn = state.db.conn().unwrap();
            RecordingsRepo::purge_soft_deleted(&conn, &[rec_id]).unwrap();
            let mut replacement = medical_core::types::recording::Recording::new(
                "reinserted.wav",
                std::path::PathBuf::from("reinserted.wav"),
            );
            replacement.id = rec_id;
            RecordingsRepo::insert(&conn, &replacement).unwrap();
        }
        let res2 = state
            .edit_coordinator
            .reserve_retry_capacity_with_mode(true)
            .unwrap();
        let out2 = publish_transcript_output(
            &state,
            None,
            snap,
            transcript,
            "Hello world".into(),
            DiarizationOutcome::NotRequested,
            res2,
        )
        .await;
        assert!(matches!(
            out2,
            ProducerPublishOutcome::PreservationFailed { ref conflict_reason, .. }
                if conflict_reason == "incarnation"
        ));
        assert_eq!(
            state.edit_coordinator.retry_draft_count(),
            0,
            "incarnation refusal must never be enqueued in retry_drafts"
        );
        assert_eq!(state.edit_coordinator.persist_all_retry_drafts().await, 0);
    }

    #[tokio::test]
    async fn remote_stt_busy_503_emits_waiting_stage_and_supports_cancel_mid_backoff() {
        use medical_core::types::stt::{AudioData, SttConfig};
        use medical_stt_providers::remote_provider::RemoteSttProvider;
        use std::path::PathBuf;
        use std::sync::Mutex;
        use tauri::Listener as _;
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        // First request returns 503 with short Retry-After; second succeeds with PHI-bearing text
        // so we can also assert zero PHI leaks into emitted stage events.
        Mock::given(method("POST"))
            .and(path("/v1/audio/transcriptions"))
            .respond_with(ResponseTemplate::new(503).insert_header("Retry-After", "0"))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/v1/audio/transcriptions"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({ "text": "PATIENT_PHI_SECRET_42" })),
            )
            .up_to_n_times(1)
            .mount(&server)
            .await;

        let port = server.address().port();
        let provider: Arc<dyn medical_core::traits::SttProvider + Send + Sync> = Arc::new(
            RemoteSttProvider::new(
                "127.0.0.1",
                port,
                "whisper-1",
                false,
                None,
                PathBuf::new(),
                PathBuf::new(),
            )
            .expect("build remote STT provider"),
        );
        let app = tauri::test::mock_app();
        let stages: Arc<Mutex<Vec<serde_json::Value>>> = Arc::new(Mutex::new(Vec::new()));
        let stages_clone = Arc::clone(&stages);
        app.listen("transcription-stage", move |event| {
            let val: serde_json::Value =
                serde_json::from_str(event.payload()).expect("json payload");
            stages_clone.lock().unwrap().push(val);
        });

        let audio = AudioData {
            samples: vec![0.1; 1600],
            sample_rate: 16000,
            channels: 1,
        };
        let transcript = transcribe_with_wait_stage(
            app.handle(),
            "rec-busy-1",
            &provider,
            audio.clone(),
            SttConfig::default(),
            CancellationToken::new(),
        )
        .await
        .expect("remote STT should succeed after 503 retry");
        assert!(transcript.text.contains("PATIENT_PHI_SECRET_42"));

        {
            let emitted = stages.lock().unwrap();
            assert!(
                emitted
                    .iter()
                    .any(|v| v["recordingId"] == "rec-busy-1" && v["stage"] == "waiting"),
                "expected waiting stage event, got: {:?}",
                *emitted
            );
            assert!(
                emitted
                    .iter()
                    .any(|v| v["recordingId"] == "rec-busy-1" && v["stage"] == "transcribing"),
                "expected transcribing stage restored after wait, got: {:?}",
                *emitted
            );
            for v in emitted.iter() {
                assert!(
                    !v.to_string().contains("PATIENT_PHI_SECRET_42"),
                    "stage event must never leak PHI: {v}"
                );
            }
        }

        // Second scenario: persistent 503 with long Retry-After cancelled mid-backoff.
        let server2 = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/audio/transcriptions"))
            .respond_with(ResponseTemplate::new(503).insert_header("Retry-After", "30"))
            .mount(&server2)
            .await;
        let port2 = server2.address().port();
        let provider2: Arc<dyn medical_core::traits::SttProvider + Send + Sync> = Arc::new(
            RemoteSttProvider::new(
                "127.0.0.1",
                port2,
                "whisper-1",
                false,
                None,
                PathBuf::new(),
                PathBuf::new(),
            )
            .expect("build remote STT provider 2"),
        );
        let cancel = CancellationToken::new();
        let cancel_trigger = cancel.clone();
        let app2 = tauri::test::mock_app();
        let waiting_seen = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let waiting_seen_cb = Arc::clone(&waiting_seen);
        app2.listen("transcription-stage", move |event| {
            let val: serde_json::Value =
                serde_json::from_str(event.payload()).expect("json payload");
            if val["stage"] == "waiting" {
                waiting_seen_cb.store(true, std::sync::atomic::Ordering::Relaxed);
                cancel_trigger.cancel();
            }
        });

        let started = std::time::Instant::now();
        let err = transcribe_with_wait_stage(
            app2.handle(),
            "rec-busy-cancel",
            &provider2,
            audio,
            SttConfig::default(),
            cancel,
        )
        .await
        .expect_err("cancelled mid-backoff must return Err(Cancelled)");
        assert!(
            matches!(err, AppError::Cancelled),
            "expected AppError::Cancelled, got: {err:?}"
        );
        assert!(
            waiting_seen.load(std::sync::atomic::Ordering::Relaxed),
            "waiting stage should fire before cancel"
        );
        assert!(
            started.elapsed() < std::time::Duration::from_secs(5),
            "cancel mid-backoff must abort promptly, took {:?}",
            started.elapsed()
        );
    }
}
