//! Cancellable SSE chat streaming driver, typed event sink, deterministic
//! `std::sync::Mutex` cancel-slot management, and supervisor task.

use std::sync::Arc;
use std::time::{Duration, Instant};

use futures_util::StreamExt;
use serde::Serialize;
use tauri::Emitter;
use tokio_util::sync::CancellationToken;
use tracing::{debug, error};

use medical_ai_providers::http_client::{WaitEvent, with_wait_observer};
use medical_core::error::{AppError, AppResult};
use medical_core::types::{CompletionRequest, StreamChunk, UsageInfo};

use crate::commands::chat_docs;
use crate::commands::generation::stream::emit_ai_server_busy;
use crate::state::AppState;

use super::prompt::{compose_system_prompt, resolve_model, resolve_system_prompt, trim_history};
use super::{
    ChatDocumentInput, ChatMessageInput, check_document_size, next_slot_id,
    validate_and_convert_messages, validate_chat_messages,
};

/// First-chunk timeout for `chat_stream` (cold model load / prompt prefill).
/// Mirrors `commands/generation/stream.rs`.
const CHAT_STREAM_FIRST_CHUNK_TIMEOUT: Duration = Duration::from_secs(600);

/// Mid-stream idle timeout for `chat_stream` — resets on both `Delta` and
/// `ReasoningDelta`. Enforces the consumer-side timeout relied on by
/// `ai-providers`' 1h `STREAM_TOTAL_TIMEOUT`.
const CHAT_STREAM_IDLE_TIMEOUT: Duration = Duration::from_secs(120);

/// Minimum interval between `chat-thinking` heartbeat events emitted during
/// model reasoning.
const CHAT_THINKING_THROTTLE: Duration = Duration::from_secs(2);
/// Delay before emitting the first `chat-waiting` heartbeat while queued or loading.
const CHAT_SLOW_START_INITIAL: Duration = Duration::from_secs(5);
/// Interval between subsequent `chat-waiting` heartbeats until first chunk arrives.
const CHAT_SLOW_START_INTERVAL: Duration = Duration::from_secs(15);

/// Injectable timeout configuration for [`chat_stream_inner`] so unit tests can
/// exercise first-chunk timeouts, mid-stream stalls, waiting heartbeats, and
/// thinking-event throttling in milliseconds.
#[derive(Debug, Clone, Copy)]
pub(super) struct ChatStreamTimeouts {
    pub first_chunk: Duration,
    pub idle: Duration,
    pub thinking_throttle: Duration,
    pub slow_start_initial: Duration,
    pub slow_start_interval: Duration,
}

impl Default for ChatStreamTimeouts {
    fn default() -> Self {
        Self {
            first_chunk: CHAT_STREAM_FIRST_CHUNK_TIMEOUT,
            idle: CHAT_STREAM_IDLE_TIMEOUT,
            thinking_throttle: CHAT_THINKING_THROTTLE,
            slow_start_initial: CHAT_SLOW_START_INITIAL,
            slow_start_interval: CHAT_SLOW_START_INTERVAL,
        }
    }
}

// ---------------------------------------------------------------------------
// Typed event sink (zero intermediate `serde_json::Value` allocs per token)
// ---------------------------------------------------------------------------

#[derive(Clone, Serialize)]
struct TokenPayload<'a> {
    stream_id: &'a str,
    content: &'a str,
}

#[derive(Clone, Serialize)]
struct ResetPayload<'a> {
    stream_id: &'a str,
}

#[derive(Clone, Serialize)]
struct ThinkingPayload<'a> {
    stream_id: &'a str,
    chars: usize,
}

#[derive(Clone, Serialize)]
struct WaitingPayload<'a> {
    stream_id: &'a str,
    message: &'a str,
}

#[derive(Clone, Serialize)]
struct IndexingPayload<'a> {
    stream_id: &'a str,
    done: usize,
    total: usize,
}

#[derive(Clone, Serialize)]
struct RetrievalModePayload<'a> {
    stream_id: &'a str,
    mode: &'static str,
    bm25_only: bool,
}

#[derive(Clone, Serialize)]
struct DonePayload<'a> {
    stream_id: &'a str,
    usage: Option<&'a UsageInfo>,
    finish_reason: &'a str,
}

#[derive(Clone, Serialize)]
struct ErrorPayload<'a> {
    stream_id: &'a str,
    message: &'a str,
}

/// Sink for chat streaming events. Production emits borrowed payload structs
/// directly over `tauri::AppHandle::emit` without per-token `stream_id` clones
/// or intermediate `serde_json::Value` allocations.
pub(super) trait ChatStreamSink: Send + Sync {
    fn emit_token(&self, stream_id: &str, content: &str);
    fn emit_reset(&self, stream_id: &str);
    fn emit_thinking(&self, stream_id: &str, chars: usize);
    fn emit_waiting(&self, stream_id: &str, message: &str);
    fn emit_server_busy(&self, provider: &str, kind: &'static str);
    fn emit_indexing(&self, stream_id: &str, done: usize, total: usize);
    fn emit_retrieval_mode(&self, stream_id: &str, mode: &'static str, bm25_only: bool);
    fn emit_done(&self, stream_id: &str, usage: Option<&UsageInfo>, finish_reason: &str);
    fn emit_error(&self, stream_id: &str, message: &str);
}

pub(super) struct TauriChatSink(pub tauri::AppHandle);

impl ChatStreamSink for TauriChatSink {
    fn emit_token(&self, stream_id: &str, content: &str) {
        let _ = self
            .0
            .emit("chat-token", TokenPayload { stream_id, content });
    }

    fn emit_reset(&self, stream_id: &str) {
        let _ = self.0.emit("chat-reset", ResetPayload { stream_id });
    }

    fn emit_thinking(&self, stream_id: &str, chars: usize) {
        let _ = self
            .0
            .emit("chat-thinking", ThinkingPayload { stream_id, chars });
    }

    fn emit_waiting(&self, stream_id: &str, message: &str) {
        let _ = self
            .0
            .emit("chat-waiting", WaitingPayload { stream_id, message });
    }

    fn emit_server_busy(&self, provider: &str, kind: &'static str) {
        emit_ai_server_busy(Some(&self.0), provider, kind);
    }

    fn emit_indexing(&self, stream_id: &str, done: usize, total: usize) {
        let _ = self.0.emit(
            "chat-indexing",
            IndexingPayload {
                stream_id,
                done,
                total,
            },
        );
    }

    fn emit_retrieval_mode(&self, stream_id: &str, mode: &'static str, bm25_only: bool) {
        let _ = self.0.emit(
            "chat-retrieval-mode",
            RetrievalModePayload {
                stream_id,
                mode,
                bm25_only,
            },
        );
    }

    fn emit_done(&self, stream_id: &str, usage: Option<&UsageInfo>, finish_reason: &str) {
        let _ = self.0.emit(
            "chat-done",
            DonePayload {
                stream_id,
                usage,
                finish_reason,
            },
        );
    }

    fn emit_error(&self, stream_id: &str, message: &str) {
        let _ = self
            .0
            .emit("chat-error", ErrorPayload { stream_id, message });
    }
}

// ---------------------------------------------------------------------------
// Deterministic synchronous cancel-slot guard
// ---------------------------------------------------------------------------

/// Clear `state.chat_stream_cancel` synchronously if and only if `slot_id`
/// still owns it. Recovers from mutex poisoning so cleanup always succeeds.
fn clear_stream_slot_if_owned(
    slot_mutex: &std::sync::Mutex<Option<(u64, String, CancellationToken)>>,
    slot_id: u64,
) {
    let mut slot = slot_mutex.lock().unwrap_or_else(|e| {
        tracing::warn!(
            poisoned = true,
            "chat_stream_cancel poisoned during cleanup"
        );
        e.into_inner()
    });
    if slot.as_ref().is_some_and(|(id, _, _)| *id == slot_id) {
        *slot = None;
    }
}

/// RAII drop guard protecting `state.chat_stream_cancel` during the pre-spawn
/// phase of `chat_stream_inner` (config load, dispatch, preflight, indexing,
/// `complete_stream`). Disarmed only when ownership transfers to the spawned
/// supervisor task (or after explicit cancellation cleanup). Because
/// `chat_stream_cancel` is a `std::sync::Mutex`, `Drop` clears the slot
/// synchronously and deterministically with zero async spawn races.
struct ChatStreamSlotGuard {
    slot: Arc<std::sync::Mutex<Option<(u64, String, CancellationToken)>>>,
    slot_id: u64,
    armed: bool,
}

impl ChatStreamSlotGuard {
    fn new(
        slot: Arc<std::sync::Mutex<Option<(u64, String, CancellationToken)>>>,
        slot_id: u64,
    ) -> Self {
        Self {
            slot,
            slot_id,
            armed: true,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for ChatStreamSlotGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        clear_stream_slot_if_owned(&self.slot, self.slot_id);
    }
}

/// Emit a terminal `chat-done` (`finish_reason: "cancelled"`) and clear the
/// active-stream cancel slot if `slot_id` still owns it. Used when a stream
/// is cancelled or superseded during preflight, document indexing, or stream
/// startup before the background worker task is spawned.
fn finish_cancelled_chat_stream(
    sink: &Arc<dyn ChatStreamSink>,
    state: &AppState,
    slot_guard: &mut ChatStreamSlotGuard,
    slot_id: u64,
    stream_id: &str,
) {
    clear_stream_slot_if_owned(&state.chat_stream_cancel, slot_id);
    slot_guard.disarm();
    sink.emit_done(stream_id, None, "cancelled");
}

// ---------------------------------------------------------------------------
// Streaming driver & cancellation
// ---------------------------------------------------------------------------

/// Testable core of `chat_stream`, decoupled from `tauri::AppHandle` /
/// `tauri::State`. Returns `Ok(Some(supervisor_handle))` once the background
/// stream worker + supervisor have been spawned, or `Ok(None)` if cancelled
/// before spawn (in which case a single `chat-done` with
/// `finish_reason: "cancelled"` has already been emitted).
#[allow(clippy::too_many_arguments)]
pub(super) async fn chat_stream_inner(
    state: &AppState,
    sink: Arc<dyn ChatStreamSink>,
    messages: Vec<ChatMessageInput>,
    model: Option<String>,
    system_prompt: Option<String>,
    documents: Option<Vec<ChatDocumentInput>>,
    stream_id: Option<String>,
    timeouts: ChatStreamTimeouts,
) -> AppResult<Option<tokio::task::JoinHandle<()>>> {
    // Validate ALL inputs BEFORE superseding any running stream or running
    // DB / network preflight.
    validate_chat_messages(&messages)?;
    let doc_chars = check_document_size(documents.as_deref())?;

    // Register this stream as the active one under a backend-generated
    // monotonic ownership id, cancelling any predecessor.
    let stream_id = stream_id
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    let slot_id = next_slot_id();
    let cancel = {
        let mut slot = state.chat_stream_cancel.lock().unwrap_or_else(|e| {
            tracing::warn!(
                poisoned = true,
                "chat_stream_cancel poisoned on stream start"
            );
            e.into_inner()
        });
        let cancel = CancellationToken::new();
        if let Some((_, _, prev)) = slot.replace((slot_id, stream_id.clone(), cancel.clone())) {
            prev.cancel();
            tracing::info!("chat_stream: superseding previous stream; cancelling it");
        }
        cancel
    };
    let mut slot_guard = ChatStreamSlotGuard::new(Arc::clone(&state.chat_stream_cancel), slot_id);

    // Load full config FIRST for dispatch + preflight (also provides model/temp).
    let cfg = tokio::select! {
        biased;
        _ = cancel.cancelled() => {
            finish_cancelled_chat_stream(&sink, state, &mut slot_guard, slot_id, &stream_id);
            return Ok(None);
        }
        res = crate::commands::load_app_config(&state.db, "chat") => res?,
    };
    let settings_model = cfg.ai_model.clone();
    let settings_temp = cfg.temperature;

    // Capture exact configured provider and preflight that exact bound target,
    // honoring cancellation/superseding during preflight.
    let dispatch = tokio::select! {
        biased;
        _ = cancel.cancelled() => {
            finish_cancelled_chat_stream(&sink, state, &mut slot_guard, slot_id, &stream_id);
            return Ok(None);
        }
        res = crate::commands::providers::capture_exact_ai_dispatch(state, &cfg.ai_provider) => res?,
    };
    tokio::select! {
        biased;
        _ = cancel.cancelled() => {
            finish_cancelled_chat_stream(&sink, state, &mut slot_guard, slot_id, &stream_id);
            return Ok(None);
        }
        res = crate::commands::providers::preflight_ai_dispatch(
            state,
            medical_core::preflight::CommandKind::Chat,
            &cfg,
            &dispatch,
        ) => res?,
    };
    let bound_provider = dispatch.bound.clone();
    let provider_display = bound_provider
        .as_ref()
        .map(|b| b.display_name().to_string())
        .unwrap_or_else(|| dispatch.provider.name().to_string());
    let provider = dispatch.provider;

    // Retrieval query for chart-review mode — composed BEFORE `messages`
    // is consumed. Includes a slice of the preceding turn so follow-ups
    // keep their conversational referents.
    let retrieval_query = chat_docs::compose_retrieval_query(&messages);
    let messages = trim_history(messages);
    let core_messages = validate_and_convert_messages(messages)?;

    let has_documents = documents.as_deref().is_some_and(|d| !d.is_empty());

    // Document mode: stuff whole documents when they fit the context
    // budget; retrieve cited excerpts when they don't (chart-review scale).
    let resolved_system = if doc_chars > chat_docs::STUFFING_CHAR_LIMIT {
        let base = resolve_system_prompt(system_prompt).expect("resolver always returns Some");
        let docs = documents.as_deref().expect("non-empty checked above");
        let progress_sink = Arc::clone(&sink);
        let progress_stream_id = stream_id.clone();
        let on_progress: chat_docs::IndexingProgressCallback = Arc::new(move |done, total| {
            progress_sink.emit_indexing(&progress_stream_id, done, total);
        });
        let Some(retrieval) = chat_docs::retrieve_excerpts_cancellable_with_progress(
            &state.chat_doc_index,
            docs,
            &retrieval_query,
            || chat_docs::embeddings_for_dispatch(state, &cfg, bound_provider.as_ref()),
            &cancel,
            Some(on_progress),
        )
        .await?
        else {
            finish_cancelled_chat_stream(&sink, state, &mut slot_guard, slot_id, &stream_id);
            return Ok(None);
        };
        if retrieval.bm25_only {
            debug!(
                stream_id = %stream_id,
                excerpt_count = retrieval.excerpts.len(),
                "chat_stream: chart review using BM25/FTS5-only excerpts"
            );
        }
        sink.emit_retrieval_mode(&stream_id, "retrieval", retrieval.bm25_only);
        let mut prompt = base;
        prompt.push_str(&chat_docs::build_excerpt_section_with_mode(
            &retrieval.excerpts,
            retrieval.bm25_only,
        ));
        prompt
    } else {
        chat_docs::clear_doc_index(&state.chat_doc_index).await;
        if has_documents {
            sink.emit_retrieval_mode(&stream_id, "stuffing", false);
        }
        compose_system_prompt(system_prompt, documents.as_deref())
    };

    if cancel.is_cancelled() {
        finish_cancelled_chat_stream(&sink, state, &mut slot_guard, slot_id, &stream_id);
        return Ok(None);
    }

    let resolved_model = resolve_model(model, settings_model);
    let provider_id = provider.name().to_string();
    let stream_started_at = Instant::now();
    let first_chunk_deadline = stream_started_at + timeouts.first_chunk;
    let first_chunk_deadline_tokio = tokio::time::Instant::now() + timeouts.first_chunk;
    let request = CompletionRequest {
        model: resolved_model.clone(),
        messages: core_messages,
        temperature: Some(settings_temp),
        max_tokens: Some(4096),
        system_prompt: Some(resolved_system),
        reasoning_effort: None,
        timeout: Some(timeouts.first_chunk),
    };

    debug!("chat_stream: calling provider '{}'", provider_id);

    let (wait_tx, mut wait_rx) = tokio::sync::mpsc::unbounded_channel::<WaitEvent>();
    let observer = Arc::new(move |ev: WaitEvent| {
        let _ = wait_tx.send(ev);
    });
    let mut open_fut = Box::pin(with_wait_observer(
        observer,
        provider.complete_stream(request),
    ));
    let mut slow_timer = Box::pin(tokio::time::sleep(timeouts.slow_start_initial));

    let mut stream = loop {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                finish_cancelled_chat_stream(&sink, state, &mut slot_guard, slot_id, &stream_id);
                return Ok(None);
            }
            res = &mut open_fut => match res {
                Ok(s) => break s,
                Err(e) => {
                    if e.to_string().contains("timed out") {
                        sink.emit_server_busy(&provider_id, "header_timeout");
                    }
                    return Err(match e {
                        // Preserve EndpointOffline as-is so the frontend dialog can fire.
                        AppError::EndpointOffline { .. } => e,
                        _ => AppError::ai_provider(format!(
                            "Failed to start streaming: {}",
                            crate::commands::unwrap_app_error_message(e)
                        )),
                    });
                }
            },
            Some(ev) = wait_rx.recv() => {
                let WaitEvent::BusyRetry { attempt, .. } = ev;
                sink.emit_server_busy(&provider_id, "busy_retry");
                let msg = format!("AI server is busy — retrying (attempt {attempt})…");
                sink.emit_waiting(&stream_id, &msg);
                slow_timer
                    .as_mut()
                    .reset(tokio::time::Instant::now() + timeouts.slow_start_interval);
            }
            _ = &mut slow_timer => {
                sink.emit_server_busy(&provider_id, "slow_start");
                sink.emit_waiting(
                    &stream_id,
                    "Waiting for local AI server (busy or loading model)…",
                );
                slow_timer
                    .as_mut()
                    .reset(tokio::time::Instant::now() + timeouts.slow_start_interval);
            }
            _ = tokio::time::sleep_until(first_chunk_deadline_tokio) => {
                sink.emit_server_busy(&provider_id, "header_timeout");
                return Err(AppError::ai_provider(format!(
                    "Model did not start responding within {}s (still loading or processing prompt)",
                    timeouts.first_chunk.as_secs()
                )));
            }
        }
    };

    // Hand slot ownership to the supervisor task before spawning so pre-spawn
    // drop cleanup never races the live worker.
    slot_guard.disarm();

    let worker_sink = Arc::clone(&sink);
    let worker_stream_id = stream_id.clone();
    let worker_cancel = cancel.clone();
    let worker_provider_id = provider_id;
    let worker = tokio::spawn(async move {
        let mut usage: Option<UsageInfo> = None;
        let mut finish_reason: Option<String> = None;
        let mut saw_done = false;
        let mut saw_any_chunk = false;
        let mut saw_non_whitespace_delta = false;
        let mut thinking_chars: usize = 0;
        let mut last_thinking_emit: Option<Instant> = None;

        loop {
            let waiting_for_first = !saw_any_chunk;
            let chunk = if waiting_for_first {
                let remaining = first_chunk_deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    worker_sink.emit_server_busy(&worker_provider_id, "header_timeout");
                    let msg = format!(
                        "Model did not start responding within {}s (still loading or processing prompt)",
                        timeouts.first_chunk.as_secs()
                    );
                    error!(
                        stream_id = %worker_stream_id,
                        waiting_for_first = true,
                        timeout_secs = timeouts.first_chunk.as_secs(),
                        "chat_stream timed out"
                    );
                    return Err(AppError::ai_provider(msg));
                }
                tokio::select! {
                    biased;
                    _ = worker_cancel.cancelled() => {
                        worker_sink.emit_done(&worker_stream_id, None, "cancelled");
                        return Ok::<(), AppError>(());
                    }
                    next = stream.next() => match next {
                        Some(result) => result,
                        None => break,
                    },
                    _ = &mut slow_timer => {
                        worker_sink.emit_server_busy(&worker_provider_id, "slow_start");
                        worker_sink.emit_waiting(
                            &worker_stream_id,
                            "Waiting for local AI server (busy or loading model)…",
                        );
                        slow_timer
                            .as_mut()
                            .reset(tokio::time::Instant::now() + timeouts.slow_start_interval);
                        continue;
                    }
                    _ = tokio::time::sleep_until(first_chunk_deadline_tokio) => {
                        worker_sink.emit_server_busy(&worker_provider_id, "header_timeout");
                        let msg = format!(
                            "Model did not start responding within {}s (still loading or processing prompt)",
                            timeouts.first_chunk.as_secs()
                        );
                        error!(
                            stream_id = %worker_stream_id,
                            waiting_for_first = true,
                            timeout_secs = timeouts.first_chunk.as_secs(),
                            "chat_stream timed out"
                        );
                        return Err(AppError::ai_provider(msg));
                    }
                }
            } else {
                tokio::select! {
                    biased;
                    _ = worker_cancel.cancelled() => {
                        worker_sink.emit_done(&worker_stream_id, None, "cancelled");
                        return Ok::<(), AppError>(());
                    }
                    next = tokio::time::timeout(timeouts.idle, stream.next()) => match next {
                        Err(_) => {
                            let msg = format!(
                                "Chat stream stalled — no data from the model for {}s",
                                timeouts.idle.as_secs()
                            );
                            error!(
                                stream_id = %worker_stream_id,
                                waiting_for_first = false,
                                timeout_secs = timeouts.idle.as_secs(),
                                "chat_stream timed out"
                            );
                            return Err(AppError::ai_provider(msg));
                        }
                        Ok(Some(result)) => result,
                        Ok(None) => break,
                    },
                }
            };

            match chunk {
                Ok(chunk) => {
                    saw_any_chunk = true;
                    match chunk {
                        StreamChunk::Delta { text } => {
                            if !text.trim().is_empty() {
                                saw_non_whitespace_delta = true;
                            }
                            worker_sink.emit_token(&worker_stream_id, &text);
                        }
                        StreamChunk::ToolCallDelta { .. } => {}
                        StreamChunk::ReasoningDelta { len } => {
                            thinking_chars = thinking_chars.saturating_add(len);
                            let should_emit = last_thinking_emit
                                .is_none_or(|t| t.elapsed() >= timeouts.thinking_throttle);
                            if should_emit {
                                worker_sink.emit_thinking(&worker_stream_id, thinking_chars);
                                last_thinking_emit = Some(Instant::now());
                            }
                        }
                        StreamChunk::FinishReason { reason } => {
                            finish_reason = Some(reason);
                        }
                        StreamChunk::ResetContent => {
                            // Stray `</think>` / `</thought>` closed a prompt-injected
                            // reasoning prefix; require real answer deltas afterwards
                            // and tell the frontend to wipe any pre-`</think>` tokens.
                            saw_non_whitespace_delta = false;
                            worker_sink.emit_reset(&worker_stream_id);
                        }
                        StreamChunk::Usage(u) => {
                            usage = Some(u);
                        }
                        StreamChunk::Done => {
                            saw_done = true;
                            break;
                        }
                    }
                }
                Err(e) => {
                    // PHI hygiene (AGENTS.md): log static error kind only,
                    // never raw Display strings.
                    error!(
                        stream_id = %worker_stream_id,
                        error_kind = e.kind_str(),
                        "chat_stream chunk error"
                    );
                    return Err(e);
                }
            }
        }

        // Mirror `OpenAiCompatibleClient::complete()` / `complete_with_tools()`:
        // empty visible answer with `finish_reason == "length"` means either the
        // reasoning model burned its entire token budget thinking or the prompt
        // exceeded the model's context window — surface an actionable error
        // instead of silently emitting an empty assistant bubble.
        if !saw_non_whitespace_delta && finish_reason.as_deref() == Some("length") {
            let provider_label = if provider_display.is_empty() {
                "your AI provider"
            } else {
                &provider_display
            };
            if thinking_chars > 0 {
                return Err(AppError::ai_provider(format!(
                    "Model '{resolved_model}' exhausted its output token limit while reasoning (thinking) \
                     and produced no final answer. Disable reasoning for this model in {provider_label}, \
                     or choose a non-reasoning model."
                )));
            }
            return Err(AppError::ai_provider(format!(
                "Model '{resolved_model}' context window exceeded: the prompt is too long for the model, \
                 leaving no room for output. Try a model with a larger context window, \
                 reduce the prompt size, or increase the model's context length in {provider_label}."
            )));
        }

        // Abrupt mid-stream EOF (neither SSE `data: [DONE]` nor a server
        // `finish_reason` arrived): surface as an error instead of a false
        // clean completion so truncated clinical answers are never silent.
        if !saw_done && finish_reason.is_none() {
            error!(
                stream_id = %worker_stream_id,
                "chat_stream: stream ended unexpectedly without Done or finish_reason"
            );
            return Err(AppError::ai_provider(
                "Chat stream ended unexpectedly before the model finished responding. Please retry."
                    .to_string(),
            ));
        }

        let final_reason = finish_reason.as_deref().unwrap_or("stop");
        worker_sink.emit_done(&worker_stream_id, usage.as_ref(), final_reason);
        Ok::<(), AppError>(())
    });

    // Supervisor: guarantees a terminal event even if the worker errors or
    // panics, and clears `chat_stream_cancel` synchronously by `slot_id`.
    let supervisor_sink = Arc::clone(&sink);
    let supervisor_stream_id = stream_id;
    let supervisor_state_cancel = Arc::clone(&state.chat_stream_cancel);
    let supervisor = tokio::spawn(async move {
        let result = worker.await;
        clear_stream_slot_if_owned(&supervisor_state_cancel, slot_id);
        match result {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                let msg = crate::commands::unwrap_app_error_message(e);
                supervisor_sink.emit_error(&supervisor_stream_id, &msg);
            }
            Err(join_err) => {
                // PHI hygiene (AGENTS.md): never log or surface raw Tokio
                // JoinError panic payloads (which carry panic message strings).
                let is_panic = join_err.is_panic();
                let is_cancelled = join_err.is_cancelled();
                error!(
                    stream_id = %supervisor_stream_id,
                    is_panic,
                    is_cancelled,
                    "chat_stream supervisor: worker exited abnormally"
                );
                let msg = if is_panic {
                    "Chat stream encountered an unexpected internal error"
                } else {
                    "Chat stream was cancelled"
                };
                supervisor_sink.emit_error(&supervisor_stream_id, msg);
            }
        }
    });

    Ok(Some(supervisor))
}

/// Testable core of `chat_cancel_stream`.
/// - When `Some(id)` is passed, cancels ONLY if the active stream slot's
///   `stream_id == id`.
/// - When `None` is passed, cancels whatever stream is active AND any
///   in-flight `chat_with_agent` runs.
///
/// Recovers poisoned mutexes so cancellation still propagates after an
/// unrelated panic.
pub(super) fn chat_cancel_stream_inner(
    state: &AppState,
    stream_id: Option<&str>,
) -> AppResult<bool> {
    let mut cancelled = false;
    {
        let slot = state.chat_stream_cancel.lock().unwrap_or_else(|e| {
            tracing::warn!(
                poisoned = true,
                "chat_cancel_stream: chat_stream_cancel poisoned"
            );
            e.into_inner()
        });
        if let Some((_, active_id, token)) = slot.as_ref()
            && (stream_id.is_none() || stream_id == Some(active_id.as_str()))
        {
            tracing::info!(stream_id = %active_id, "chat_cancel_stream: cancelling active stream");
            token.cancel();
            cancelled = true;
        }
    }
    if stream_id.is_none() {
        let agent_cancels = state.chat_agent_cancels.lock().unwrap_or_else(|e| {
            tracing::warn!(
                poisoned = true,
                "chat_cancel_stream: chat_agent_cancels poisoned"
            );
            e.into_inner()
        });
        for token in agent_cancels.values() {
            token.cancel();
            cancelled = true;
        }
    }
    Ok(cancelled)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use medical_core::types::{StreamChunk, UsageInfo, settings::AppConfig};
    use tokio_util::sync::CancellationToken;

    use crate::commands::chat::ChatDocumentInput;
    use crate::commands::chat::test_support::{
        ScriptedChatProvider, build_state_with_custom_provider, user_msg,
    };
    use crate::commands::chat_docs;

    use super::*;

    type CapturedEvents = Arc<std::sync::Mutex<Vec<(String, serde_json::Value)>>>;

    struct RecordingChatSink(CapturedEvents);

    impl ChatStreamSink for RecordingChatSink {
        fn emit_token(&self, stream_id: &str, content: &str) {
            self.0.lock().unwrap().push((
                "chat-token".to_string(),
                serde_json::json!({ "stream_id": stream_id, "content": content }),
            ));
        }

        fn emit_reset(&self, stream_id: &str) {
            self.0.lock().unwrap().push((
                "chat-reset".to_string(),
                serde_json::json!({ "stream_id": stream_id }),
            ));
        }

        fn emit_thinking(&self, stream_id: &str, chars: usize) {
            self.0.lock().unwrap().push((
                "chat-thinking".to_string(),
                serde_json::json!({ "stream_id": stream_id, "chars": chars }),
            ));
        }

        fn emit_waiting(&self, stream_id: &str, message: &str) {
            self.0.lock().unwrap().push((
                "chat-waiting".to_string(),
                serde_json::json!({ "stream_id": stream_id, "message": message }),
            ));
        }

        fn emit_server_busy(&self, provider: &str, kind: &'static str) {
            self.0.lock().unwrap().push((
                "ai-server-busy".to_string(),
                serde_json::json!({ "provider": provider, "kind": kind }),
            ));
        }

        fn emit_indexing(&self, stream_id: &str, done: usize, total: usize) {
            self.0.lock().unwrap().push((
                "chat-indexing".to_string(),
                serde_json::json!({ "stream_id": stream_id, "done": done, "total": total }),
            ));
        }

        fn emit_retrieval_mode(&self, stream_id: &str, mode: &'static str, bm25_only: bool) {
            self.0.lock().unwrap().push((
                "chat-retrieval-mode".to_string(),
                serde_json::json!({ "stream_id": stream_id, "mode": mode, "bm25_only": bm25_only }),
            ));
        }

        fn emit_done(&self, stream_id: &str, usage: Option<&UsageInfo>, finish_reason: &str) {
            self.0.lock().unwrap().push((
                "chat-done".to_string(),
                serde_json::json!({
                    "stream_id": stream_id,
                    "usage": usage,
                    "finish_reason": finish_reason
                }),
            ));
        }

        fn emit_error(&self, stream_id: &str, message: &str) {
            self.0.lock().unwrap().push((
                "chat-error".to_string(),
                serde_json::json!({ "stream_id": stream_id, "message": message }),
            ));
        }
    }

    fn event_collector() -> (Arc<dyn ChatStreamSink>, CapturedEvents) {
        let log = Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink: Arc<dyn ChatStreamSink> = Arc::new(RecordingChatSink(Arc::clone(&log)));
        (sink, log)
    }

    #[tokio::test]
    async fn chat_stream_emits_single_chat_done_with_usage_and_actual_finish_reason() {
        let provider = Arc::new(ScriptedChatProvider::ok_stream(
            "ollama",
            vec![
                Ok(StreamChunk::Delta { text: "Hi ".into() }),
                Ok(StreamChunk::Delta {
                    text: "there".into(),
                }),
                Ok(StreamChunk::FinishReason {
                    reason: "length".into(),
                }),
                Ok(StreamChunk::Usage(UsageInfo {
                    prompt_tokens: 10,
                    completion_tokens: 4096,
                    total_tokens: 4106,
                    decode_tokens_per_second: None,
                })),
                Ok(StreamChunk::Done),
            ],
        ));
        let state = build_state_with_custom_provider(provider).await;
        let (sink, events) = event_collector();

        let sup = chat_stream_inner(
            &state,
            sink,
            vec![user_msg("Summarize")],
            None,
            None,
            Some(vec![ChatDocumentInput {
                name: "note.txt".into(),
                content: "BP 120/80".into(),
            }]),
            Some("s-1".into()),
            ChatStreamTimeouts::default(),
        )
        .await
        .expect("stream starts")
        .expect("supervisor spawned");
        sup.await.expect("supervisor finishes");

        {
            let captured = events.lock().unwrap();
            let done_events: Vec<_> = captured.iter().filter(|(e, _)| e == "chat-done").collect();
            assert_eq!(done_events.len(), 1, "must emit exactly ONE chat-done");
            assert_eq!(done_events[0].1["stream_id"], "s-1");
            assert_eq!(done_events[0].1["finish_reason"], "length");
            assert_eq!(done_events[0].1["usage"]["completion_tokens"], 4096);

            let mode_events: Vec<_> = captured
                .iter()
                .filter(|(e, _)| e == "chat-retrieval-mode")
                .collect();
            assert_eq!(mode_events.len(), 1);
            assert_eq!(mode_events[0].1["mode"], "stuffing");
            assert_eq!(mode_events[0].1["bm25_only"], false);
        }
        assert!(state.chat_stream_cancel.lock().unwrap().is_none());
    }

    #[tokio::test]
    async fn chat_stream_enforces_idle_timeout_and_emits_throttled_thinking_events() {
        let mut provider = ScriptedChatProvider::ok_stream(
            "ollama",
            vec![
                Ok(StreamChunk::ReasoningDelta { len: 42 }),
                Ok(StreamChunk::ReasoningDelta { len: 58 }),
                Ok(StreamChunk::Delta { text: "hi".into() }),
            ],
        );
        provider.stall_after_last = true;
        let state = build_state_with_custom_provider(Arc::new(provider)).await;
        let (sink, events) = event_collector();

        let sup = chat_stream_inner(
            &state,
            sink,
            vec![user_msg("Explain")],
            None,
            None,
            None,
            Some("s-stall".into()),
            ChatStreamTimeouts {
                first_chunk: Duration::from_secs(5),
                idle: Duration::from_millis(80),
                thinking_throttle: Duration::from_secs(60),
                ..ChatStreamTimeouts::default()
            },
        )
        .await
        .expect("stream starts")
        .expect("supervisor spawned");
        sup.await.expect("supervisor finishes");

        {
            let captured = events.lock().unwrap();
            let thinking: Vec<_> = captured
                .iter()
                .filter(|(e, _)| e == "chat-thinking")
                .collect();
            assert_eq!(thinking.len(), 1);
            assert_eq!(thinking[0].1["stream_id"], "s-stall");
            assert_eq!(thinking[0].1["chars"], 42);

            let errors: Vec<_> = captured.iter().filter(|(e, _)| e == "chat-error").collect();
            assert_eq!(errors.len(), 1);
            assert!(
                errors[0].1["message"].as_str().unwrap().contains("stalled"),
                "got {:?}",
                errors[0]
            );
        }
        assert!(state.chat_stream_cancel.lock().unwrap().is_none());
    }

    #[tokio::test]
    async fn chat_stream_enforces_first_chunk_timeout_distinct_from_idle_timeout() {
        let mut provider = ScriptedChatProvider::ok_stream("ollama", vec![]);
        provider.stall_after_last = true;
        let state = build_state_with_custom_provider(Arc::new(provider)).await;
        let (sink, events) = event_collector();

        let sup = chat_stream_inner(
            &state,
            sink,
            vec![user_msg("Cold load")],
            None,
            None,
            None,
            Some("s-first".into()),
            ChatStreamTimeouts {
                first_chunk: Duration::from_millis(60),
                idle: Duration::from_secs(10),
                thinking_throttle: Duration::from_secs(60),
                ..ChatStreamTimeouts::default()
            },
        )
        .await
        .expect("stream starts")
        .expect("supervisor spawned");
        sup.await.expect("supervisor finishes");

        let captured = events.lock().unwrap();
        let errors: Vec<_> = captured.iter().filter(|(e, _)| e == "chat-error").collect();
        assert_eq!(errors.len(), 1);
        assert!(
            errors[0].1["message"]
                .as_str()
                .unwrap()
                .contains("did not start responding"),
            "got {:?}",
            errors[0]
        );
    }

    #[tokio::test]
    async fn chat_stream_errors_on_reasoning_exhaustion_and_context_window_and_unexpected_eof() {
        // 1. Reasoning-only stream hitting finish_reason="length" -> actionable reasoning error.
        let p_reason = Arc::new(ScriptedChatProvider::ok_stream(
            "ollama",
            vec![
                Ok(StreamChunk::ReasoningDelta { len: 4096 }),
                Ok(StreamChunk::FinishReason {
                    reason: "length".into(),
                }),
                Ok(StreamChunk::Done),
            ],
        ));
        let state = build_state_with_custom_provider(p_reason).await;
        let (sink, events) = event_collector();
        let sup = chat_stream_inner(
            &state,
            sink,
            vec![user_msg("Hard question")],
            None,
            None,
            None,
            Some("s-reason-len".into()),
            ChatStreamTimeouts::default(),
        )
        .await
        .unwrap()
        .unwrap();
        sup.await.unwrap();
        {
            let captured = events.lock().unwrap();
            assert!(captured.iter().all(|(e, _)| e != "chat-done"));
            let errs: Vec<_> = captured.iter().filter(|(e, _)| e == "chat-error").collect();
            assert_eq!(errs.len(), 1);
            assert!(
                errs[0].1["message"].as_str().unwrap().contains("reasoning"),
                "got {:?}",
                errs[0]
            );
        }

        // 2. Empty content + no reasoning + finish_reason="length" -> context window error.
        let p_ctx = Arc::new(ScriptedChatProvider::ok_stream(
            "ollama",
            vec![
                Ok(StreamChunk::FinishReason {
                    reason: "length".into(),
                }),
                Ok(StreamChunk::Done),
            ],
        ));
        let state_ctx = build_state_with_custom_provider(p_ctx).await;
        let (sink_ctx, events_ctx) = event_collector();
        let sup_ctx = chat_stream_inner(
            &state_ctx,
            sink_ctx,
            vec![user_msg("Huge prompt")],
            None,
            None,
            None,
            Some("s-ctx-len".into()),
            ChatStreamTimeouts::default(),
        )
        .await
        .unwrap()
        .unwrap();
        sup_ctx.await.unwrap();
        {
            let captured = events_ctx.lock().unwrap();
            let errs: Vec<_> = captured.iter().filter(|(e, _)| e == "chat-error").collect();
            assert_eq!(errs.len(), 1);
            assert!(
                errs[0].1["message"]
                    .as_str()
                    .unwrap()
                    .contains("context window exceeded"),
                "got {:?}",
                errs[0]
            );
        }

        // 3. Abrupt EOF without Done or FinishReason -> chat-error (never false chat-done).
        let p_eof = Arc::new(ScriptedChatProvider::ok_stream(
            "ollama",
            vec![Ok(StreamChunk::Delta {
                text: "truncated half".into(),
            })],
        ));
        let state_eof = build_state_with_custom_provider(p_eof).await;
        let (sink_eof, events_eof) = event_collector();
        let sup_eof = chat_stream_inner(
            &state_eof,
            sink_eof,
            vec![user_msg("Stream cut off")],
            None,
            None,
            None,
            Some("s-eof".into()),
            ChatStreamTimeouts::default(),
        )
        .await
        .unwrap()
        .unwrap();
        sup_eof.await.unwrap();
        {
            let captured = events_eof.lock().unwrap();
            assert!(
                captured.iter().all(|(e, _)| e != "chat-done"),
                "abrupt EOF must not emit chat-done"
            );
            let errs: Vec<_> = captured.iter().filter(|(e, _)| e == "chat-error").collect();
            assert_eq!(errs.len(), 1);
            assert!(
                errs[0].1["message"]
                    .as_str()
                    .unwrap()
                    .contains("ended unexpectedly"),
                "got {:?}",
                errs[0]
            );
        }
    }

    #[tokio::test]
    async fn chat_stream_prespawn_cancel_and_worker_panic_keep_slot_and_phi_safe() {
        // 1. Pre-spawn cancellation while `complete_stream` is pending.
        let mut hanging = ScriptedChatProvider::ok_stream("ollama", vec![]);
        hanging.hang_on_stream_start = true;
        let state = Arc::new(build_state_with_custom_provider(Arc::new(hanging)).await);
        let (sink, events) = event_collector();

        let state_bg = Arc::clone(&state);
        let task = tokio::spawn(async move {
            chat_stream_inner(
                &state_bg,
                sink,
                vec![user_msg("cancel during start")],
                None,
                None,
                None,
                Some("s-prespawn-cancel".into()),
                ChatStreamTimeouts::default(),
            )
            .await
        });

        for _ in 0..50 {
            if state.chat_stream_cancel.lock().unwrap().is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(chat_cancel_stream_inner(&state, Some("s-prespawn-cancel")).unwrap());
        let handle = task.await.unwrap().expect("ok none");
        assert!(handle.is_none());
        assert!(state.chat_stream_cancel.lock().unwrap().is_none());
        {
            let captured = events.lock().unwrap();
            assert_eq!(captured.len(), 1);
            assert_eq!(captured[0].0, "chat-done");
            assert_eq!(captured[0].1["finish_reason"], "cancelled");
        }

        // 2. Worker panic -> supervisor emits PHI-safe chat-error & clears slot.
        let mut panicking = ScriptedChatProvider::ok_stream("ollama", vec![]);
        panicking.panic_in_stream = true;
        let state_p = build_state_with_custom_provider(Arc::new(panicking)).await;
        let (sink_p, events_p) = event_collector();
        let sup_p = chat_stream_inner(
            &state_p,
            sink_p,
            vec![user_msg("trigger panic")],
            None,
            None,
            None,
            Some("s-panic".into()),
            ChatStreamTimeouts::default(),
        )
        .await
        .unwrap()
        .unwrap();
        sup_p.await.unwrap();
        assert!(state_p.chat_stream_cancel.lock().unwrap().is_none());
        let captured = events_p.lock().unwrap();
        let errs: Vec<_> = captured.iter().filter(|(e, _)| e == "chat-error").collect();
        assert_eq!(errs.len(), 1);
        let msg = errs[0].1["message"].as_str().unwrap();
        assert!(msg.contains("unexpected internal error"), "{msg}");
        assert!(!msg.contains("Jane Doe"), "panic PHI leaked: {msg}");
    }

    #[tokio::test]
    async fn chat_stream_preserves_slot_hygiene_on_prespawn_error_and_oversized_docs() {
        let mut failing = ScriptedChatProvider::ok_stream("ollama", vec![]);
        failing.start_error = Some("HTTP 404 model not found".into());
        let state = build_state_with_custom_provider(Arc::new(failing)).await;
        let (sink, _) = event_collector();

        let err = chat_stream_inner(
            &state,
            Arc::clone(&sink),
            vec![user_msg("hi")],
            None,
            None,
            None,
            Some("s-fail".into()),
            ChatStreamTimeouts::default(),
        )
        .await
        .expect_err("must propagate start error");
        assert!(err.to_string().contains("404"), "{err}");
        assert!(
            state.chat_stream_cancel.lock().unwrap().is_none(),
            "RAII guard must clear chat_stream_cancel synchronously on pre-spawn error"
        );

        // Oversized docs rejected BEFORE superseding an active stream.
        let existing_token = CancellationToken::new();
        *state.chat_stream_cancel.lock().unwrap() =
            Some((99, "live-stream".into(), existing_token.clone()));
        let huge = "x".repeat(chat_docs::MAX_RETRIEVAL_CHAR_LIMIT + 1);
        let err2 = chat_stream_inner(
            &state,
            sink,
            vec![user_msg("hi")],
            None,
            None,
            Some(vec![ChatDocumentInput {
                name: "huge.txt".into(),
                content: huge,
            }]),
            Some("s-huge".into()),
            ChatStreamTimeouts::default(),
        )
        .await
        .expect_err("oversized docs must fail");
        assert!(err2.to_string().contains("too large"), "{err2}");
        assert!(
            !existing_token.is_cancelled(),
            "oversized validation must not cancel an active stream"
        );
    }

    #[tokio::test]
    async fn chat_cancel_stream_matches_stream_id_and_duplicate_id_cannot_clear_superseder() {
        let mut stalling = ScriptedChatProvider::ok_stream("ollama", vec![]);
        stalling.stall_after_last = true;
        let state = build_state_with_custom_provider(Arc::new(stalling)).await;
        let (sink1, events1) = event_collector();

        let sup1 = chat_stream_inner(
            &state,
            sink1,
            vec![user_msg("first")],
            None,
            None,
            None,
            Some("dup-id".into()),
            ChatStreamTimeouts::default(),
        )
        .await
        .expect("stream 1")
        .expect("sup 1");

        // Mismatched stream_id must NOT cancel active stream.
        assert!(!chat_cancel_stream_inner(&state, Some("other-id")).unwrap());
        assert!(state.chat_stream_cancel.lock().unwrap().is_some());

        // Supersede with the SAME caller stream_id ("dup-id").
        let (sink2, _) = event_collector();
        let sup2 = chat_stream_inner(
            &state,
            sink2,
            vec![user_msg("second")],
            None,
            None,
            None,
            Some("dup-id".into()),
            ChatStreamTimeouts::default(),
        )
        .await
        .expect("stream 2")
        .expect("sup 2");

        // Wait for stream 1 to finish cancelling; stream 2's slot MUST remain.
        sup1.await.expect("sup 1 exits");
        assert!(
            events1
                .lock()
                .unwrap()
                .iter()
                .any(|(e, p)| e == "chat-done" && p["finish_reason"] == "cancelled")
        );
        assert!(
            state.chat_stream_cancel.lock().unwrap().is_some(),
            "stream 1 must not clear stream 2's slot despite identical caller stream_id"
        );

        // Matching cancel stops stream 2 cleanly.
        assert!(chat_cancel_stream_inner(&state, Some("dup-id")).unwrap());
        sup2.await.expect("sup 2 exits");
        assert!(state.chat_stream_cancel.lock().unwrap().is_none());
    }

    #[tokio::test]
    async fn chat_stream_emits_chat_indexing_progress_and_non_retrieval_bumps_clear_epoch() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let emb_server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/embeddings"))
            .respond_with(|req: &wiremock::Request| {
                let body: serde_json::Value = serde_json::from_slice(&req.body).unwrap();
                let n = body["input"].as_array().map_or(1, Vec::len);
                let data: Vec<_> = (0..n)
                    .map(|idx| serde_json::json!({ "index": idx, "embedding": [1.0, 0.0] }))
                    .collect();
                ResponseTemplate::new(200).set_body_json(serde_json::json!({ "data": data }))
            })
            .mount(&emb_server)
            .await;

        let provider = Arc::new(ScriptedChatProvider::ok_stream(
            "ollama",
            vec![
                Ok(StreamChunk::Delta {
                    text: "TSH is 6.8".into(),
                }),
                Ok(StreamChunk::Done),
            ],
        ));
        let mut config = AppConfig::default();
        config.ai_provider = "ollama".to_string();
        config.ollama_host = emb_server.address().ip().to_string();
        config.ollama_port = emb_server.address().port();
        config.ai_model = "test-model".to_string();
        let (state, _tmp) =
            crate::commands::generation::test_helpers::build_test_state_with_provider(
                config,
                "",
                Arc::clone(&provider) as _,
            )
            .await;

        let filler = "routine follow-up clinical progress note ".repeat(2_500);
        let chart_text =
            format!("{filler}\nEndocrine labs: TSH 6.8 mIU/L, levothyroxine 75 mcg daily.");
        assert!(chart_text.len() > chat_docs::STUFFING_CHAR_LIMIT);

        let (sink, events) = event_collector();
        let sup = chat_stream_inner(
            &state,
            sink,
            vec![user_msg("What is the patient's TSH?")],
            None,
            None,
            Some(vec![ChatDocumentInput {
                name: "chart.pdf".into(),
                content: chart_text,
            }]),
            Some("s-rag-1".into()),
            ChatStreamTimeouts::default(),
        )
        .await
        .expect("retrieval stream starts")
        .expect("supervisor spawned");
        sup.await.expect("supervisor finishes");

        {
            let captured = events.lock().unwrap();
            let indexing: Vec<_> = captured
                .iter()
                .filter(|(e, _)| e == "chat-indexing")
                .collect();
            assert!(
                indexing.len() >= 2,
                "expected start and completion chat-indexing events, got {indexing:?}"
            );
            assert_eq!(indexing[0].1["stream_id"], "s-rag-1");
            assert_eq!(indexing[0].1["done"], 0);
            let total = indexing[0].1["total"]
                .as_u64()
                .expect("numeric total chunks");
            assert!(total >= 2, "oversized chart must span multiple chunks");
            let last_idx = indexing.last().unwrap();
            assert_eq!(last_idx.1["stream_id"], "s-rag-1");
            assert_eq!(last_idx.1["done"], total);
            assert_eq!(last_idx.1["total"], total);

            let mode_events: Vec<_> = captured
                .iter()
                .filter(|(e, _)| e == "chat-retrieval-mode")
                .collect();
            assert_eq!(mode_events.len(), 1);
            assert_eq!(mode_events[0].1["stream_id"], "s-rag-1");
            assert_eq!(mode_events[0].1["mode"], "retrieval");
            assert_eq!(mode_events[0].1["bm25_only"], false);
        }

        let epoch_after_retrieval = {
            let guard = state.chat_doc_index.lock().await;
            let entry = guard.as_ref().expect("index cached after retrieval");
            assert!(!entry.is_empty());
            entry.epoch()
        };
        assert_eq!(epoch_after_retrieval, 0);

        let (sink2, _events2) = event_collector();
        let sup2 = chat_stream_inner(
            &state,
            sink2,
            vec![user_msg("Plain question without docs")],
            None,
            None,
            None,
            Some("s-plain-2".into()),
            ChatStreamTimeouts::default(),
        )
        .await
        .expect("plain stream starts")
        .expect("supervisor spawned");
        sup2.await.expect("supervisor finishes");

        let epoch_after_non_retrieval = {
            let guard = state.chat_doc_index.lock().await;
            let entry = guard
                .as_ref()
                .expect("cleared epoch tombstone must be retained");
            assert!(entry.is_empty(), "non-retrieval turn must drop cached PHI");
            entry.epoch()
        };
        assert_eq!(
            epoch_after_non_retrieval,
            epoch_after_retrieval + 1,
            "non-retrieval turn must bump monotonic clear epoch"
        );

        let active_token = CancellationToken::new();
        *state.chat_stream_cancel.lock().unwrap() =
            Some((7, "s-active-3".into(), active_token.clone()));
        chat_docs::chat_clear_documents_inner(&state).await;
        assert!(
            active_token.is_cancelled(),
            "chat_clear_documents must cancel active 3-tuple stream token"
        );
        {
            let guard = state.chat_doc_index.lock().await;
            let entry = guard.as_ref().expect("tombstone present");
            assert!(entry.is_empty());
            assert_eq!(entry.epoch(), epoch_after_non_retrieval + 1);
        }
    }

    #[tokio::test]
    async fn chat_stream_emits_chat_reset_on_reset_content_and_clears_prior_deltas() {
        // 1. Pre-`</think>` reasoning tokens -> ResetContent -> final answer tokens.
        let provider = Arc::new(ScriptedChatProvider::ok_stream(
            "ollama",
            vec![
                Ok(StreamChunk::Delta {
                    text: "Internal reasoning step 1.".into(),
                }),
                Ok(StreamChunk::ResetContent),
                Ok(StreamChunk::Delta {
                    text: "Final clinical answer.".into(),
                }),
                Ok(StreamChunk::Done),
            ],
        ));
        let state = build_state_with_custom_provider(provider).await;
        let (sink, events) = event_collector();

        let sup = chat_stream_inner(
            &state,
            sink,
            vec![user_msg("Summarize")],
            None,
            None,
            None,
            Some("s-reset".into()),
            ChatStreamTimeouts::default(),
        )
        .await
        .expect("stream starts")
        .expect("supervisor spawned");
        sup.await.expect("supervisor finishes");

        {
            let captured = events.lock().unwrap();
            let names: Vec<&str> = captured.iter().map(|(e, _)| e.as_str()).collect();
            assert_eq!(
                names,
                vec!["chat-token", "chat-reset", "chat-token", "chat-done"],
                "ResetContent must emit chat-reset between leaked reasoning and final answer"
            );
            assert_eq!(captured[0].1["content"], "Internal reasoning step 1.");
            assert_eq!(captured[1].1["stream_id"], "s-reset");
            assert_eq!(captured[2].1["content"], "Final clinical answer.");
            assert_eq!(captured[3].1["finish_reason"], "stop");
        }

        // 2. If ResetContent is followed by finish_reason="length" with NO subsequent
        // non-whitespace answer deltas, `saw_non_whitespace_delta = false` must still
        // surface the exhaustion error instead of emitting a bogus chat-done.
        let p_empty_after_reset = Arc::new(ScriptedChatProvider::ok_stream(
            "ollama",
            vec![
                Ok(StreamChunk::ReasoningDelta { len: 100 }),
                Ok(StreamChunk::Delta {
                    text: "Leaked reasoning".into(),
                }),
                Ok(StreamChunk::ResetContent),
                Ok(StreamChunk::FinishReason {
                    reason: "length".into(),
                }),
                Ok(StreamChunk::Done),
            ],
        ));
        let state2 = build_state_with_custom_provider(p_empty_after_reset).await;
        let (sink2, events2) = event_collector();
        let sup2 = chat_stream_inner(
            &state2,
            sink2,
            vec![user_msg("Hard question")],
            None,
            None,
            None,
            Some("s-reset-len".into()),
            ChatStreamTimeouts::default(),
        )
        .await
        .expect("stream starts")
        .expect("supervisor spawned");
        sup2.await.expect("supervisor finishes");

        let captured2 = events2.lock().unwrap();
        assert!(
            captured2
                .iter()
                .any(|(e, p)| e == "chat-reset" && p["stream_id"] == "s-reset-len"),
            "must emit chat-reset before exhaustion error"
        );
        assert!(
            captured2.iter().all(|(e, _)| e != "chat-done"),
            "must not emit chat-done when no post-reset answer tokens arrived"
        );
        assert!(
            captured2.iter().any(|(e, p)| {
                e == "chat-error" && p["message"].as_str().unwrap_or("").contains("reasoning")
            }),
            "must emit reasoning exhaustion error, got {captured2:?}"
        );
    }

    #[tokio::test]
    async fn chat_stream_enforces_shared_header_plus_first_chunk_budget_and_allows_continued_streaming()
     {
        use async_trait::async_trait;
        use futures_util::Stream;
        use medical_core::traits::AiProvider;
        use medical_core::types::{CompletionResponse, ModelInfo, ToolCompletionResponse, ToolDef};

        struct StagedChatProvider {
            header_delay: Duration,
            first_chunk_delay: Duration,
            second_chunk_delay: Duration,
        }

        #[async_trait]
        impl AiProvider for StagedChatProvider {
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
                tokio::time::sleep(self.header_delay).await;
                let d1 = self.first_chunk_delay;
                let d2 = self.second_chunk_delay;
                let stream = async_stream::stream! {
                    tokio::time::sleep(d1).await;
                    yield Ok(StreamChunk::Delta { text: "hello ".into() });
                    tokio::time::sleep(d2).await;
                    yield Ok(StreamChunk::Delta { text: "world".into() });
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

        let timeouts = ChatStreamTimeouts {
            first_chunk: Duration::from_millis(200),
            idle: Duration::from_millis(400),
            thinking_throttle: Duration::from_secs(2),
            ..ChatStreamTimeouts::default()
        };

        // 1. Header (120ms) + first chunk (120ms) = 240ms > 200ms shared budget -> chat-error.
        let p_exceed = Arc::new(StagedChatProvider {
            header_delay: Duration::from_millis(120),
            first_chunk_delay: Duration::from_millis(120),
            second_chunk_delay: Duration::from_millis(10),
        });
        let state1 = build_state_with_custom_provider(p_exceed).await;
        let (sink1, events1) = event_collector();
        let sup1 = chat_stream_inner(
            &state1,
            sink1,
            vec![user_msg("Hello")],
            None,
            None,
            None,
            Some("s-shared-fail".into()),
            timeouts,
        )
        .await
        .expect("stream starts within header phase")
        .expect("supervisor spawned");
        sup1.await.expect("supervisor finishes");
        {
            let captured1 = events1.lock().unwrap();
            assert!(
                captured1.iter().any(|(e, p)| {
                    e == "chat-error"
                        && p["message"]
                            .as_str()
                            .unwrap_or("")
                            .contains("did not start responding")
                }),
                "combined header + first-chunk delay must fail: {captured1:?}"
            );
        }

        // 2. Header (60ms) + first chunk (60ms) = 120ms < 200ms, followed by 160ms
        // active delta (total 280ms > 200ms first-chunk budget) -> succeeds cleanly.
        let p_ok = Arc::new(StagedChatProvider {
            header_delay: Duration::from_millis(60),
            first_chunk_delay: Duration::from_millis(60),
            second_chunk_delay: Duration::from_millis(160),
        });
        let state2 = build_state_with_custom_provider(p_ok).await;
        let (sink2, events2) = event_collector();
        let sup2 = chat_stream_inner(
            &state2,
            sink2,
            vec![user_msg("Hello")],
            None,
            None,
            None,
            Some("s-shared-ok".into()),
            timeouts,
        )
        .await
        .expect("stream starts")
        .expect("supervisor spawned");
        sup2.await.expect("supervisor finishes");
        let captured2 = events2.lock().unwrap();
        assert!(
            captured2.iter().any(|(e, _)| e == "chat-done"),
            "active streaming past first-chunk budget must complete: {captured2:?}"
        );
        let tokens: String = captured2
            .iter()
            .filter(|(e, _)| e == "chat-token")
            .filter_map(|(_, p)| p["content"].as_str())
            .collect();
        assert_eq!(tokens, "hello world");
    }

    #[tokio::test]
    async fn chat_stream_emits_waiting_and_busy_events_during_503_and_slow_start() {
        use medical_ai_providers::http_client::RetryConfig;
        use medical_ai_providers::ollama::OllamaProvider;
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(503).insert_header("retry-after", "0"))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        let sse = "data: {\"choices\":[{\"delta\":{\"content\":\"ready\"}}]}\n\ndata: [DONE]\n\n";
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_delay(Duration::from_millis(80))
                    .insert_header("content-type", "text/event-stream")
                    .set_body_string(sse),
            )
            .mount(&server)
            .await;

        let policy = RetryConfig {
            max_retries: 2,
            initial_delay: Duration::from_millis(15),
            backoff_factor: 2.0,
            max_delay: Duration::from_millis(40),
            busy_max_wait: Duration::from_secs(2),
            busy_initial_delay: Duration::from_millis(15),
            busy_max_delay: Duration::from_millis(40),
            busy_retry_after_cap: Duration::from_millis(40),
        };
        let provider = Arc::new(
            OllamaProvider::new(Some(&server.uri()), false, None, policy).expect("ollama"),
        );
        let state = build_state_with_custom_provider(provider).await;
        let (sink, events) = event_collector();
        let timeouts = ChatStreamTimeouts {
            first_chunk: Duration::from_secs(3),
            idle: Duration::from_secs(3),
            thinking_throttle: Duration::from_secs(2),
            slow_start_initial: Duration::from_millis(30),
            slow_start_interval: Duration::from_millis(30),
        };

        let sup = chat_stream_inner(
            &state,
            sink,
            vec![user_msg(
                "Patient prompt should never appear in busy payload",
            )],
            None,
            None,
            None,
            Some("s-busy".into()),
            timeouts,
        )
        .await
        .expect("stream starts")
        .expect("supervisor spawned");
        sup.await.expect("supervisor finishes");

        let captured = events.lock().unwrap();
        assert!(
            captured.iter().any(|(e, p)| {
                e == "chat-waiting"
                    && p["stream_id"] == "s-busy"
                    && p["message"].as_str().unwrap_or("").contains("retrying")
            }),
            "must emit chat-waiting on 503 retry: {captured:?}"
        );
        assert!(
            captured.iter().any(|(e, p)| {
                e == "ai-server-busy" && p["provider"] == "ollama" && p["kind"] == "busy_retry"
            }),
            "must emit ai-server-busy busy_retry: {captured:?}"
        );
        assert!(
            captured.iter().any(|(e, p)| {
                e == "ai-server-busy" && p["provider"] == "ollama" && p["kind"] == "slow_start"
            }),
            "must emit ai-server-busy slow_start: {captured:?}"
        );
        // PHI check: no busy/waiting event may carry prompt text.
        for (ev, payload) in captured.iter() {
            if ev == "chat-waiting" || ev == "ai-server-busy" {
                let s = payload.to_string();
                assert!(!s.contains("Patient prompt"), "PHI leaked into {ev}: {s}");
            }
        }
    }
}
