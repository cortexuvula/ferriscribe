//! `generate_letter_from_document` and `cancel_letter_writer` Tauri commands —
//! the standalone Letter Writer.
//!
//! Unlike the other generation commands, this one is not tied to a recording:
//! it takes already-extracted document text (typically OCR'd by the existing
//! `ocr_documents` pipeline) plus a few optional fields and freeform writer's
//! instructions, and returns a drafted letter. The result is ephemeral — it is
//! not persisted to the DB — so a future "letters" table can be layered on
//! without changing this command's signature.

use std::sync::Arc;

use medical_core::error::{AppError, AppResult};
use medical_processing::document_generator;
use serde::{Deserialize, Serialize};
use tauri::Emitter;
use tokio_util::sync::CancellationToken;
use tracing::debug;

use crate::state::AppState;

use super::helpers::{build_completion_request, ensure_prompt_within_cap, load_config};
use super::stream::{emit_ai_server_busy, stream_to_completion_cancellable_with_busy};
use super::{MAX_DOCUMENT_CHARS, MAX_LETTER_TYPE_CHARS};

/// Cap on the freeform writer's instructions — the one Letter Writer input
/// the other caps don't already cover (`document_text` has
/// [`MAX_DOCUMENT_CHARS`], the custom prompt has `MAX_CONTEXT_CHARS`).
/// Same budget as every other user-supplied prompt text.
const MAX_USER_INSTRUCTIONS_CHARS: usize = 50_000;
const MAX_RECIPIENT_CHARS: usize = 300;
const MAX_TONE_CHARS: usize = 100;
const MAX_RE_LINE_CHARS: usize = 500;

/// Event name emitted by [`generate_letter_from_document`].
/// Kept strictly separate from `generation-progress` so standalone Letter Writer
/// runs never contaminate recording-based `GenerateTab` listeners.
pub(crate) const LETTER_WRITER_PROGRESS_EVENT: &str = "letter-writer-progress";

/// Live progress payload for `letter-writer-progress`.
/// Counts and durations only — never document or letter content (AGENTS.md PHI rule).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct LetterWriterProgress {
    pub phase: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status_message: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tokens_generated: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thinking_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub elapsed_ms: Option<u64>,
}

/// RAII concurrency + cancellation guard for the standalone Letter Writer.
/// Clears `AppState::letter_writer_cancel` on every exit path (completion,
/// error, cancellation, or panic unwind).
struct LetterWriterGuard {
    slot: Arc<std::sync::Mutex<Option<CancellationToken>>>,
}

impl Drop for LetterWriterGuard {
    fn drop(&mut self) {
        match self.slot.lock() {
            Ok(mut guard) => {
                *guard = None;
            }
            Err(poisoned) => {
                tracing::error!("letter_writer_cancel mutex poisoned; clearing slot on guard drop");
                *poisoned.into_inner() = None;
            }
        }
    }
}

fn acquire_letter_writer_slot(
    state: &AppState,
) -> AppResult<(LetterWriterGuard, CancellationToken)> {
    let mut guard = state
        .letter_writer_cancel
        .lock()
        .map_err(|e| AppError::MutexPoisoned(format!("letter_writer_cancel: {e}")))?;
    if guard.is_some() {
        return Err(AppError::Other(
            "A letter generation is already in progress.".to_string(),
        ));
    }
    let token = CancellationToken::new();
    *guard = Some(token.clone());
    Ok((
        LetterWriterGuard {
            slot: Arc::clone(&state.letter_writer_cancel),
        },
        token,
    ))
}

fn trim_and_cap_optional(
    raw: Option<&str>,
    field_label: &str,
    max_chars: usize,
) -> AppResult<Option<String>> {
    let Some(trimmed) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    let len = trimmed.chars().count();
    if len > max_chars {
        return Err(AppError::InvalidInput(format!(
            "{field_label} too large: {len} chars, limit is {max_chars}"
        )));
    }
    Ok(Some(trimmed.to_string()))
}

/// Cancel an in-flight [`generate_letter_from_document`] run.
///
/// Returns `Ok(true)` if an active generation was found and signalled to
/// cancel, or `Ok(false)` if no Letter Writer generation is currently running.
#[tauri::command]
pub async fn cancel_letter_writer(state: tauri::State<'_, AppState>) -> AppResult<bool> {
    cancel_letter_writer_inner(&state)
}

pub(crate) fn cancel_letter_writer_inner(state: &AppState) -> AppResult<bool> {
    let guard = state
        .letter_writer_cancel
        .lock()
        .map_err(|e| AppError::MutexPoisoned(format!("letter_writer_cancel: {e}")))?;
    if let Some(token) = guard.as_ref() {
        let was_active = !token.is_cancelled();
        token.cancel();
        Ok(was_active)
    } else {
        Ok(false)
    }
}

/// Draft a letter from a source document (e.g. OCR'd text) plus optional
/// structured fields and freeform writer's instructions.
///
/// Standalone: no recording is required and nothing is persisted. The OCR step
/// itself is handled by the existing `ocr_documents` command; this command only
/// does the text → letter generation, using the standard AI model
/// (`config.ai_model`) — the OCR/vision model is not used here.
///
/// Streams with the shared 600s first-chunk / 120s mid-stream idle timeouts,
/// supports cancellation via [`cancel_letter_writer`], rejects overlapping
/// calls while one is in flight, and emits `letter-writer-progress` events.
#[tauri::command]
#[allow(clippy::too_many_arguments)]
pub async fn generate_letter_from_document(
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
    document_text: String,
    recipient: Option<String>,
    letter_type: Option<String>,
    tone: Option<String>,
    re_line: Option<String>,
    user_instructions: Option<String>,
) -> AppResult<String> {
    generate_letter_from_document_with_busy(
        &state,
        |payload| {
            let _ = app.emit(LETTER_WRITER_PROGRESS_EVENT, payload);
        },
        |provider, kind| {
            emit_ai_server_busy(Some(&app), provider, kind);
        },
        document_text,
        recipient,
        letter_type,
        tone,
        re_line,
        user_instructions,
    )
    .await
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
async fn generate_letter_from_document_inner(
    state: &AppState,
    emit_progress: impl FnMut(LetterWriterProgress),
    document_text: String,
    recipient: Option<String>,
    letter_type: Option<String>,
    tone: Option<String>,
    re_line: Option<String>,
    user_instructions: Option<String>,
) -> AppResult<String> {
    generate_letter_from_document_with_busy(
        state,
        emit_progress,
        |_, _| {},
        document_text,
        recipient,
        letter_type,
        tone,
        re_line,
        user_instructions,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn generate_letter_from_document_with_busy(
    state: &AppState,
    mut emit_progress: impl FnMut(LetterWriterProgress),
    mut on_busy: impl FnMut(&str, &'static str),
    document_text: String,
    recipient: Option<String>,
    letter_type: Option<String>,
    tone: Option<String>,
    re_line: Option<String>,
    user_instructions: Option<String>,
) -> AppResult<String> {
    let document_text = document_text.trim().to_string();
    if document_text.is_empty() {
        return Err(AppError::InvalidInput(
            "Document text is empty. OCR or paste a document first.".to_string(),
        ));
    }
    let document_chars = document_text.chars().count();
    if document_chars > MAX_DOCUMENT_CHARS {
        return Err(AppError::InvalidInput(format!(
            "Document too large: {document_chars} chars, limit is {MAX_DOCUMENT_CHARS}"
        )));
    }

    let recipient = trim_and_cap_optional(recipient.as_deref(), "Recipient", MAX_RECIPIENT_CHARS)?;
    let letter_type =
        trim_and_cap_optional(letter_type.as_deref(), "Letter type", MAX_LETTER_TYPE_CHARS)?;
    let tone = trim_and_cap_optional(tone.as_deref(), "Tone", MAX_TONE_CHARS)?;
    let re_line = trim_and_cap_optional(re_line.as_deref(), "RE line", MAX_RE_LINE_CHARS)?;
    // The freeform instructions are user prompt input too — cap them by Unicode
    // scalar count like every other user-supplied prompt text.
    let user_instructions = trim_and_cap_optional(
        user_instructions.as_deref(),
        "Instructions",
        MAX_USER_INSTRUCTIONS_CHARS,
    )?;

    // Reject overlapping runs BEFORE emitting any progress event so a rejected
    // second call never clobbers the active run's progress UI.
    let (_guard, cancel_token) = acquire_letter_writer_slot(state)?;
    let started_at = std::time::Instant::now();

    let result = run_letter_writer_stream(
        state,
        &cancel_token,
        &mut emit_progress,
        &mut on_busy,
        &document_text,
        document_chars,
        recipient.as_deref(),
        letter_type.as_deref(),
        tone.as_deref(),
        re_line.as_deref(),
        user_instructions.as_deref(),
    )
    .await;

    match result {
        Ok((letter, final_stats)) => {
            emit_progress(LetterWriterProgress {
                phase: "completed".to_string(),
                status_message: None,
                tokens_generated: Some(final_stats.tokens_generated),
                thinking_tokens: (final_stats.thinking_tokens > 0)
                    .then_some(final_stats.thinking_tokens),
                elapsed_ms: Some(started_at.elapsed().as_millis() as u64),
            });
            Ok(letter)
        }
        Err(AppError::Cancelled) => {
            emit_progress(LetterWriterProgress {
                phase: "cancelled".to_string(),
                status_message: None,
                tokens_generated: None,
                thinking_tokens: None,
                elapsed_ms: Some(started_at.elapsed().as_millis() as u64),
            });
            Err(AppError::Cancelled)
        }
        Err(err) => {
            emit_progress(LetterWriterProgress {
                phase: "error".to_string(),
                status_message: None,
                tokens_generated: None,
                thinking_tokens: None,
                elapsed_ms: Some(started_at.elapsed().as_millis() as u64),
            });
            Err(err)
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_letter_writer_stream(
    state: &AppState,
    cancel_token: &CancellationToken,
    emit_progress: &mut impl FnMut(LetterWriterProgress),
    on_busy: &mut impl FnMut(&str, &'static str),
    document_text: &str,
    document_chars: usize,
    recipient: Option<&str>,
    letter_type: Option<&str>,
    tone: Option<&str>,
    re_line: Option<&str>,
    user_instructions: Option<&str>,
) -> AppResult<(String, super::stream::CancellableStreamProgress)> {
    let config = tokio::select! {
        biased;
        _ = cancel_token.cancelled() => return Err(AppError::Cancelled),
        res = load_config(&state.db) => res?,
    };

    // Same generation-time cap every custom prompt gets — covers configs
    // that arrived via sync.
    ensure_prompt_within_cap(
        config.custom_letter_writer_prompt.as_deref(),
        "letter writer",
    )?;

    // Capture frozen dispatch FIRST and preflight that exact bound target.
    // Reuses the GenerateLetter variant — same AI provider/model tier — so no
    // new CommandKind is needed.
    let dispatch = tokio::select! {
        biased;
        _ = cancel_token.cancelled() => return Err(AppError::Cancelled),
        res = crate::commands::providers::capture_ai_dispatch(state, &config.ai_provider) => res?,
    };
    tokio::select! {
        biased;
        _ = cancel_token.cancelled() => return Err(AppError::Cancelled),
        res = crate::commands::providers::preflight_ai_dispatch(
            state,
            medical_core::preflight::CommandKind::GenerateLetter,
            &config,
            &dispatch,
        ) => res?,
    };
    let provider = dispatch.provider;

    let (system_prompt, user_prompt) = document_generator::build_letter_from_document_prompt(
        document_text,
        recipient,
        letter_type,
        tone,
        re_line,
        user_instructions,
        config.custom_letter_writer_prompt.as_deref(),
    );

    // Log counts/lengths only — never document or letter content (PHI).
    debug!(
        provider = %provider.name(),
        document_chars,
        has_instructions = user_instructions.is_some(),
        "generate_letter_from_document",
    );

    let request = build_completion_request(
        system_prompt,
        user_prompt,
        config.ai_model,
        config.temperature,
        None,
    );

    let provider_name = provider.name().to_string();
    let (response, final_stats) = stream_to_completion_cancellable_with_busy(
        &provider,
        cancel_token,
        |update| {
            let status_message = if update.phase == "waiting" {
                Some(match update.wait_attempt {
                    Some(attempt) => format!("Waiting — AI server busy (retry {attempt})"),
                    None => "Waiting for AI server…".to_string(),
                })
            } else {
                None
            };
            emit_progress(LetterWriterProgress {
                phase: update.phase.to_string(),
                status_message,
                tokens_generated: Some(update.tokens_generated),
                thinking_tokens: (update.thinking_tokens > 0).then_some(update.thinking_tokens),
                elapsed_ms: Some(update.elapsed_ms),
            });
        },
        |kind| {
            on_busy(&provider_name, kind);
        },
        request,
    )
    .await
    .map_err(|e| match e {
        // Preserve EndpointOffline (offline dialog) and Cancelled verbatim.
        AppError::EndpointOffline { .. } | AppError::Cancelled => e,
        _ => AppError::ai_provider(format!(
            "AI completion failed: {}",
            crate::commands::unwrap_app_error_message(e)
        )),
    })?;

    let letter = document_generator::strip_markdown(&response.content);
    if letter.trim().is_empty() {
        return Err(AppError::ai_provider(
            "AI returned an empty letter.".to_string(),
        ));
    }

    // Ephemeral: no DB write. A future letters table can be added without
    // changing this command's signature.
    Ok((letter, final_stats))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::generation::test_helpers::{
        MockCompletionProvider, ScriptedStreamProvider, build_test_state_with_provider,
    };
    use medical_core::types::StreamChunk;
    use medical_core::types::settings::AppConfig;

    fn base_config() -> AppConfig {
        let mut config = AppConfig::default();
        config.ai_provider = "ollama".to_string();
        // Loopback → preflight probe is skipped; the mock serves completions.
        config.ollama_host = "localhost".to_string();
        config.ai_model = "llama3".to_string();
        config
    }

    #[tokio::test]
    async fn letter_writer_rejects_instructions_over_the_cap() {
        let provider = std::sync::Arc::new(MockCompletionProvider::new(
            "ollama",
            "Dear patient, follow up in two weeks.",
            64,
        ));
        let (state, _rid) =
            build_test_state_with_provider(base_config(), "Patient reports back pain.", provider)
                .await;

        let result = generate_letter_from_document_inner(
            &state,
            |_| {},
            "Synthetic document text.".to_string(),
            None,
            None,
            None,
            None,
            Some("x".repeat(MAX_USER_INSTRUCTIONS_CHARS + 1)),
        )
        .await;
        let err = result.expect_err("instructions over the cap must be rejected");
        assert!(
            matches!(err, AppError::InvalidInput(_)),
            "expected InvalidInput, got: {err}"
        );
        assert!(
            err.to_string().contains("Instructions too large"),
            "expected cap-style error, got: {err}"
        );
    }

    #[tokio::test]
    async fn letter_writer_accepts_instructions_at_the_cap() {
        let provider = std::sync::Arc::new(MockCompletionProvider::new(
            "ollama",
            "Dear patient, follow up in two weeks.",
            64,
        ));
        let (state, _rid) =
            build_test_state_with_provider(base_config(), "Patient reports back pain.", provider)
                .await;

        let letter = generate_letter_from_document_inner(
            &state,
            |_| {},
            "Synthetic document text.".to_string(),
            None,
            None,
            None,
            None,
            Some("y".repeat(MAX_USER_INSTRUCTIONS_CHARS)),
        )
        .await
        .expect("instructions at exactly the cap are accepted");
        assert!(!letter.is_empty());
    }

    #[tokio::test]
    async fn letter_writer_counts_unicode_chars_not_utf8_bytes() {
        let provider = std::sync::Arc::new(MockCompletionProvider::new(
            "ollama",
            "Dear patient, follow up in two weeks.",
            64,
        ));
        let (state, _rid) =
            build_test_state_with_provider(base_config(), "transcript", provider).await;

        // "é" is 2 UTF-8 bytes; MAX_USER_INSTRUCTIONS_CHARS of them is 100_000
        // bytes (> 50_000 bytes) but exactly 50_000 chars — MUST succeed.
        let unicode_instructions = "é".repeat(MAX_USER_INSTRUCTIONS_CHARS);
        assert!(unicode_instructions.len() > MAX_USER_INSTRUCTIONS_CHARS);
        let letter = generate_letter_from_document_inner(
            &state,
            |_| {},
            "é".repeat(1_000),
            Some("  Dr. René  ".into()),
            Some("  Follow-up  ".into()),
            Some("  warm  ".into()),
            Some("  RE: Patient  ".into()),
            Some(unicode_instructions),
        )
        .await
        .expect("multi-byte Unicode within char cap must be accepted");
        assert!(!letter.is_empty());

        // Exceeding recipient/letter_type/tone/re_line caps must be rejected
        assert!(matches!(
            generate_letter_from_document_inner(
                &state,
                |_| {},
                "Doc".into(),
                Some("r".repeat(MAX_RECIPIENT_CHARS + 1)),
                None,
                None,
                None,
                None,
            )
            .await,
            Err(AppError::InvalidInput(_))
        ));
        assert!(matches!(
            generate_letter_from_document_inner(
                &state,
                |_| {},
                "Doc".into(),
                None,
                Some("l".repeat(MAX_LETTER_TYPE_CHARS + 1)),
                None,
                None,
                None,
            )
            .await,
            Err(AppError::InvalidInput(_))
        ));
        assert!(matches!(
            generate_letter_from_document_inner(
                &state,
                |_| {},
                "Doc".into(),
                None,
                None,
                Some("t".repeat(MAX_TONE_CHARS + 1)),
                None,
                None,
            )
            .await,
            Err(AppError::InvalidInput(_))
        ));
        assert!(matches!(
            generate_letter_from_document_inner(
                &state,
                |_| {},
                "Doc".into(),
                None,
                None,
                None,
                Some("e".repeat(MAX_RE_LINE_CHARS + 1)),
                None,
            )
            .await,
            Err(AppError::InvalidInput(_))
        ));
    }

    #[tokio::test]
    async fn letter_writer_emits_thinking_streaming_completed_progress_json() {
        let provider = Arc::new(ScriptedStreamProvider {
            name: "ollama",
            chunks: vec![
                Ok(StreamChunk::ReasoningDelta { len: 40 }),
                Ok(StreamChunk::Delta {
                    text: "Dear patient, your labs are normal.".into(),
                }),
                Ok(StreamChunk::Done),
            ],
            stall_after_last: false,
        });
        let (state, _rid) =
            build_test_state_with_provider(base_config(), "transcript", provider).await;

        let mut events = Vec::new();
        let letter = generate_letter_from_document_inner(
            &state,
            |ev| events.push(ev),
            "Synthetic lab report.".into(),
            None,
            None,
            None,
            None,
            None,
        )
        .await
        .expect("stream succeeds");
        assert_eq!(letter, "Dear patient, your labs are normal.");
        assert!(events.iter().any(|e| e.phase == "thinking"));
        assert!(events.iter().any(|e| e.phase == "streaming"));
        let last = events.last().expect("terminal event");
        assert_eq!(last.phase, "completed");

        // Verify camelCase wire JSON contract shared with frontend-fixer
        let json = serde_json::to_value(last).expect("serialize progress");
        assert_eq!(json["phase"], "completed");
        assert!(json.get("tokensGenerated").is_some());
        assert!(json.get("thinkingTokens").is_some());
        assert!(json.get("elapsedMs").is_some());
    }

    #[tokio::test]
    async fn letter_writer_concurrency_guard_and_cancellation() {
        // Stalled stream keeps the first generation in flight until cancelled.
        let provider = Arc::new(ScriptedStreamProvider {
            name: "ollama",
            chunks: vec![Ok(StreamChunk::Delta {
                text: "Dear ".into(),
            })],
            stall_after_last: true,
        });
        let (state, _rid) =
            build_test_state_with_provider(base_config(), "transcript", provider).await;
        let state = Arc::new(state);

        // Idle cancel returns false
        assert!(!cancel_letter_writer_inner(&state).expect("idle cancel"));

        let events = Arc::new(std::sync::Mutex::new(Vec::<LetterWriterProgress>::new()));
        let events_task = Arc::clone(&events);
        let state_task = Arc::clone(&state);
        let first = tokio::spawn(async move {
            generate_letter_from_document_inner(
                &state_task,
                move |ev| events_task.lock().unwrap().push(ev),
                "Synthetic source document.".into(),
                None,
                None,
                None,
                None,
                None,
            )
            .await
        });

        // Wait until the first run has acquired the concurrency slot
        for _ in 0..50 {
            if state.letter_writer_cancel.lock().unwrap().is_some() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(state.letter_writer_cancel.lock().unwrap().is_some());

        // Overlapping second call must be rejected cleanly
        let overlap_err = generate_letter_from_document_inner(
            &state,
            |_| {},
            "Another doc.".into(),
            None,
            None,
            None,
            None,
            None,
        )
        .await
        .expect_err("overlapping letter writer call must be rejected");
        assert!(
            overlap_err.to_string().contains("already in progress"),
            "unexpected overlap error: {overlap_err}"
        );

        // Cancel the active run -> returns true
        assert!(
            cancel_letter_writer_inner(&state).expect("active cancel"),
            "cancel_letter_writer must return true when cancelling an active run"
        );

        let first_err = first
            .await
            .expect("join")
            .expect_err("cancelled run must return Err");
        assert!(
            matches!(first_err, AppError::Cancelled),
            "expected AppError::Cancelled, got: {first_err:?}"
        );

        // Guard must have cleaned up the slot and emitted a terminal cancelled event
        assert!(state.letter_writer_cancel.lock().unwrap().is_none());
        assert!(!cancel_letter_writer_inner(&state).expect("post-cancel idle"));
        let recorded = events.lock().unwrap();
        assert_eq!(
            recorded.last().map(|e| e.phase.as_str()),
            Some("cancelled"),
            "expected terminal cancelled progress event: {recorded:?}"
        );
    }
}
