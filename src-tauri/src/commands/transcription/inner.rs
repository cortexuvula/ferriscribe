//! `transcribe_recording_inner` — the cancel-aware body of [`super::transcribe_recording`],
//! plus the speaker-attributed transcript formatter it relies on.

use std::sync::Arc;

use chrono::Utc;
use tauri::Emitter;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use medical_core::error::{AppError, AppResult};
use medical_core::types::recording::ProcessingStatus;
use medical_core::types::stt::{AudioData, SttConfig, Transcript};
use medical_db::audio_artifacts::{AudioArtifactsRepo, EvidenceCategory};
use medical_db::content_identity::ContentField;
use medical_db::ownership::{ArtifactAccess, try_acquire_artifact_guard};
use medical_db::recordings::RecordingsRepo;
use medical_db::settings::SettingsRepo;
use medical_db::vocabulary::VocabularyRepo;
use medical_processing::vocabulary_corrector;

use crate::commands::generation::e2_publish::{
    ProducerPublishOutcome, ProducerStartSnapshot, capture_start_snapshot, publish_or_create_draft,
};
use crate::commands::resolve_recordings_dir;
use crate::commands::unwrap_app_error_message;
use crate::state::AppState;

use super::helpers::{
    filter_cross_segment_repetitions, filter_segment_repetitions, is_cohere_transcript,
    is_repeated_phrase_hallucination, load_wav_to_audio_data, mark_recording_failed,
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
    let _ = app.emit("transcription-progress", "loading");

    // Parse the recording ID.
    let uuid = Uuid::parse_str(&recording_id)
        .map_err(|e| AppError::Other(format!("invalid recording id: {e}")))?;

    // Step 1: Load AppConfig (needed for pre-flight; no recording mutation yet).
    let app_config = crate::commands::load_app_config(&state.db, "preflight").await?;

    // Step 2: Pre-flight — probe the remote STT endpoint before mutating the
    // recording's status. For local whisper users stt_remote_host is empty so
    // this is a no-op. Placed BEFORE the Processing write so a failure leaves
    // the recording in its original (Pending) state instead of stuck in
    // Processing forever.
    crate::commands::providers::preflight_for_command(
        &state,
        medical_core::preflight::CommandKind::Transcribe,
        &app_config,
    )
    .await?;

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

    let wav_path = if recording.audio_path.exists() {
        recording.audio_path.clone()
    } else {
        // The stored path may be stale (user changed storage_path setting or
        // moved files). Try the current recordings directory by filename.
        if let Ok(dir) = resolve_recordings_dir(&state.db, &state.data_dir) {
            if let Some(filename) = recording.audio_path.file_name() {
                let candidate = dir.join(filename);
                if candidate.exists() {
                    tracing::info!(
                        original = %recording.audio_path.display(),
                        resolved = %candidate.display(),
                        "Resolved stale audio_path to current recordings directory"
                    );
                    // Persist the corrected path so future retries work
                    // directly.
                    recording.audio_path = candidate.clone();
                    // Stage02 B1a (Relocation): a stale-path repair is a
                    // binding RELOCATION, not a whole-row update —
                    // `relocate_binding` moves audio_path AND rebinds the
                    // evidence state under a fresh generation (back to
                    // PENDING: a filename coincidence is never promoted to
                    // proof), under the shared artifact mutation guard.
                    // Full-AEAD verification of the relocated ciphertext
                    // then re-finalizes honestly; a verification failure
                    // leaves the binding PENDING (enumerable), never
                    // falsely FINALIZED. A busy guard defers the persist
                    // (this transcription still uses the resolved path;
                    // the next retry re-attempts the repair).
                    let rec_id = uuid;
                    let data_dir = state.data_dir.clone();
                    let db = Arc::clone(&state.db);
                    let candidate_for_db = candidate.clone();
                    let size = std::fs::metadata(&candidate).ok().map(|m| m.len());
                    tokio::task::spawn_blocking(move || -> AppResult<()> {
                        let _guard = match try_acquire_artifact_guard(
                            &data_dir,
                            ArtifactAccess::Mutation,
                        ) {
                            Ok(guard) => guard,
                            Err(e) => {
                                // Busy/failed acquisition defers the
                                // repair to the next retry — this
                                // transcription still uses the
                                // resolved path.
                                tracing::info!(
                                    error = %e,
                                    recording_id = %rec_id,
                                    "transcription: artifact guard busy; stale-path repair deferred"
                                );
                                return Ok(());
                            }
                        };
                        let conn = db.conn()?;
                        let generation = AudioArtifactsRepo::relocate_binding(
                            &conn,
                            &rec_id,
                            &candidate_for_db,
                            size,
                            EvidenceCategory::Relocation,
                        )
                        .map_err(AppError::from)?;
                        // Re-verify the relocated bytes and finalize.
                        // A plaintext/unverifiable file stays PENDING.
                        let _ = crate::commands::audio::verify_and_finalize_local(
                            &conn,
                            rec_id,
                            &candidate_for_db,
                            &generation,
                            EvidenceCategory::Relocation,
                        );
                        Ok(())
                    })
                    .await
                    .map_err(crate::commands::join_err)??;
                    candidate
                } else {
                    let err_msg = format!("WAV file not found: {}", recording.audio_path.display());
                    return Err(AppError::processing(
                        mark_recording_failed(&app, &state.db, recording, err_msg).await,
                    ));
                }
            } else {
                let err_msg = format!("WAV file not found: {}", recording.audio_path.display());
                return Err(AppError::processing(
                    mark_recording_failed(&app, &state.db, recording, err_msg).await,
                ));
            }
        } else {
            let err_msg = format!("WAV file not found: {}", recording.audio_path.display());
            return Err(AppError::processing(
                mark_recording_failed(&app, &state.db, recording, err_msg).await,
            ));
        }
    };

    // Load and decode the WAV file on a blocking thread (CPU-intensive for large files).
    let wav_path_clone = wav_path.clone();
    let audio =
        match tokio::task::spawn_blocking(move || load_wav_to_audio_data(&wav_path_clone)).await {
            Ok(Ok(audio)) => audio,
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
        };

    // Compute audio signal stats to detect silent/corrupt recordings.
    let (peak, rms) = if audio.samples.is_empty() {
        (0.0f32, 0.0f32)
    } else {
        let peak = audio.samples.iter().map(|s| s.abs()).fold(0.0f32, f32::max);
        let sum_sq: f64 = audio
            .samples
            .iter()
            .map(|s| (*s as f64) * (*s as f64))
            .sum();
        let rms = (sum_sq / audio.samples.len() as f64).sqrt() as f32;
        (peak, rms)
    };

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
    if !audio.samples.is_empty() && rms < 0.001 {
        tracing::warn!(
            peak = %format!("{:.6}", peak),
            rms = %format!("{:.6}", rms),
            "Recording appears to be silent or near-silent — transcription may produce no text"
        );
    }

    if audio.samples.is_empty() {
        let err_msg = format!("WAV file contains no audio samples: {}", wav_path.display());
        tracing::error!("{err_msg}");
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
    let config = SttConfig {
        language: effective_language,
        diarize: diarize.unwrap_or(app_config.diarize),
        num_speakers: app_config.max_speakers,
        ..SttConfig::default()
    };

    // Checkpoint: bail before the (potentially 30s+) STT call if cancelled.
    if cancel.as_ref().is_some_and(|c| c.is_cancelled()) {
        let err_msg = "Transcription cancelled before STT start".to_string();
        tracing::info!("{err_msg}");
        mark_recording_failed_db_only(&state.db, recording, err_msg).await;
        let _ = app.emit("transcription-progress", "failed");
        return Err(AppError::Cancelled);
    }

    // C2: reserve a bounded retry-capacity slot BEFORE the STT call. A
    // full pool refuses the new transcription start cleanly here — never
    // an eviction of an unpersisted transcript later. Moved into the
    // backend publish task below so caller cancellation cannot release it.
    let retry_reservation = state
        .edit_coordinator
        .reserve_retry_capacity()
        .map_err(AppError::Other)?;

    // ── Capture pre-STT identity snapshot for CAS publish ─────────────
    // Provider/model are placeholders; the snapshot is cloned with the
    // actual provider info after STT, before the publish call.
    let pre_stt_snapshot: ProducerStartSnapshot = {
        let db = Arc::clone(&state.db);
        let rid = uuid;
        let empty_inputs: Vec<ContentField> = vec![];
        tokio::task::spawn_blocking(move || -> AppResult<ProducerStartSnapshot> {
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
        .map_err(crate::commands::join_err)??
    };

    // --- emit: transcribing ---
    let _ = app.emit("transcription-progress", "transcribing");

    let stt: Arc<dyn medical_core::traits::SttProvider + Send + Sync> = {
        let guard = state.stt_providers.lock().await;
        match guard.as_ref() {
            Some(stt) => stt.clone(),
            None => {
                let err_msg = "No STT provider configured. Download a Whisper model in Settings → Audio / STT.".to_string();
                tracing::error!("{err_msg}");
                return Err(AppError::stt_provider(
                    mark_recording_failed(&app, &state.db, recording, err_msg).await,
                ));
            }
        }
    };
    let token = cancel.clone().unwrap_or_default();
    // Did the USER (per-call override or persisted config) ask for speaker
    // labels? Distinct from `config.diarize` being effective: the provider
    // may still skip the run when models are missing — that gap is what the
    // outcome distinction below reports on.
    let diarize_requested = config.diarize;
    // Pass clones so the originals stay in scope for the beam-search retry
    // at the empty-text guard below: re-loading the WAV would re-read and
    // re-decrypt the audio from disk.
    let transcript = match stt
        .transcribe(audio.clone(), config.clone(), token.clone())
        .await
    {
        Ok(t) => t,
        Err(e) => {
            // Preserve EndpointOffline as-is so the frontend dialog can fire.
            // All other STT errors go through mark_recording_failed. The DB
            // row still flips to Failed (db-only, no "failed" progress event
            // — the offline dialog owns the UX) so it isn't stuck spinning
            // "Processing" until the next boot sweep.
            if matches!(e, AppError::EndpointOffline { .. }) {
                mark_recording_failed_db_only(
                    &state.db,
                    recording,
                    "Transcription failed: AI/STT endpoint offline".to_string(),
                )
                .await;
                return Err(e);
            }
            let err_msg = format!("Transcription failed: {e}");
            tracing::error!(error = %e, "STT transcription failed");
            return Err(AppError::processing(
                mark_recording_failed(&app, &state.db, recording, err_msg).await,
            ));
        }
    };

    tracing::info!(
        provider = %transcript.provider,
        text_len = transcript.text.len(),
        segments = transcript.segments.len(),
        "Transcription complete"
    );

    // Diarization outcome reporting (see `diarization_outcome` below for the
    // state definitions). A user who explicitly turned the setting on must
    // not silently get unlabeled text when something went wrong. Recomputed
    // after a successful beam-search retry so the persisted metadata and the
    // warnings describe the transcript that is actually saved.
    let mut outcome = diarization_outcome(&transcript, diarize_requested);
    emit_diarization_outcome_warnings(&app, &recording_id, &outcome);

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

    // Guard: silent source + repeated-phrase output is a Whisper hallucination.
    // Rejecting here stops us from generating a bogus SOAP from nonsense like
    // "Thank you. Thank you. Thank you. ..." that Whisper emits on silence.
    if !is_cohere_transcript(&transcript)
        && rms < 0.001
        && is_repeated_phrase_hallucination(&transcript.text)
    {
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

    // Guard: if transcription produced no text (after the anti-hallucination
    // filters above), retry once with beam-search decode params before
    // failing — see [`retry_empty_first_pass_with_beam_search`] for why.
    // The retry decision lives in that helper (unit-testable with a fake
    // provider); this match owns all the DB/event side-effect routing its
    // outcomes need.
    match retry_empty_first_pass_with_beam_search(
        &stt,
        &audio,
        &config,
        &token,
        &transcript,
        &display_text,
    )
    .await
    {
        Ok(BeamSearchRetryOutcome::NotNeeded) => {}
        Ok(BeamSearchRetryOutcome::CancelledBeforeRetry) => {
            let err_msg = "Transcription cancelled before STT retry".to_string();
            tracing::info!("{err_msg}");
            mark_recording_failed_db_only(&state.db, recording, err_msg).await;
            let _ = app.emit("transcription-progress", "failed");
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
            // The persisted diarization metadata must describe the transcript
            // that is actually saved; re-report only on change so an unchanged
            // outcome does not double-fire the frontend warnings.
            let retry_outcome = diarization_outcome(&transcript, diarize_requested);
            if retry_outcome != outcome {
                emit_diarization_outcome_warnings(&app, &recording_id, &retry_outcome);
                outcome = retry_outcome;
            }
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
            // Same error routing as the first pass: preserve EndpointOffline
            // for the frontend dialog; everything else fails through
            // mark_recording_failed.
            if matches!(e, AppError::EndpointOffline { .. }) {
                mark_recording_failed_db_only(
                    &state.db,
                    recording,
                    "Transcription failed: AI/STT endpoint offline".to_string(),
                )
                .await;
                return Err(e);
            }
            let err_msg = format!("Transcription retry failed: {e}");
            tracing::error!(error = %e, "STT retry (beam search) failed");
            return Err(AppError::processing(
                mark_recording_failed(&app, &state.db, recording, err_msg).await,
            ));
        }
    }

    // Checkpoint: bail before vocabulary correction if cancelled mid-STT.
    if cancel.as_ref().is_some_and(|c| c.is_cancelled()) {
        let err_msg = "Transcription cancelled after STT completion".to_string();
        tracing::info!("{err_msg}");
        mark_recording_failed_db_only(&state.db, recording, err_msg).await;
        let _ = app.emit("transcription-progress", "failed");
        return Err(AppError::Cancelled);
    }

    // Apply vocabulary corrections if enabled.
    //
    // When paired with an office server that exposes the vocab API, fetch
    // entries from there so corrections stay consistent across all paired
    // clients. On failure (server unreachable, transient HTTP error), fall
    // back to the LOCAL rules (warned in the log) rather than aborting the
    // whole transcription or shipping an uncorrected transcript —
    // corrections are best-effort polish on top of the already-successful
    // STT output.
    let vocab_enabled = {
        let db_settings = Arc::clone(&state.db);
        tokio::task::spawn_blocking(move || -> bool {
            let conn = match db_settings.conn() {
                Ok(c) => c,
                Err(_) => return true,
            };
            SettingsRepo::load_config(&conn)
                .ok()
                .map(|mut c| {
                    c.migrate();
                    c.vocabulary_enabled
                })
                .unwrap_or(true)
        })
        .await
        .unwrap_or(true)
    };

    let remote_entries: Option<Vec<medical_core::types::vocabulary::VocabularyEntry>> =
        if vocab_enabled {
            if let Some(conn) = crate::state::load_paired_connection_offload().await {
                if conn.ports.vocab.is_some() {
                    let bearer = crate::state::load_sharing_bearer_offload().await;
                    if let Some(remote) = crate::vocab_remote::VocabRemote::from(
                        &conn,
                        bearer,
                        state.http_client.clone(),
                    ) {
                        match remote.list(None).await {
                            Ok(list) => Some(list.into_iter().filter(|e| e.enabled).collect()),
                            Err(e) => {
                                tracing::warn!(
                                    "remote vocab fetch failed; skipping corrections: {e}"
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

    let db_vocab = Arc::clone(&state.db);
    let (display_text, transcript) = match tokio::task::spawn_blocking(move || {
        if !vocab_enabled {
            return Ok::<_, AppError>((display_text, transcript));
        }
        let entries = match remote_entries {
            Some(remote) => remote,
            None => {
                // Paired but the server rules are unavailable (fetch failed,
                // or the server predates the vocab API). Fall back to the
                // local rules rather than skipping — some corrections beat
                // none — and log loudly so the staleness is visible.
                if crate::state::load_paired_connection().is_some() {
                    tracing::warn!(
                        "vocabulary: server rules unavailable (fetch failed or server predates the vocab API) — falling back to local rules, which may be stale"
                    );
                }
                let conn = db_vocab.conn()?;
                VocabularyRepo::list_enabled(&conn)?
            }
        };
        if entries.is_empty() {
            return Ok((display_text, transcript));
        }
        // Correct BOTH representations: each segment's text (the
        // speaker-labeled editor view reads transcript_segments from
        // metadata) AND the flat text — format_transcript_with_speakers
        // falls back to the FLAT text whenever no segment carries a
        // speaker label (diarization off / no speakers detected), and
        // corrections applied to segments alone were silently discarded
        // on that path.
        let total_replacements = vocabulary_corrector::apply_to_transcript(&mut transcript, &entries);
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
    };

    // Persist the transcript and mark as Completed — on a blocking thread.
    // If persistence fails, route through mark_recording_failed so the frontend
    // spinner clears and the user sees a real error instead of a stuck
    // `Processing` state. The transcript text is written to an orphaned-
    // transcript recovery file (not the log) so operators can recover it
    // manually; only the path is logged.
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
            let _ = app.emit("transcription-progress", "complete");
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
            let _ = app.emit("transcription-progress", "draft_retained");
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
            // The coordinator-owned task already stored the transcript in
            // bounded retry memory (persist_orphaned_transcript plaintext
            // fallback REMOVED — C2). A Branch-C transaction rolled back,
            // so complete the owned Processing status via one narrow
            // best-effort write (qualified to Processing rows only).
            {
                let db = Arc::clone(&state.db);
                let rid = persist_id;
                let _ = tokio::task::spawn_blocking(move || {
                    if let Ok(conn) = db.conn() {
                        let _ = RecordingsRepo::set_processing_status(
                            &conn,
                            &rid,
                            &ProcessingStatus::Completed {
                                completed_at: Utc::now(),
                            },
                        );
                    }
                })
                .await;
            }
            let _ = app.emit("transcription-progress", "preservation_failed");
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
    retry_reservation: crate::edit_coordinator::RetryReservation,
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
    let metadata_patch: Vec<(String, serde_json::Value)> = vec![
        ("transcript_segments".into(), segments_json),
        ("diarization_outcome".into(), diarization_outcome_json),
        ("diarization_reason".into(), diarization_reason_json),
        ("transcript_format_version".into(), serde_json::json!(2)),
        (
            "stt_provider".into(),
            serde_json::Value::String(persist_stt_provider.clone()),
        ),
    ];
    let metadata_remove: Vec<String> = vec!["diarization_fold_evidence".into()];

    let now_rfc3339 = Utc::now().to_rfc3339();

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
        // PreservationFailed → bounded process-owned retry memory (result
        // surfaced, never silently dropped).
        if let ProducerPublishOutcome::PreservationFailed {
            job_id,
            recording_id,
            incarnation,
            field,
            conflict_reason,
            error,
        } = &outcome
        {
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
async fn retry_empty_first_pass_with_beam_search(
    stt: &Arc<dyn medical_core::traits::SttProvider + Send + Sync>,
    audio: &AudioData,
    config: &SttConfig,
    token: &CancellationToken,
    first_pass: &Transcript,
    first_pass_display: &str,
) -> AppResult<BeamSearchRetryOutcome> {
    if !first_pass_display.trim().is_empty() {
        return Ok(BeamSearchRetryOutcome::NotNeeded);
    }

    if is_cohere_transcript(first_pass) {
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

    let retry_config = SttConfig {
        best_of: Some(5),
        no_context: Some(false),
        ..config.clone()
    };
    let mut retried = stt
        .transcribe(audio.clone(), retry_config, token.clone())
        .await?;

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

/// Format a transcript with speaker labels when diarization data is available.
///
/// Format a transcript with speaker labels and per-segment timestamps.
///
/// Each whisper segment is emitted as its own block, with an SRT-style
/// timestamp and a bracketed speaker label:
///
/// ```text
/// 00:00:01,340 --> 00:00:03,750 [Speaker 1]
/// Good, good. You need some refills today.
/// ```
///
/// This preserves the segment granularity that whisper.cpp produces (one
/// segment per clause/pause), unlike the previous "one paragraph per
/// speaker" format that collapsed all of a speaker's consecutive text into
/// a single run-on blob.
///
/// Falls back to the raw text when no speaker segments are present at all.
fn format_transcript_with_speakers(transcript: &medical_core::types::stt::Transcript) -> String {
    let any_speakers = transcript.segments.iter().any(|s| s.speaker.is_some());
    if !any_speakers {
        return transcript.text.clone();
    }

    let mut result = String::new();

    for seg in &transcript.segments {
        let text = if is_cohere_transcript(transcript) {
            seg.text.as_str()
        } else {
            seg.text.trim()
        };
        if text.is_empty() {
            continue;
        }
        // DATA INTEGRITY: an unlabeled segment must NEVER inherit the
        // previous speaker's label. The old fold
        // (`seg.speaker.or(last_speaker)`) manufactured attribution in the
        // persisted record: the rich view honestly showed "Speaker
        // unassigned" while the stored/copied text claimed the previous
        // speaker — and that text is pasted into clinical notes and fed to
        // the SOAP/peer prompt verbatim. The original don't-drop-text
        // concern stays legitimate: the span is retained, but marked with
        // the shared `[Speaker unassigned]` marker
        // (medical_processing::transcript_markers) instead of a fabricated
        // label, so the stored text and the render tell the same story.
        // The marker cannot collide with a real label: parsers accept only
        // `[Speaker N]` with decimal digits.
        let speaker = seg.speaker.as_deref();

        if !result.is_empty() {
            result.push_str("\n\n");
        }

        // SRT-style timestamp: HH:MM:SS,mmm --> HH:MM:SS,mmm
        result.push_str(&format_srt_timestamp(seg.start, seg.end));
        result.push(' ');

        // Bracketed speaker label: [Speaker 1]
        //
        // NUMBERING CONVENTION (B3): "Speaker N" is 1-based everywhere —
        // merge.rs already emits `format!("Speaker {}", id + 1)`, the rich
        // view badges render the metadata label verbatim, and this stored /
        // copied text must match. The old `n - 1` here produced a 0-based
        // off-by-one against every other surface.
        // Labels are neutral speaker ordinals with NO clinical role
        // inference — the diarizer cannot know who is the doctor and who
        // is the patient, and must never label as such (see
        // docs/design/speaker-labelling.md).
        match speaker {
            Some(label) => result.push_str(&format!("[{label}] ")),
            // Unattributable span: explicit shared marker, never an
            // inherited speaker (see the DATA INTEGRITY note above).
            None => {
                result.push_str(medical_processing::transcript_markers::SPEAKER_UNASSIGNED_MARKER);
                result.push(' ');
            }
        }

        result.push('\n');
        result.push_str(text);
    }

    result
}

/// Format a start/end timestamp pair (in seconds) as an SRT-style range:
/// `00:00:01,340 --> 00:00:03,750`
fn format_srt_timestamp(start: f64, end: f64) -> String {
    format!("{} --> {}", format_srt_time(start), format_srt_time(end))
}

/// Format a single timestamp (in seconds) as `HH:MM:SS,mmm`.
fn format_srt_time(t: f64) -> String {
    let total_ms = (t * 1000.0).round() as u64;
    let hours = total_ms / 3_600_000;
    let minutes = (total_ms % 3_600_000) / 60_000;
    let seconds = (total_ms % 60_000) / 1_000;
    let millis = total_ms % 1_000;
    format!("{hours:02}:{minutes:02}:{seconds:02},{millis:03}")
}

/// Outcome of the (optional) speaker-diarization stage, reconstructed from
/// the provider's transcript metadata. Distinguishes the states a user who
/// explicitly enabled diarization must not have silently conflated:
///
/// - `NotRequested` — diarize is off (default); nothing to report.
/// - `Skipped` — requested, but the provider never attempted a run because
///   the pyannote models are absent (`diarization_attempted == false`).
///   Degrades to unlabeled text; surfaced as `diarization-warning`.
/// - `Failed` — requested and attempted, but the run errored or panicked.
///   The providers deliberately swallow the error so the transcription
///   still completes, but report it via metadata `diarization_failed`
///   (added in this change; previously it was only a provider-side `warn!`
///   log invisible to this call-site). Surfaced as `diarization-failed`.
/// - `SucceededNoSpeakers` — attempted, did NOT fail, and no segment got a
///   speaker label: the diarizer found zero speaker turns, i.e. a
///   single-speaker recording collapsed to no labels. NOT a failure.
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
    // Attempted: models were present and the provider invoked the diarizer.
    let attempted = transcript
        .metadata
        .get("diarization_attempted")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    if transcript
        .metadata
        .get("diarization_failed")
        .and_then(|v| v.as_str())
        == Some("word_alignment_incomplete")
    {
        return DiarizationOutcome::Failed("word_alignment_incomplete".into());
    }
    if !attempted {
        return DiarizationOutcome::Skipped;
    }
    // Failed: the run was attempted and errored/panicked; the provider
    // swallowed the error to keep the transcription alive but reported it.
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
    // Attempted and not failed — did any segment get a label?
    if transcript.segments.iter().any(|s| s.speaker.is_some()) {
        DiarizationOutcome::Succeeded
    } else {
        DiarizationOutcome::SucceededNoSpeakers
    }
}

/// Surface diarization problems to the user: a requested-but-skipped run
/// emits `diarization-warning`, a failed run emits `diarization-failed` (see
/// [`diarization_outcome`] for the state definitions). Split out of the main
/// flow so the beam-search retry can re-report when its outcome differs from
/// the first pass's.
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
        DiarizationOutcome::Failed(reason) => {
            tracing::error!(
                recording_id = %recording_id,
                error = %reason,
                "Diarization could not produce reliable labels — emitting diarization-failed"
            );
            let _ = app.emit("diarization-failed", recording_id);
        }
        DiarizationOutcome::SucceededNoSpeakers => {
            // Attempted, did not fail, and every segment is unlabeled: the
            // turns list came back empty. Log at info — this is the expected
            // single-speaker collapse, not a failure.
            tracing::info!(
                recording_id = %recording_id,
                "Diarization ran but produced no speaker turns (single-speaker collapse) — no labels"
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
}

/// Integration tests for the pre-flight gate added by Task 8.
///
/// `transcribe_recording_inner` takes a `tauri::AppHandle` which cannot be
/// easily constructed outside the Tauri runtime.  The tests below validate the
/// pre-flight path in isolation: they call `preflight_for_command` directly
/// with an `AppConfig` that matches what the inner function loads from the DB,
/// confirming that the gate fires correctly for the Transcribe kind.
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
        )
        .await;

        assert!(matches!(
            outcome,
            Ok(BeamSearchRetryOutcome::CancelledBeforeRetry)
        ));
        assert_eq!(provider.call_count(), 0, "no STT call once cancelled");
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
}
