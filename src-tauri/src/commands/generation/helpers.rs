//! Shared helpers for the four generation commands.

use std::sync::Arc;

use chrono;

use medical_core::error::{AppError, AppResult};
use medical_core::traits::AiProvider;
use medical_core::types::recording::{Recording, record_completion_stat};
use medical_core::types::settings::{AppConfig, IcdVersion, SoapTemplate};
use medical_core::types::{CompletionRequest, Message, MessageContent, PatientContext, Role};
use medical_db::recordings::RecordingsRepo;
use tauri::Emitter;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::edit_coordinator::RetryReservation;
use crate::state::AppState;

use super::e2_publish::{ProducerPublishOutcome, ProducerStartSnapshot, publish_or_create_draft};
use super::{
    GenerationProgress, GenerationProgressStats, MAX_CONTEXT_CHARS, MAX_LETTER_TYPE_CHARS,
    MAX_SOAP_NOTE_CHARS, MAX_TRANSCRIPT_CHARS, PATIENT_CTX_MAX_ITEM_CHARS,
    PATIENT_CTX_MAX_ITEMS_PER_LIST, format_progress_error,
};

/// Loaded settings needed for generation.
pub(super) struct GenerationSettings {
    pub model: String,
    pub temperature: f32,
    pub icd_version: IcdVersion,
    pub ai_provider: String,
    pub custom_soap_prompt: Option<String>,
    pub custom_referral_prompt: Option<String>,
    pub custom_letter_prompt: Option<String>,
    pub custom_synopsis_prompt: Option<String>,
    pub custom_peer_discussion_prompt: Option<String>,
}

/// Load a recording, generation settings, and the full `AppConfig` from the DB
/// on a blocking thread.
///
/// All rusqlite work is offloaded via `spawn_blocking` so we never block the
/// Tokio async runtime.
///
/// Returns `(Recording, GenerationSettings, AppConfig)`. The `AppConfig` is
/// available to callers that need to pass it directly to
/// `preflight_for_command`, avoiding a second `spawn_blocking` config load.
pub(super) async fn load_recording_and_settings(
    db: &Arc<medical_db::Database>,
    recording_id: &str,
) -> AppResult<(Recording, GenerationSettings, AppConfig)> {
    let uuid = Uuid::parse_str(recording_id)
        .map_err(|e| AppError::InvalidInput(format!("Invalid recording ID: {e}")))?;
    let db = Arc::clone(db);

    tokio::task::spawn_blocking(move || {
        let conn = db.conn()?;

        // Active-only lookup: generation holds this snapshot across a
        // minutes-long LLM call, and the persist at the end filters
        // `deleted_at IS NULL` — loading a trashed row here would spend the
        // whole completion and then fail with a bare NotFound
        // (get_by_id_active names the deletion instead).
        let recording = RecordingsRepo::get_by_id_active(&conn, &uuid)?;

        let mut config = medical_db::settings::SettingsRepo::load_config(&conn)?;
        config.migrate();

        let settings = GenerationSettings {
            model: config.ai_model.clone(),
            temperature: config.temperature,
            icd_version: config.icd_version.clone(),
            ai_provider: config.ai_provider.clone(),
            custom_soap_prompt: config.custom_soap_prompt.clone(),
            custom_referral_prompt: config.custom_referral_prompt.clone(),
            custom_letter_prompt: config.custom_letter_prompt.clone(),
            custom_synopsis_prompt: config.custom_synopsis_prompt.clone(),
            custom_peer_discussion_prompt: config.custom_peer_discussion_prompt.clone(),
        };

        Ok::<_, AppError>((recording, settings, config))
    })
    .await
    .map_err(crate::commands::join_err)?
}

/// Load the full `AppConfig` from the DB on a blocking worker, without a
/// recording. Used by commands that don't operate on a recording (e.g. the
/// standalone Letter Writer, which generates from OCR'd text).
pub(super) async fn load_config(db: &Arc<medical_db::Database>) -> AppResult<AppConfig> {
    crate::commands::load_app_config(db, "generation").await
}

/// The input fields recorded in a start snapshot's `captured_inputs_json`.
pub(super) fn captured_input_fields(
    start: &ProducerStartSnapshot,
) -> Vec<medical_db::content_identity::ContentField> {
    let parsed: serde_json::Value =
        serde_json::from_str(&start.captured_inputs_json).unwrap_or_default();
    parsed
        .as_object()
        .map(|map| {
            map.keys()
                .filter_map(|k| medical_db::content_identity::ContentField::from_str_exact(k))
                .collect()
        })
        .unwrap_or_default()
}

/// Stage17 R3 (C1/C2): the COMPLETE publish sequence in a backend-owned
/// task — bounded live-editor rendezvous (outside every DB lock) → shared
/// cross-writer target admission → `IMMEDIATE` CAS publish → on
/// PreservationFailed, conversion into bounded process-owned retry memory.
///
/// The task is `tokio::spawn`ed (backend-owned, like the coordinator's save
/// workers): dropping the producer future — e.g. a pipeline cancellation —
/// never aborts the publish or orphans an unpersisted output. The caller
/// merely awaits the JoinHandle for its own reporting.
///
/// The bounded live-editor frontier check is run HERE (not passed in as a
/// hardcoded `true`): a dirty, debounced, pre-Done, unregistered, failed
/// or unresponsive frontend participant state classifies
/// `frontier_dirty_or_uncertain`, and the publish retains a draft instead
/// of overwriting clinician text.
#[allow(clippy::too_many_arguments)]
pub(super) async fn run_producer_publish(
    state: &AppState,
    app: Option<&tauri::AppHandle>,
    start: ProducerStartSnapshot,
    body: String,
    bound_metadata_json: String,
    metadata_patch: Vec<(String, serde_json::Value)>,
    metadata_remove: Vec<String>,
    mut reservation: RetryReservation,
) -> ProducerPublishOutcome {
    // Defense in depth: ensure the reservation is promoted to active
    // publication BEFORE spawning the detached publish task so coordinated
    // Quit/Restart holds the exit barrier until this output is durably
    // settled, even if a caller forgot to call `enter_publication()`.
    // (`enter_publication` is idempotent if already promoted.)
    reservation.enter_publication();

    let coordinator = state.edit_coordinator.clone();
    let db = Arc::clone(&state.db);
    let app_handle = app.cloned();
    let input_fields = captured_input_fields(&start);
    let start_for_error = start.clone();

    let handle = tokio::spawn(async move {
        // C2a (R5): the uniquely owned pre-inference capacity reservation is
        // MOVED into this backend-owned publish/preservation task. Cancelling
        // the caller above (pipeline cancellation) drops the caller's future
        // but NOT this reservation — it is released only when the task
        // finishes publishing or preserving the full output, so the exit
        // barrier can never certify "nothing outstanding" while the output is
        // still in flight.
        #[cfg(test)]
        let _completion = coordinator.publication_pause_for_test().await;
        let _reservation = reservation;
        // 1. Bounded live-editor publication rendezvous — OUTSIDE any DB
        //    lock, BEFORE the admission (contract §3.2).
        let rendezvous_clean = coordinator
            .producer_frontier_check(
                app_handle.as_ref(),
                start.recording_id,
                start.incarnation,
                start.target_field,
                &input_fields,
            )
            .await;

        // 2. Shared cross-writer target admission.
        let admission = coordinator
            .acquire_producer_admission(start.recording_id, start.incarnation, start.target_field)
            .await;

        // C1b (R4): authoritative frontier recheck UNDER the held shared
        // admission, immediately before the transaction. The rendezvous
        // answer can go stale (a session may register a pending edit after
        // answering); this recheck is serialized against registration by the
        // same admission and closes that window.
        let frontier_clean = rendezvous_clean.is_clean()
            && coordinator
                .producer_frontier_recheck(
                    start.recording_id,
                    start.incarnation,
                    start.target_field,
                    &input_fields,
                )
                .await;

        // 3. The IMMEDIATE CAS publish while holding the admission.
        let now_rfc3339 = chrono::Utc::now().to_rfc3339();
        let outcome = {
            let db = Arc::clone(&db);
            let start_c = start.clone();
            let body_c = body.clone();
            let meta_c = bound_metadata_json.clone();
            let patch_c = metadata_patch.clone();
            let remove_c = metadata_remove.clone();
            let now_c = now_rfc3339.clone();
            match tokio::task::spawn_blocking(move || {
                let _admission = admission; // moved in: held for the tx
                publish_or_create_draft(
                    &db,
                    &start_c,
                    &body_c,
                    &meta_c,
                    patch_c,
                    remove_c,
                    frontier_clean,
                    &now_c,
                )
            })
            .await
            {
                Ok(outcome) => outcome,
                Err(e) => ProducerPublishOutcome::PreservationFailed {
                    job_id: start.job_id,
                    recording_id: start.recording_id,
                    incarnation: start.incarnation,
                    field: start.target_field,
                    conflict_reason: "task_panic".into(),
                    error: format!("{e}"),
                },
            }
        };

        // 4. PreservationFailed → bounded process-owned retry memory ONLY for
        //    retryable failures (#9.1). Terminal lifecycle refusals
        //    ("not_active", "incarnation") can never be persisted to the
        //    original recording and MUST NOT enter retry_drafts (where they
        //    would deadlock Quit/Close/Restart or attach ghost drafts to Trash).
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
                    "skipping retry memory for terminal producer lifecycle refusal"
                );
            } else {
                match coordinator.store_retry_draft(
                    *job_id,
                    *recording_id,
                    *incarnation,
                    *field,
                    &start.doc_type,
                    &body,
                    &bound_metadata_json,
                    start.captured_target_generation,
                    &start.captured_inputs_json,
                    &start.provider_name,
                    &start.model_name,
                    conflict_reason,
                    error,
                ) {
                    Ok(()) => {
                        tracing::warn!(
                            recording_id = %recording_id,
                            job_id = %job_id,
                            "producer output preserved in process retry memory"
                        );
                    }
                    Err(capacity_err) => {
                        tracing::error!(
                            recording_id = %recording_id,
                            job_id = %job_id,
                            error = %capacity_err,
                            "producer output could not be preserved: retry memory at capacity —                              resolve existing drafts and regenerate"
                        );
                    }
                }
            }
        }

        outcome
    });

    let outcome = match handle.await {
        Ok(outcome) => outcome,
        Err(join_err) => ProducerPublishOutcome::PreservationFailed {
            job_id: start_for_error.job_id,
            recording_id: start_for_error.recording_id,
            incarnation: start_for_error.incarnation,
            field: start_for_error.target_field,
            conflict_reason: "publish_task_panic".into(),
            error: format!("publish task panicked: {join_err}"),
        },
    };
    if let Some(diagnostic) = outcome.diagnostic() {
        diagnostic.report();
    }
    outcome
}

/// Build the metadata patch carrying just this doc-type's FRESH
/// generation stats — extracted from the in-memory recording where
/// `record_completion_stat` wrote them moments ago. The persist-time
/// one-level merge preserves sibling doc-type stats in the DB row.
pub(super) fn fresh_stats_patch(
    recording: &Recording,
    stats_key: &str,
) -> Vec<(String, serde_json::Value)> {
    recording
        .metadata
        .get("generation_stats")
        .and_then(|stats| stats.get(stats_key))
        .map(|stat| {
            vec![(
                "generation_stats".to_string(),
                serde_json::json!({ stats_key: stat.clone() }),
            )]
        })
        .unwrap_or_default()
}

/// Runs a generation command with the standard progress-event lifecycle:
/// validates context size, emits "started", calls the inner function,
/// then emits "completed" or "failed".
///
/// `doc_type` is the string literal sent to the frontend in progress events
/// (e.g. `"letter"`, `"referral"`). `context` is the user-supplied freeform
/// context, validated against [`MAX_CONTEXT_CHARS`] before any work begins.
pub(super) async fn run_generation_command(
    app: &tauri::AppHandle,
    recording_id: &str,
    doc_type: &str,
    context: Option<&str>,
    inner: impl std::future::Future<Output = AppResult<super::GenerationOutcome>>,
) -> AppResult<super::GenerationOutcome> {
    // Validate context size before emitting started (fail fast, consistent with SOAP).
    if let Some(ctx) = context {
        let char_count = ctx.chars().count();
        if char_count > MAX_CONTEXT_CHARS {
            return Err(AppError::InvalidInput(format!(
                "Context too large: {char_count} chars, limit is {MAX_CONTEXT_CHARS}"
            )));
        }
    }

    let _ = app.emit(
        "generation-progress",
        GenerationProgress {
            doc_type: doc_type.into(),
            status: crate::job_stages::STATUS_STARTED.into(),
            recording_id: recording_id.to_string(),
            progress: None,
        },
    );

    let result = inner.await;

    // W1: the terminal progress event tells the TRUTH — `completed` only
    // for an applied outcome; `draft_retained` / `preservation_failed`
    // get their distinct statuses (never a success event for non-applied
    // output, which would trigger the frontend's success toast and chime).
    match &result {
        Ok(outcome) => {
            super::emit_outcome_progress(app, doc_type, recording_id, outcome);
        }
        Err(err) => {
            let _ = app.emit(
                "generation-progress",
                GenerationProgress {
                    doc_type: doc_type.into(),
                    status: format_progress_error(err),
                    recording_id: recording_id.to_string(),
                    progress: None,
                },
            );
        }
    }

    result
}

/// RAII guard: removes the recording's key from the in-flight map on drop
/// (success, error, cancellation, or panic unwind) so an aborted generation
/// never permanently blocks future ones for that recording.
#[derive(Debug)]
pub(super) struct GenerationLockGuard {
    locks: Arc<std::sync::Mutex<std::collections::HashMap<String, CancellationToken>>>,
    key: String,
}

impl Drop for GenerationLockGuard {
    fn drop(&mut self) {
        match self.locks.lock() {
            Ok(mut guard) => {
                guard.remove(&self.key);
            }
            Err(poisoned) => {
                tracing::error!(
                    key = %self.key,
                    "generation lock map poisoned; entry leaked. \
                     Subsequent generations for this recording may be rejected."
                );
                // Best-effort cleanup using the poisoned inner.
                poisoned.into_inner().remove(&self.key);
            }
        }
    }
}

/// Reject a second concurrent generation for the same recording and create a
/// [`CancellationToken`] that [`super::cancel_generation`] can signal to abort
/// the in-flight run.
///
/// The UI's `generation` store serializes same-tab clicks, but the
/// background pipeline and the Generate/Record tabs go through different
/// stores — without this, the backend could run two LLM generations on one
/// row at once (interleaved `generation-progress` events, double provider
/// cost, last-writer-wins persist, and with training capture on,
/// `update_final_text`'s latest-row semantics could cross-finalize the
/// other run's draft).
pub(super) fn acquire_generation_lock(
    state: &AppState,
    recording_id: &str,
) -> AppResult<(GenerationLockGuard, CancellationToken)> {
    let mut guard = state
        .generation_locks
        .lock()
        .map_err(|e| AppError::MutexPoisoned(format!("generation_locks: {e}")))?;
    if guard.contains_key(recording_id) {
        return Err(AppError::Other(
            "a generation is already running for this recording".to_string(),
        ));
    }
    let cancel_token = CancellationToken::new();
    guard.insert(recording_id.to_string(), cancel_token.clone());
    Ok((
        GenerationLockGuard {
            locks: Arc::clone(&state.generation_locks),
            key: recording_id.to_string(),
        },
        cancel_token,
    ))
}

/// Atomically check cancellation and disarm future `cancel_generation` calls
/// immediately before entering durable publication (`enter_publication()` +
/// `run_producer_publish`).
///
/// Serialized under `state.generation_locks` against `cancel_generation_inner`:
/// - If `cancel` was already cancelled, returns `Err(AppError::Cancelled)` so
///   the generator aborts before publishing.
/// - Otherwise, swaps the map's token for a pre-cancelled sentinel token while
///   keeping the key present until `GenerationLockGuard` drops. Concurrent
///   generations for the same recording remain blocked, while any late
///   `cancel_generation` call during `run_producer_publish` returns `Ok(false)`
///   instead of falsely claiming cancellation while the document commits.
pub(super) fn commit_generation_to_publish(
    state: &AppState,
    recording_id: &str,
    cancel: &CancellationToken,
) -> AppResult<()> {
    let mut guard = state
        .generation_locks
        .lock()
        .map_err(|e| AppError::MutexPoisoned(format!("generation_locks: {e}")))?;
    if cancel.is_cancelled() {
        return Err(AppError::Cancelled);
    }
    if guard.contains_key(recording_id) {
        let disarmed = CancellationToken::new();
        disarmed.cancel();
        guard.insert(recording_id.to_string(), disarmed);
    }
    Ok(())
}

/// Shared inner logic for document types generated from a SOAP note (referral,
/// letter, synopsis). Handles: preflight, resolve provider, validate SOAP note,
/// build completion request, stream the completion from the provider (emitting
/// live `generation-progress` stats through `app` when present), strip
/// markdown, check empty, persist.
///
/// The recording, settings, and config must already be loaded by the caller
/// (via [`load_recording_and_settings`]); this keeps the loading I/O to a
/// single DB round-trip and lets callers (e.g. `generate_letter`) do extra
/// DB work between the load and the generation.
///
/// The unique per-call pieces are passed in:
/// - `command_kind` / `config`: forwarded to `preflight_for_command`.
/// - `doc_type_label`: human-readable name used in the "empty response" error
///   and the success debug log (e.g. `"letter"`, `"referral letter"`).
/// - `stats_key`: canonical key under metadata.generation_stats (e.g. "referral").
/// - `build_prompt`: closure `(soap_note, &settings) -> (system_prompt,
///   user_prompt)`.
/// - `set_field`: closure `(&mut Recording, String)` that assigns the
///   generated text to the right recording field.
#[allow(clippy::too_many_arguments)]
pub(super) async fn generate_from_soap<F, S>(
    state: &AppState,
    app: Option<&tauri::AppHandle>,
    recording: &mut Recording,
    settings: &GenerationSettings,
    config: &AppConfig,
    command_kind: medical_core::preflight::CommandKind,
    doc_type_label: &str,
    stats_key: &'static str,
    cancel: &CancellationToken,
    build_prompt: F,
    set_field: S,
) -> AppResult<String>
where
    F: FnOnce(&str, &GenerationSettings) -> (String, String),
    S: FnOnce(&mut Recording, String),
{
    use medical_processing::document_generator;

    if cancel.is_cancelled() {
        return Err(AppError::Cancelled);
    }

    // Capture the frozen provider FIRST, then preflight THAT exact bound
    // target so concurrent config/sharing changes cannot split preflight from
    // inference.
    let dispatch = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(AppError::Cancelled),
        res = crate::commands::providers::capture_ai_dispatch(state, &settings.ai_provider) => res?,
    };
    tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(AppError::Cancelled),
        res = crate::commands::providers::preflight_ai_dispatch(state, command_kind, config, &dispatch) => res?,
    };
    let provider = dispatch.provider;

    let soap_note = require_soap_note(recording)?;

    let (system_prompt, user_prompt) = build_prompt(soap_note, settings);

    tracing::debug!(
        doc_type = doc_type_label,
        provider = %provider.name(),
        recording_id = %recording.id,
        "generating document from SOAP note"
    );

    let request = build_completion_request(
        system_prompt,
        user_prompt,
        settings.model.clone(),
        settings.temperature,
        None,
    );

    let recording_id_str = recording.id.to_string();
    let (response, generation_elapsed) = stream_with_events(
        &provider,
        app,
        stats_key,
        &recording_id_str,
        request,
        cancel,
    )
    .await?;

    if cancel.is_cancelled() {
        return Err(AppError::Cancelled);
    }

    let text = document_generator::strip_markdown(&response.content);
    ensure_nonempty_output(&text, doc_type_label)?;

    set_field(recording, text.clone());

    record_completion_stat(
        &mut recording.metadata,
        stats_key,
        provider.name(),
        &settings.model,
        &response.usage,
        generation_elapsed,
    );

    Ok(text)
}

/// Borrow the recording's transcript, rejecting recordings without one and
/// transcripts over the size cap. Shared by the transcript-based
/// generators (SOAP, peer discussion).
pub(super) fn require_transcript(recording: &Recording) -> AppResult<&str> {
    let transcript = recording
        .transcript
        .as_deref()
        .filter(|t| !t.is_empty())
        .ok_or_else(|| {
            AppError::processing(
                "Recording has no transcript. Run transcription first.".to_string(),
            )
        })?;
    if transcript.len() > MAX_TRANSCRIPT_CHARS {
        return Err(AppError::InvalidInput(format!(
            "Transcript too large: {} chars, limit is {}",
            transcript.len(),
            MAX_TRANSCRIPT_CHARS
        )));
    }
    Ok(transcript)
}

/// Borrow the recording's SOAP note, rejecting recordings without one and
/// notes over the size cap. Shared by the SOAP-derived generators
/// (referral, letter, synopsis).
pub(super) fn require_soap_note(recording: &Recording) -> AppResult<&str> {
    let soap_note = recording
        .soap_note
        .as_deref()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            AppError::processing(
                "Recording has no SOAP note. Generate a SOAP note first.".to_string(),
            )
        })?;
    if soap_note.len() > MAX_SOAP_NOTE_CHARS {
        return Err(AppError::InvalidInput(format!(
            "SOAP note too large: {} chars, limit is {}",
            soap_note.len(),
            MAX_SOAP_NOTE_CHARS
        )));
    }
    Ok(soap_note)
}

/// Drive the streamed completion with cancellation support and live
/// `generation-progress` events (including thinking vs streaming phases),
/// preserving `EndpointOffline` and `Cancelled` verbatim, and time the call
/// for the generation stat. Shared by every streaming generator; the
/// command-specific pieces (prompt building, post-processing, persistence)
/// stay at the call sites.
pub(super) async fn stream_with_events(
    provider: &Arc<dyn AiProvider>,
    app: Option<&tauri::AppHandle>,
    doc_type: &str,
    recording_id: &str,
    request: CompletionRequest,
    cancel: &CancellationToken,
) -> AppResult<(medical_core::types::CompletionResponse, std::time::Duration)> {
    let generation_start = std::time::Instant::now();
    let provider_name = provider.name().to_string();
    let (response, _final_progress) = super::stream::stream_to_completion_cancellable_with_busy(
        provider,
        cancel,
        |update| {
            if let Some(app) = app {
                let (status, progress) = if update.phase == "waiting" {
                    let label = match update.wait_attempt {
                        Some(attempt) => format!("waiting — AI server busy (retry {attempt})"),
                        None => "waiting for AI server…".to_string(),
                    };
                    (label, None)
                } else if update.phase == "thinking" {
                    let label = if update.thinking_tokens > 0 {
                        format!("thinking ({} tokens)", update.thinking_tokens)
                    } else {
                        "thinking".to_string()
                    };
                    (label, None)
                } else if update.elapsed_ms > 0 && update.tokens_generated > 0 {
                    let elapsed_secs = (update.elapsed_ms as f64 / 1000.0).max(f64::EPSILON);
                    let tokens_per_second = update.tokens_generated as f64 / elapsed_secs;
                    (
                        "generating".to_string(),
                        Some(GenerationProgressStats {
                            tokens: update.tokens_generated,
                            elapsed_ms: update.elapsed_ms,
                            tokens_per_second,
                        }),
                    )
                } else {
                    ("generating".to_string(), None)
                };
                let _ = app.emit(
                    "generation-progress",
                    GenerationProgress {
                        doc_type: doc_type.to_string(),
                        status,
                        recording_id: recording_id.to_string(),
                        progress,
                    },
                );
            }
        },
        |kind| {
            super::stream::emit_ai_server_busy(app, &provider_name, kind);
        },
        request,
    )
    .await
    .map_err(|e| match e {
        // Preserve EndpointOffline (frontend dialog) and Cancelled verbatim.
        AppError::EndpointOffline { .. } | AppError::Cancelled => e,
        // For other errors, keep the existing nicer wrapping.
        _ => AppError::ai_provider(format!(
            "AI completion failed: {}",
            crate::commands::unwrap_app_error_message(e)
        )),
    })?;
    Ok((response, generation_start.elapsed()))
}

/// Reject an empty (or whitespace-only) completion with the shared wording.
pub(super) fn ensure_nonempty_output(text: &str, doc_type_label: &str) -> AppResult<()> {
    if text.trim().is_empty() {
        return Err(AppError::ai_provider(format!(
            "AI returned an empty {doc_type_label}."
        )));
    }
    Ok(())
}

/// Reject an oversized custom prompt at generation time. Mirrors the
/// save-time check (`commands::settings::validate_prompt_overrides`) so a
/// config that arrived via sync — which bypasses save-time validation — is
/// caught before any provider call. `label` names the doc type in the error
/// ("SOAP", "referral", …).
pub(super) fn ensure_prompt_within_cap(custom: Option<&str>, label: &str) -> AppResult<()> {
    if let Some(custom) = custom {
        let len = custom.chars().count();
        if len > MAX_CONTEXT_CHARS {
            return Err(AppError::InvalidInput(format!(
                "Custom {label} prompt too large: {len} chars, limit is {MAX_CONTEXT_CHARS}. \
                 Shorten it in Settings → AI.",
            )));
        }
    }
    Ok(())
}

/// Reject an oversized letter audience prompt/template (character count cap,
/// matching [`MAX_CONTEXT_CHARS`]). Shared between `upsert_letter_audience`
/// (write time) and `generate_letter` (generation time, covering rows that
/// arrived via sync or direct DB writes).
pub(crate) fn ensure_audience_prompt_within_cap(
    text: Option<&str>,
    field_label: &str,
) -> AppResult<()> {
    if let Some(text) = text {
        let len = text.chars().count();
        if len > MAX_CONTEXT_CHARS {
            return Err(AppError::InvalidInput(format!(
                "Letter audience {field_label} too large: {len} chars, limit is {MAX_CONTEXT_CHARS}."
            )));
        }
    }
    Ok(())
}

/// Trim and validate an optional `letter_type` string.
///
/// Whitespace-only values normalize to `None` (so callers fall back to their
/// default such as `"follow-up"`). Values exceeding [`MAX_LETTER_TYPE_CHARS`]
/// Unicode scalar values are rejected with [`AppError::InvalidInput`].
pub(super) fn normalize_letter_type(raw: Option<&str>) -> AppResult<Option<String>> {
    let Some(trimmed) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    let len = trimmed.chars().count();
    if len > MAX_LETTER_TYPE_CHARS {
        return Err(AppError::InvalidInput(format!(
            "Letter type too long: {len} chars, limit is {MAX_LETTER_TYPE_CHARS}"
        )));
    }
    Ok(Some(trimmed.to_string()))
}

/// Parse a template string into the `SoapTemplate` enum.
///
/// Returns `None` for unrecognized strings — [`resolve_soap_template`]
/// then falls back to the user's stored preference rather than a hard-coded
/// default. Accepts the enum's snake_case wire forms (plus common
/// punctuation variants of follow-up).
pub(super) fn parse_soap_template(s: &str) -> Option<SoapTemplate> {
    match s.to_lowercase().as_str() {
        "follow_up" | "followup" | "follow-up" => Some(SoapTemplate::FollowUp),
        "new_patient" | "newpatient" => Some(SoapTemplate::NewPatient),
        "telehealth" => Some(SoapTemplate::Telehealth),
        "emergency" => Some(SoapTemplate::Emergency),
        "pediatric" => Some(SoapTemplate::Pediatric),
        "geriatric" => Some(SoapTemplate::Geriatric),
        _ => None,
    }
}

/// Resolve the effective SOAP template: an explicit request wins, otherwise
/// the user's stored preference (`AppConfig.soap_template`).
///
/// This lives here — not in the pipeline command — so that EVERY caller
/// which passes no template (Generate tab, Regenerate, the pipeline) honors
/// the stored setting. Previously only the pipeline did its own settings
/// lookup, and a silent error there (or a direct `generate_soap` call)
/// fell back to FollowUp regardless of the user's configured template.
///
/// An explicit but unparseable string ALSO falls back to the stored
/// preference (2026-09-04 review): silently discarding it in favor of
/// FollowUp ignored the user's configured default.
pub(super) fn resolve_soap_template(template: Option<&str>, config: &AppConfig) -> SoapTemplate {
    match template {
        Some(t) => parse_soap_template(t).unwrap_or_else(|| config.soap_template.clone()),
        None => config.soap_template.clone(),
    }
}

/// Build a single-turn `CompletionRequest` from system and user prompts.
pub(super) fn build_completion_request(
    system_prompt: String,
    user_prompt: String,
    model: String,
    temperature: f32,
    max_tokens: Option<u32>,
) -> CompletionRequest {
    CompletionRequest {
        model,
        messages: vec![Message {
            role: Role::User,
            content: MessageContent::Text(user_prompt),
            tool_calls: vec![],
        }],
        temperature: Some(temperature),
        max_tokens,
        system_prompt: Some(system_prompt),
        // Thinking control is applied provider-side (Ollama forces
        // reasoning_effort; LM Studio injects a think-block prefill), so the
        // generation layer always leaves the request neutral here.
        reasoning_effort: None,
        timeout: None,
    }
}

/// Validate a structured `PatientContext` against the per-list and per-item
/// caps. The caps protect against pathological input (e.g. a 50K paste into
/// a single med field) and total-payload bloat.
///
/// Total character budget reuses `MAX_CONTEXT_CHARS` for symmetry with
/// the freeform-context cap, which already exists for the same purpose.
pub(crate) fn validate_patient_context(pc: &PatientContext) -> AppResult<()> {
    let lists: [(&str, &[String]); 3] = [
        ("medications", &pc.medications),
        ("allergies", &pc.allergies),
        ("conditions", &pc.conditions),
    ];

    let mut total: usize = 0;
    for (label, items) in lists {
        if items.len() > PATIENT_CTX_MAX_ITEMS_PER_LIST {
            return Err(AppError::InvalidInput(format!(
                "Too many {label} entries: {} (limit is {})",
                items.len(),
                PATIENT_CTX_MAX_ITEMS_PER_LIST
            )));
        }
        for item in items {
            if item.len() > PATIENT_CTX_MAX_ITEM_CHARS {
                return Err(AppError::InvalidInput(format!(
                    "Patient context entry too long in {label}: {} chars (limit is {})",
                    item.len(),
                    PATIENT_CTX_MAX_ITEM_CHARS
                )));
            }
            total += item.len();
        }
    }

    if total > MAX_CONTEXT_CHARS {
        return Err(AppError::InvalidInput(format!(
            "Patient context too large: {total} chars (limit is {MAX_CONTEXT_CHARS})"
        )));
    }

    Ok(())
}

/// True iff every surfaced list (`medications`, `allergies`, `conditions`)
/// is empty. Such a payload contributes nothing to the prompt and must not
/// be persisted, so the recording metadata stays clean.
pub(super) fn patient_context_is_empty(pc: &PatientContext) -> bool {
    pc.medications.is_empty() && pc.allergies.is_empty() && pc.conditions.is_empty()
}

/// F3: uniform context-metadata mirror for the derived generators. Both
/// keys are written unconditionally — null when absent — so a
/// regeneration without context clears the previous generation's values
/// instead of silently retaining them (same contract SOAP already has).
/// Stores the RAW freeform context (not the F2 fold) so the metadata
/// round-trips losslessly through `contextFromMetadata`.
pub(super) fn context_metadata_patch(
    context: Option<&str>,
    patient_context: Option<&PatientContext>,
) -> Vec<(String, serde_json::Value)> {
    vec![
        (
            "context".to_string(),
            context
                .filter(|c| !c.is_empty())
                .map(|c| serde_json::Value::String(c.to_string()))
                .unwrap_or(serde_json::Value::Null),
        ),
        (
            "patient_context".to_string(),
            patient_context
                .filter(|pc| !patient_context_is_empty(pc))
                .and_then(|pc| serde_json::to_value(pc).ok())
                .unwrap_or(serde_json::Value::Null),
        ),
    ]
}

/// F2: fold structured patient-context lists into a context string for the
/// SOAP-derived types (referral, letter, peer discussion) — the Rust-owned
/// mirror of the frontend's `formatStructuredContext`. The freeform
/// `context` (notes + OCR) is appended after the structured block.
///
/// Returns None when the fold and the freeform context are both empty, so
/// an absent input digests identically on the generation and freshness
/// sides. Ordering is fixed: Medications, Allergies, Known conditions.
pub(crate) fn fold_structured_context(
    patient_context: Option<&PatientContext>,
    context: Option<&str>,
) -> Option<String> {
    let mut parts: Vec<String> = Vec::new();
    if let Some(pc) = patient_context.filter(|pc| !patient_context_is_empty(pc)) {
        if !pc.medications.is_empty() {
            parts.push(format!("Medications:\n{}", pc.medications.join("\n")));
        }
        if !pc.allergies.is_empty() {
            parts.push(format!("Allergies:\n{}", pc.allergies.join("\n")));
        }
        if !pc.conditions.is_empty() {
            parts.push(format!("Known conditions:\n{}", pc.conditions.join("\n")));
        }
    }
    if let Some(ctx) = context.map(str::trim).filter(|c| !c.is_empty()) {
        parts.push(ctx.to_string());
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("\n\n"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_soap_template_falls_back_to_stored_preference() {
        // The bug this pins: a caller passing no template must get the
        // user's configured template, not a silent FollowUp default.
        let mut config = AppConfig::default();
        config.soap_template = SoapTemplate::Pediatric;
        assert_eq!(
            resolve_soap_template(None, &config),
            SoapTemplate::Pediatric
        );
    }

    #[test]
    fn resolve_soap_template_explicit_request_wins() {
        let mut config = AppConfig::default();
        config.soap_template = SoapTemplate::Pediatric;
        assert_eq!(
            resolve_soap_template(Some("telehealth"), &config),
            SoapTemplate::Telehealth
        );
    }

    #[test]
    fn resolve_soap_template_unparseable_string_falls_back_to_stored_preference() {
        // 2026-09-04 review: an explicit-but-garbage string previously
        // silently discarded the user's stored preference in favor of the
        // hard-coded FollowUp default.
        let mut config = AppConfig::default();
        config.soap_template = SoapTemplate::Geriatric;
        assert_eq!(
            resolve_soap_template(Some("not-a-template"), &config),
            SoapTemplate::Geriatric
        );
    }

    #[test]
    fn resolve_soap_template_explicit_follow_up_wins_over_stored_preference() {
        let mut config = AppConfig::default();
        config.soap_template = SoapTemplate::Geriatric;
        assert_eq!(
            resolve_soap_template(Some("follow_up"), &config),
            SoapTemplate::FollowUp,
            "an explicit FollowUp must not fall through to the stored preference"
        );
    }

    #[test]
    fn parse_soap_template_accepts_snake_case_wire_forms() {
        // The enum serializes snake_case (serde rename_all) — every wire
        // form must parse now that None means "use stored preference".
        assert_eq!(
            parse_soap_template("follow_up"),
            Some(SoapTemplate::FollowUp)
        );
        assert_eq!(
            parse_soap_template("new_patient"),
            Some(SoapTemplate::NewPatient)
        );
        assert_eq!(
            parse_soap_template("telehealth"),
            Some(SoapTemplate::Telehealth)
        );
        assert_eq!(
            parse_soap_template("emergency"),
            Some(SoapTemplate::Emergency)
        );
        assert_eq!(
            parse_soap_template("pediatric"),
            Some(SoapTemplate::Pediatric)
        );
        assert_eq!(
            parse_soap_template("geriatric"),
            Some(SoapTemplate::Geriatric)
        );
        assert_eq!(
            parse_soap_template("Telehealth"),
            Some(SoapTemplate::Telehealth)
        );
        assert_eq!(parse_soap_template("nonsense"), None);
    }

    #[tokio::test]
    async fn generation_lock_serializes_per_recording_and_releases_on_drop() {
        let (state, recording_id) = super::super::test_helpers::build_test_state_with_recording(
            AppConfig::default(),
            "transcript",
        )
        .await;

        assert!(
            !super::super::cancel_generation_inner(&state, &recording_id)
                .expect("idle cancel returns false")
        );

        let (first, first_token) =
            acquire_generation_lock(&state, &recording_id).expect("first acquire");
        let err = acquire_generation_lock(&state, &recording_id).expect_err("second acquire");
        assert!(
            err.to_string().contains("already running"),
            "expected already-running error: {err}"
        );
        // A different recording is unaffected.
        let (other, other_token) = acquire_generation_lock(&state, "other-recording")
            .expect("different recording acquires");

        assert!(
            super::super::cancel_generation_inner(&state, &recording_id)
                .expect("active cancel returns true")
        );
        assert!(first_token.is_cancelled());
        assert!(!other_token.is_cancelled());
        // Calling cancel a second time while already cancelled returns false.
        assert!(
            !super::super::cancel_generation_inner(&state, &recording_id)
                .expect("duplicate cancel returns false")
        );

        drop(other);
        drop(first);
        let (reacquired, reacquired_token) = acquire_generation_lock(&state, &recording_id)
            .expect("lock released on drop, re-acquire works");
        assert!(!reacquired_token.is_cancelled());
        drop(reacquired);
    }

    #[tokio::test]
    async fn commit_generation_to_publish_atomically_checks_cancel_and_disarms_lock() {
        let (state, recording_id) = super::super::test_helpers::build_test_state_with_recording(
            AppConfig::default(),
            "transcript",
        )
        .await;

        // Already-cancelled token fails commit cleanly.
        let (guard1, tok1) = acquire_generation_lock(&state, &recording_id).expect("acquire 1");
        assert!(super::super::cancel_generation_inner(&state, &recording_id).unwrap());
        assert!(matches!(
            commit_generation_to_publish(&state, &recording_id, &tok1),
            Err(AppError::Cancelled)
        ));
        drop(guard1);

        // Clean commit disarms subsequent cancel calls while keeping the lock held.
        let (guard2, tok2) = acquire_generation_lock(&state, &recording_id).expect("acquire 2");
        commit_generation_to_publish(&state, &recording_id, &tok2).expect("commit succeeds");
        assert!(
            !super::super::cancel_generation_inner(&state, &recording_id).unwrap(),
            "cancel after commit must return Ok(false)"
        );
        assert!(
            acquire_generation_lock(&state, &recording_id).is_err(),
            "overlapping lock must remain rejected until guard drops"
        );
        drop(guard2);
        assert!(acquire_generation_lock(&state, &recording_id).is_ok());
    }

    #[test]
    fn resolve_soap_template_default_config_is_follow_up() {
        assert_eq!(
            resolve_soap_template(None, &AppConfig::default()),
            SoapTemplate::FollowUp
        );
    }

    fn pc(meds: &[&str], allergies: &[&str], conditions: &[&str]) -> PatientContext {
        PatientContext {
            patient_name: None,
            prior_soap_notes: vec![],
            medications: meds.iter().map(|s| (*s).to_string()).collect(),
            allergies: allergies.iter().map(|s| (*s).to_string()).collect(),
            conditions: conditions.iter().map(|s| (*s).to_string()).collect(),
        }
    }

    #[test]
    fn validate_patient_context_accepts_normal_payload() {
        let ctx = pc(
            &["Lisinopril 10mg daily", "Metformin 500mg BID"],
            &["Penicillin"],
            &["HTN", "T2DM"],
        );
        assert!(validate_patient_context(&ctx).is_ok());
    }

    #[test]
    fn validate_patient_context_accepts_all_empty() {
        let ctx = pc(&[], &[], &[]);
        assert!(validate_patient_context(&ctx).is_ok());
    }

    #[test]
    fn validate_patient_context_rejects_total_too_large() {
        // Each item is exactly at the per-item cap (500 chars) so it does not
        // trip the per-item check; lists are at the per-list cap (50) so the
        // count check also passes. Total = 50*500 + 50*500 + 1*500 = 50_500,
        // which exceeds MAX_CONTEXT_CHARS (50_000) by 500 — so only the
        // total-cap check should fire.
        let big = "x".repeat(500);
        let fifty: Vec<&str> = std::iter::repeat_n(big.as_str(), 50).collect();
        let mut ctx = pc(&fifty, &fifty, &[]);
        ctx.conditions.push(big.clone());
        let err = validate_patient_context(&ctx).unwrap_err();
        let msg = format!("{err}");
        assert!(
            msg.to_lowercase().contains("too large"),
            "expected 'too large' in error: {msg}"
        );
    }

    #[test]
    fn validate_patient_context_rejects_too_many_items() {
        let many: Vec<String> = (0..51).map(|i| format!("med-{i}")).collect();
        let many_refs: Vec<&str> = many.iter().map(String::as_str).collect();
        let ctx = pc(&many_refs, &[], &[]);
        let err = validate_patient_context(&ctx).unwrap_err();
        let msg = format!("{err}");
        assert!(
            msg.to_lowercase().contains("too many") || msg.contains("50"),
            "expected too-many error: {msg}"
        );
    }

    #[test]
    fn validate_patient_context_rejects_item_too_long() {
        let long = "y".repeat(501);
        let ctx = pc(&[long.as_str()], &[], &[]);
        let err = validate_patient_context(&ctx).unwrap_err();
        let msg = format!("{err}");
        assert!(
            msg.to_lowercase().contains("too long") || msg.contains("500"),
            "expected too-long error: {msg}"
        );
    }
}
