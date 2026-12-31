//! Shared streaming driver for the generation commands: consumes the
//! provider's SSE stream, assembles the completion, enforces an idle
//! timeout, and reports throttled estimated-token progress via a callback.

use std::sync::Arc;

use medical_ai_providers::http_client::{WaitEvent, with_wait_observer};
use medical_ai_providers::strip_leading_think_block;
use medical_core::error::{AppError, AppResult};
use medical_core::traits::AiProvider;
use medical_core::types::{CompletionRequest, CompletionResponse, StreamChunk, UsageInfo};
use tauri::Emitter;
use tokio_util::sync::CancellationToken;

/// Event name emitted whenever a local AI server exhibits busy contention
/// (`429`/`503` retry, slow start, or header/first-chunk timeout).
/// Carries ONLY static `provider` id + static `kind` — never PHI.
pub(crate) const AI_SERVER_BUSY_EVENT: &str = "ai-server-busy";

/// PHI-safe payload for [`AI_SERVER_BUSY_EVENT`].
#[derive(Debug, Clone, serde::Serialize)]
pub(crate) struct AiServerBusyPayload<'a> {
    pub provider: &'a str,
    pub kind: &'static str,
}

/// Emit a PHI-safe `"ai-server-busy"` event to the frontend.
pub(crate) fn emit_ai_server_busy(
    app: Option<&tauri::AppHandle>,
    provider: &str,
    kind: &'static str,
) {
    if let Some(app) = app {
        let _ = app.emit(AI_SERVER_BUSY_EVENT, AiServerBusyPayload { provider, kind });
    }
}

/// Delay before emitting the first `"waiting"` heartbeat when headers or the
/// first chunk have not arrived yet.
const SLOW_START_INITIAL: std::time::Duration = std::time::Duration::from_secs(5);
/// Interval between subsequent `"waiting"` heartbeats until the first chunk arrives.
const SLOW_START_INTERVAL: std::time::Duration = std::time::Duration::from_secs(15);

/// No data from the model for this long once streaming has started → stalled.
/// Reasoning deltas (`delta.reasoning_content`, `delta.reasoning`, and
/// stripped inlined `<think>…</think>` bytes) all reset this timer; the
/// request itself is capped at 1h by the provider layer (`STREAM_TOTAL_TIMEOUT`
/// in ai-providers methods.rs).
pub(super) const STREAM_IDLE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);
/// Budget to receive the FIRST chunk from the model (cold model load,
/// queued local inference requests, and prompt prefill on long clinical
/// transcripts). Servers that flush HTTP 200 SSE headers immediately (oMLX,
/// LM Studio, llama.cpp) emit no data until prefill finishes, which can
/// legitimately exceed the mid-stream idle timeout.
pub(super) const STREAM_FIRST_CHUNK_TIMEOUT: std::time::Duration =
    std::time::Duration::from_secs(600);
/// Minimum spacing between on_progress callbacks.
const PROGRESS_THROTTLE: std::time::Duration = std::time::Duration::from_millis(500);
/// Rough bytes-per-token for the live progress estimate. Counting stream
/// events instead (one tick per SSE chunk) breaks on servers that batch
/// several tokens into one event — oMLX packs ~8, understating the live
/// count and rate by that factor versus its own dashboard. The estimate is
/// approximate by construction; when the server's terminal usage event
/// arrives, it replaces the estimate with exact counts.
const ESTIMATED_BYTES_PER_TOKEN: f64 = 4.0;

/// Progress snapshot emitted by [`stream_to_completion_cancellable`].
/// Counts and durations only — never content (AGENTS.md PHI rule).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct CancellableStreamProgress {
    /// `"waiting"`, `"thinking"`, or `"streaming"`.
    pub phase: &'static str,
    /// Estimated (or exact, once usage arrives) content/output tokens generated.
    pub tokens_generated: u64,
    /// Estimated thinking/reasoning tokens observed so far.
    pub thinking_tokens: u64,
    /// Milliseconds elapsed since the stream started.
    pub elapsed_ms: u64,
    /// Present only when `phase == "waiting"` during a `429`/`503` retry attempt.
    pub wait_attempt: Option<u32>,
}

/// Drive a streamed completion with explicit cancellation support, enforcing
/// the 600s first-chunk / 120s mid-stream idle timeouts. `on_progress` is
/// invoked on phase transitions and at most every 500ms with count-only stats.
#[cfg(test)]
pub(super) async fn stream_to_completion_cancellable(
    provider: &Arc<dyn AiProvider>,
    cancel: &CancellationToken,
    mut on_progress: impl FnMut(CancellableStreamProgress),
    request: CompletionRequest,
) -> AppResult<(CompletionResponse, CancellableStreamProgress)> {
    stream_with_timeouts_and_cancel_and_busy(
        provider,
        cancel,
        &mut on_progress,
        &mut |_| {},
        request,
        STREAM_FIRST_CHUNK_TIMEOUT,
        STREAM_IDLE_TIMEOUT,
        SLOW_START_INITIAL,
        SLOW_START_INTERVAL,
    )
    .await
}

/// Like [`stream_to_completion_cancellable`], also invoking `on_busy(kind)`
/// (`"busy_retry"`, `"slow_start"`, `"header_timeout"`) so callers can emit
/// PHI-safe `"ai-server-busy"` events.
pub(super) async fn stream_to_completion_cancellable_with_busy(
    provider: &Arc<dyn AiProvider>,
    cancel: &CancellationToken,
    mut on_progress: impl FnMut(CancellableStreamProgress),
    mut on_busy: impl FnMut(&'static str),
    request: CompletionRequest,
) -> AppResult<(CompletionResponse, CancellableStreamProgress)> {
    stream_with_timeouts_and_cancel_and_busy(
        provider,
        cancel,
        &mut on_progress,
        &mut on_busy,
        request,
        STREAM_FIRST_CHUNK_TIMEOUT,
        STREAM_IDLE_TIMEOUT,
        SLOW_START_INITIAL,
        SLOW_START_INTERVAL,
    )
    .await
}

/// Testable cancellable streaming core with injectable first-chunk and
/// mid-stream idle budgets.
#[cfg(test)]
pub(super) async fn stream_with_timeouts_and_cancel(
    provider: &Arc<dyn AiProvider>,
    cancel: &CancellationToken,
    on_progress: &mut impl FnMut(CancellableStreamProgress),
    request: CompletionRequest,
    first_chunk_timeout: std::time::Duration,
    idle: std::time::Duration,
) -> AppResult<(CompletionResponse, CancellableStreamProgress)> {
    stream_with_timeouts_and_cancel_and_busy(
        provider,
        cancel,
        on_progress,
        &mut |_| {},
        request,
        first_chunk_timeout,
        idle,
        SLOW_START_INITIAL,
        SLOW_START_INTERVAL,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn stream_with_timeouts_and_cancel_and_busy(
    provider: &Arc<dyn AiProvider>,
    cancel: &CancellationToken,
    on_progress: &mut impl FnMut(CancellableStreamProgress),
    on_busy: &mut impl FnMut(&'static str),
    mut request: CompletionRequest,
    first_chunk_timeout: std::time::Duration,
    idle: std::time::Duration,
    slow_start_initial: std::time::Duration,
    slow_start_interval: std::time::Duration,
) -> AppResult<(CompletionResponse, CancellableStreamProgress)> {
    use futures_util::StreamExt;

    if cancel.is_cancelled() {
        return Err(AppError::Cancelled);
    }

    let model = request.model.clone();
    let started_at = std::time::Instant::now();
    let first_chunk_deadline = started_at + first_chunk_timeout;
    let first_chunk_deadline_tokio = tokio::time::Instant::now() + first_chunk_timeout;
    if request.timeout.is_none() {
        request.timeout = Some(first_chunk_timeout);
    }

    let (wait_tx, mut wait_rx) = tokio::sync::mpsc::unbounded_channel::<WaitEvent>();
    let observer = Arc::new(move |ev: WaitEvent| {
        let _ = wait_tx.send(ev);
    });
    let mut open_fut = Box::pin(with_wait_observer(
        observer,
        provider.complete_stream(request),
    ));
    let mut slow_timer = Box::pin(tokio::time::sleep(slow_start_initial));
    let mut saw_busy_retry = false;

    let mut stream = loop {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(AppError::Cancelled),
            res = &mut open_fut => match res {
                Ok(s) => break s,
                Err(e) => {
                    if e.to_string().contains("timed out") {
                        on_busy("header_timeout");
                    }
                    return Err(e);
                }
            },
            Some(ev) = wait_rx.recv() => {
                let WaitEvent::BusyRetry { attempt, .. } = ev;
                saw_busy_retry = true;
                on_busy("busy_retry");
                on_progress(CancellableStreamProgress {
                    phase: "waiting",
                    tokens_generated: 0,
                    thinking_tokens: 0,
                    elapsed_ms: started_at.elapsed().as_millis() as u64,
                    wait_attempt: Some(attempt),
                });
                slow_timer.as_mut().reset(tokio::time::Instant::now() + slow_start_interval);
            }
            _ = &mut slow_timer => {
                on_busy("slow_start");
                on_progress(CancellableStreamProgress {
                    phase: "waiting",
                    tokens_generated: 0,
                    thinking_tokens: 0,
                    elapsed_ms: started_at.elapsed().as_millis() as u64,
                    wait_attempt: None,
                });
                slow_timer.as_mut().reset(tokio::time::Instant::now() + slow_start_interval);
            }
            _ = tokio::time::sleep_until(first_chunk_deadline_tokio) => {
                on_busy("header_timeout");
                return Err(AppError::ai_provider(format!(
                    "model did not start responding within {}s (still loading or processing prompt)",
                    first_chunk_timeout.as_secs()
                )));
            }
        }
    };
    let _ = saw_busy_retry;

    let mut content = String::new();
    let mut usage = UsageInfo::default();
    let mut finish_reason: Option<String> = None;
    let mut est_content_tokens: f64 = 0.0;
    let mut est_thinking_tokens: f64 = 0.0;
    let mut exact_tokens: Option<u64> = None;
    let mut first_chunk_at: Option<std::time::Instant> = None;
    let mut last_emit: Option<std::time::Instant> = None;
    let mut current_phase: &'static str = "streaming";
    let mut last_emitted_phase: Option<&'static str> = None;

    loop {
        if cancel.is_cancelled() {
            return Err(AppError::Cancelled);
        }
        let waiting_for_first = first_chunk_at.is_none();
        let chunk = if waiting_for_first {
            let remaining =
                first_chunk_deadline.saturating_duration_since(std::time::Instant::now());
            if remaining.is_zero() {
                on_busy("header_timeout");
                return Err(AppError::ai_provider(format!(
                    "model did not start responding within {}s (still loading or processing prompt)",
                    first_chunk_timeout.as_secs()
                )));
            }
            tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err(AppError::Cancelled),
                next = stream.next() => match next {
                    None => break,
                    Some(result) => result?,
                },
                _ = &mut slow_timer => {
                    on_busy("slow_start");
                    on_progress(CancellableStreamProgress {
                        phase: "waiting",
                        tokens_generated: 0,
                        thinking_tokens: 0,
                        elapsed_ms: started_at.elapsed().as_millis() as u64,
                        wait_attempt: None,
                    });
                    slow_timer.as_mut().reset(tokio::time::Instant::now() + slow_start_interval);
                    continue;
                }
                _ = tokio::time::sleep_until(first_chunk_deadline_tokio) => {
                    on_busy("header_timeout");
                    return Err(AppError::ai_provider(format!(
                        "model did not start responding within {}s (still loading or processing prompt)",
                        first_chunk_timeout.as_secs()
                    )));
                }
            }
        } else {
            tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err(AppError::Cancelled),
                next = tokio::time::timeout(idle, stream.next()) => match next {
                    Err(_) => {
                        return Err(AppError::ai_provider(format!(
                            "generation stalled — no data from the model for {}s",
                            idle.as_secs()
                        )));
                    }
                    Ok(None) => break,
                    Ok(Some(result)) => result?,
                },
            }
        };

        let now = std::time::Instant::now();
        if first_chunk_at.is_none() {
            first_chunk_at = Some(now);
        }
        match chunk {
            StreamChunk::Delta { text } => {
                est_content_tokens += text.len() as f64 / ESTIMATED_BYTES_PER_TOKEN;
                content.push_str(&text);
                current_phase = "streaming";
            }
            StreamChunk::ReasoningDelta { len } => {
                // Length only by construction — reasoning text stays inside
                // the provider layer (AGENTS.md PHI rule).
                est_thinking_tokens += len as f64 / ESTIMATED_BYTES_PER_TOKEN;
                current_phase = "thinking";
            }
            StreamChunk::Usage(u) => {
                if u.completion_tokens > 0 {
                    exact_tokens = Some(u.completion_tokens as u64);
                }
                usage = u;
            }
            StreamChunk::FinishReason { reason } => {
                finish_reason = Some(reason);
            }
            StreamChunk::ResetContent => {
                // Preceding deltas were a prompt-injected reasoning block
                // closed by a stray `</think>` / `</thought>`; discard them so
                // only the final clinical answer is assembled.
                content.clear();
                est_content_tokens = 0.0;
            }
            StreamChunk::Done => break,
            StreamChunk::ToolCallDelta { .. } => {}
        }

        let phase_changed = last_emitted_phase != Some(current_phase);
        let due =
            phase_changed || last_emit.is_none_or(|t| now.duration_since(t) >= PROGRESS_THROTTLE);
        if due {
            let thinking_tokens = est_thinking_tokens.ceil() as u64;
            let tokens_generated = reported_tokens(est_content_tokens, exact_tokens);
            on_progress(CancellableStreamProgress {
                phase: current_phase,
                tokens_generated,
                thinking_tokens,
                elapsed_ms: now.duration_since(started_at).as_millis() as u64,
                wait_attempt: None,
            });
            last_emit = Some(now);
            last_emitted_phase = Some(current_phase);
        }
    }

    let final_progress = CancellableStreamProgress {
        phase: current_phase,
        tokens_generated: reported_tokens(est_content_tokens, exact_tokens),
        thinking_tokens: est_thinking_tokens.ceil() as u64,
        elapsed_ms: started_at.elapsed().as_millis() as u64,
        wait_attempt: None,
    };

    Ok((
        CompletionResponse {
            content: strip_leading_think_block(&content).to_string(),
            model,
            usage,
            tool_calls: vec![],
            finish_reason,
        },
        final_progress,
    ))
}

/// Token count for a progress report: the server-reported exact count once
/// the terminal usage has arrived, else the byte-based estimate rounded up.
fn reported_tokens(est: f64, exact: Option<u64>) -> u64 {
    exact.unwrap_or_else(|| est.ceil() as u64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::generation::test_helpers::ScriptedStreamProvider;
    use medical_core::types::{Message, MessageContent, Role};

    fn req() -> CompletionRequest {
        CompletionRequest {
            model: "llama3".into(),
            messages: vec![Message {
                role: Role::User,
                content: MessageContent::Text("hi".into()),
                tool_calls: vec![],
            }],
            temperature: None,
            max_tokens: None,
            system_prompt: None,
            reasoning_effort: None,
            timeout: None,
        }
    }

    fn provider(chunks: Vec<Result<StreamChunk, String>>, stall: bool) -> Arc<dyn AiProvider> {
        Arc::new(ScriptedStreamProvider {
            name: "scripted",
            chunks,
            stall_after_last: stall,
        })
    }

    #[tokio::test]
    async fn assembles_deltas_and_usage() {
        let p = provider(
            vec![
                Ok(StreamChunk::Delta {
                    text: "**S:** ".into(),
                }),
                Ok(StreamChunk::ReasoningDelta { len: 900 }),
                Ok(StreamChunk::Delta {
                    text: "headache".into(),
                }),
                Ok(StreamChunk::Usage(UsageInfo {
                    prompt_tokens: 10,
                    completion_tokens: 3,
                    total_tokens: 13,
                    decode_tokens_per_second: None,
                })),
                Ok(StreamChunk::Done),
            ],
            false,
        );
        let cancel = CancellationToken::new();
        let mut seen = Vec::new();
        let (resp, final_progress) =
            stream_to_completion_cancellable(&p, &cancel, |s| seen.push(s), req())
                .await
                .expect("stream completes");
        assert_eq!(resp.content, "**S:** headache");
        assert_eq!(resp.model, "llama3");
        assert_eq!(resp.usage.completion_tokens, 3);
        assert!(!seen.is_empty());
        assert!(final_progress.tokens_generated >= 3);
    }

    #[tokio::test]
    async fn idle_timeout_errors_when_stalled() {
        let p = provider(vec![Ok(StreamChunk::Delta { text: "x".into() })], true);
        let cancel = CancellationToken::new();
        let err = stream_with_timeouts_and_cancel(
            &p,
            &cancel,
            &mut |_| {},
            req(),
            std::time::Duration::from_secs(5),
            std::time::Duration::from_millis(100),
        )
        .await
        .expect_err("must stall");
        assert!(err.to_string().contains("stalled"));
    }

    #[tokio::test]
    async fn first_chunk_timeout_is_distinct_from_mid_stream_idle_timeout() {
        // Stall before the VERY FIRST chunk: must use `first_chunk_timeout`,
        // not `idle`, and report a clear startup/prefill timeout message.
        let p = provider(vec![], true);
        let cancel = CancellationToken::new();
        let err = stream_with_timeouts_and_cancel(
            &p,
            &cancel,
            &mut |_| {},
            req(),
            std::time::Duration::from_millis(80),
            std::time::Duration::from_secs(5),
        )
        .await
        .expect_err("must time out waiting for first chunk");
        assert!(
            err.to_string().contains("did not start responding"),
            "unexpected error: {err}"
        );
    }

    #[tokio::test]
    async fn slow_first_chunk_exceeding_idle_budget_still_succeeds() {
        use async_trait::async_trait;
        use futures_util::Stream;
        use medical_core::types::{ModelInfo, ToolCompletionResponse, ToolDef};

        struct SlowFirstChunkProvider {
            initial_delay: std::time::Duration,
        }

        #[async_trait]
        impl AiProvider for SlowFirstChunkProvider {
            fn name(&self) -> &str {
                "slow-first-chunk"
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
                let delay = self.initial_delay;
                let stream = async_stream::stream! {
                    tokio::time::sleep(delay).await;
                    yield Ok(StreamChunk::ReasoningDelta { len: 120 });
                    yield Ok(StreamChunk::Delta {
                        text: "SOAP note".into(),
                    });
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

        let p: Arc<dyn AiProvider> = Arc::new(SlowFirstChunkProvider {
            initial_delay: std::time::Duration::from_millis(120),
        });
        let cancel = CancellationToken::new();
        // First chunk takes 120ms (> 60ms idle budget), but < 500ms first-chunk budget.
        let (resp, _) = stream_with_timeouts_and_cancel(
            &p,
            &cancel,
            &mut |_| {},
            req(),
            std::time::Duration::from_millis(500),
            std::time::Duration::from_millis(60),
        )
        .await
        .expect("slow prefill within first-chunk budget must succeed");
        assert_eq!(resp.content, "SOAP note");
    }

    #[tokio::test]
    async fn stream_error_propagates() {
        let p = provider(vec![Err("provider exploded".to_string())], false);
        let cancel = CancellationToken::new();
        let err = stream_to_completion_cancellable(&p, &cancel, |_| {}, req())
            .await
            .expect_err("must fail");
        assert!(err.to_string().contains("provider exploded"));
    }

    #[tokio::test]
    async fn strips_leading_think_block() {
        let p = provider(
            vec![
                Ok(StreamChunk::Delta {
                    text: "<think>secret reasoning</think>\n\nSOAP".into(),
                }),
                Ok(StreamChunk::Done),
            ],
            false,
        );
        let cancel = CancellationToken::new();
        let (resp, _) = stream_to_completion_cancellable(&p, &cancel, |_| {}, req())
            .await
            .expect("completes");
        assert_eq!(resp.content, "SOAP");
    }

    #[tokio::test]
    async fn missing_usage_records_default() {
        let p = provider(
            vec![
                Ok(StreamChunk::Delta { text: "ok".into() }),
                Ok(StreamChunk::Done),
            ],
            false,
        );
        let cancel = CancellationToken::new();
        let (resp, _) = stream_to_completion_cancellable(&p, &cancel, |_| {}, req())
            .await
            .expect("completes");
        assert_eq!(resp.usage.completion_tokens, 0);
    }

    // Regression (oMLX): the server batches several tokens into one SSE
    // event, so counting events understated the live token count ~8x. The
    // estimate must scale with delivered text, not with event count.
    #[tokio::test]
    async fn estimates_tokens_from_text_not_events() {
        let long = "word ".repeat(100); // 500 bytes ≈ 125 estimated tokens
        let p = provider(
            vec![
                Ok(StreamChunk::Delta { text: long }),
                Ok(StreamChunk::ReasoningDelta { len: 400 }),
                Ok(StreamChunk::Done),
            ],
            false,
        );
        let cancel = CancellationToken::new();
        let (_, final_progress) = stream_to_completion_cancellable(&p, &cancel, |_| {}, req())
            .await
            .expect("completes");
        let total = final_progress.tokens_generated + final_progress.thinking_tokens;
        // 2 text events, but ~225 estimated tokens (never 2).
        assert!(
            (200..=250).contains(&total),
            "estimate should track text volume, got {total}"
        );
    }

    // The terminal usage event supersedes the estimate with exact counts.
    #[tokio::test]
    async fn usage_corrects_final_count() {
        let long = "word ".repeat(100); // ≈ 125 estimated tokens
        let p = provider(
            vec![
                Ok(StreamChunk::Delta { text: long }),
                Ok(StreamChunk::Usage(UsageInfo {
                    prompt_tokens: 900,
                    completion_tokens: 6800,
                    total_tokens: 7700,
                    decode_tokens_per_second: Some(84.0),
                })),
                Ok(StreamChunk::Done),
            ],
            false,
        );
        let cancel = CancellationToken::new();
        let (resp, final_progress) = stream_to_completion_cancellable(&p, &cancel, |_| {}, req())
            .await
            .expect("completes");
        assert_eq!(resp.usage.decode_tokens_per_second, Some(84.0));
        assert_eq!(
            final_progress.tokens_generated, 6800,
            "exact count replaces the estimate"
        );
    }

    #[tokio::test]
    async fn cancellable_stream_aborts_stalled_stream_promptly() {
        let p = provider(
            vec![Ok(StreamChunk::Delta {
                text: "partial".into(),
            })],
            true,
        );
        let cancel = CancellationToken::new();
        let cancel_trigger = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(40)).await;
            cancel_trigger.cancel();
        });

        let start = std::time::Instant::now();
        let err = stream_with_timeouts_and_cancel(
            &p,
            &cancel,
            &mut |_| {},
            req(),
            std::time::Duration::from_secs(30),
            std::time::Duration::from_secs(30),
        )
        .await
        .expect_err("must cancel");
        assert!(
            matches!(err, AppError::Cancelled),
            "expected AppError::Cancelled, got: {err:?}"
        );
        assert!(
            start.elapsed() < std::time::Duration::from_secs(2),
            "cancellation must abort promptly"
        );
    }

    #[tokio::test]
    async fn cancellable_stream_reports_thinking_and_streaming_phases() {
        let p = provider(
            vec![
                Ok(StreamChunk::ReasoningDelta { len: 40 }),
                Ok(StreamChunk::Delta {
                    text: "Dear patient,".into(),
                }),
                Ok(StreamChunk::Done),
            ],
            false,
        );
        let cancel = CancellationToken::new();
        let mut updates = Vec::new();
        let (resp, final_stats) =
            stream_to_completion_cancellable(&p, &cancel, |u| updates.push(u), req())
                .await
                .expect("stream completes");
        assert_eq!(resp.content, "Dear patient,");
        assert!(
            updates
                .iter()
                .any(|u| u.phase == "thinking" && u.thinking_tokens > 0),
            "must report thinking phase: {updates:?}"
        );
        assert!(
            updates
                .iter()
                .any(|u| u.phase == "streaming" && u.tokens_generated > 0),
            "must report streaming phase: {updates:?}"
        );
        assert_eq!(final_stats.phase, "streaming");
        assert!(final_stats.thinking_tokens >= 10);
    }

    #[tokio::test]
    async fn shared_first_chunk_deadline_bounds_header_plus_first_chunk_and_allows_continued_streaming()
     {
        use async_trait::async_trait;
        use futures_util::Stream;
        use medical_core::types::{ModelInfo, ToolCompletionResponse, ToolDef};

        struct StagedDelayProvider {
            header_delay: std::time::Duration,
            first_chunk_delay: std::time::Duration,
            second_chunk_delay: std::time::Duration,
        }

        #[async_trait]
        impl AiProvider for StagedDelayProvider {
            fn name(&self) -> &str {
                "staged-delay"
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
                    yield Ok(StreamChunk::Delta { text: "first ".into() });
                    tokio::time::sleep(d2).await;
                    yield Ok(StreamChunk::Delta { text: "second".into() });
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

        let budget = std::time::Duration::from_millis(200);
        let idle = std::time::Duration::from_millis(400);
        let cancel = CancellationToken::new();

        // 1. Header (120ms) + first chunk (120ms) = 240ms > 200ms shared budget -> must fail
        // even though each phase individually fits inside 200ms.
        let p_exceed: Arc<dyn AiProvider> = Arc::new(StagedDelayProvider {
            header_delay: std::time::Duration::from_millis(120),
            first_chunk_delay: std::time::Duration::from_millis(120),
            second_chunk_delay: std::time::Duration::from_millis(10),
        });
        let err =
            stream_with_timeouts_and_cancel(&p_exceed, &cancel, &mut |_| {}, req(), budget, idle)
                .await
                .expect_err("combined header + first-chunk delay exceeding budget must time out");
        assert!(
            err.to_string().contains("did not start responding"),
            "unexpected error: {err}"
        );

        // 2. Header (60ms) + first chunk (60ms) = 120ms < 200ms, followed by a 160ms
        // active-streaming delta (total 280ms > 200ms first-chunk budget) -> must succeed.
        let p_within: Arc<dyn AiProvider> = Arc::new(StagedDelayProvider {
            header_delay: std::time::Duration::from_millis(60),
            first_chunk_delay: std::time::Duration::from_millis(60),
            second_chunk_delay: std::time::Duration::from_millis(160),
        });
        let (resp, _) =
            stream_with_timeouts_and_cancel(&p_within, &cancel, &mut |_| {}, req(), budget, idle)
                .await
                .expect(
                    "header + first chunk within budget must allow continued streaming past budget",
                );
        assert_eq!(resp.content, "first second");
    }

    #[tokio::test]
    async fn emits_waiting_and_busy_signals_during_503_retries_and_slow_starts() {
        use medical_ai_providers::http_client::RetryConfig;
        use medical_ai_providers::ollama::OllamaProvider;
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(503).insert_header("retry-after", "0"))
            .up_to_n_times(2)
            .mount(&server)
            .await;
        let sse = "data: {\"choices\":[{\"delta\":{\"content\":\"OK\"}}]}\n\ndata: [DONE]\n\n";
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_delay(std::time::Duration::from_millis(80))
                    .insert_header("content-type", "text/event-stream")
                    .set_body_string(sse),
            )
            .mount(&server)
            .await;

        let policy = RetryConfig {
            max_retries: 2,
            initial_delay: std::time::Duration::from_millis(15),
            backoff_factor: 2.0,
            max_delay: std::time::Duration::from_millis(50),
            busy_max_wait: std::time::Duration::from_secs(2),
            busy_initial_delay: std::time::Duration::from_millis(15),
            busy_max_delay: std::time::Duration::from_millis(40),
            busy_retry_after_cap: std::time::Duration::from_millis(40),
        };
        let p: Arc<dyn AiProvider> = Arc::new(
            OllamaProvider::new(Some(&server.uri()), false, None, policy).expect("ollama"),
        );

        let cancel = CancellationToken::new();
        let mut updates = Vec::new();
        let mut busy_kinds = Vec::new();
        let (resp, _) = stream_with_timeouts_and_cancel_and_busy(
            &p,
            &cancel,
            &mut |u| updates.push(u),
            &mut |k| busy_kinds.push(k),
            req(),
            std::time::Duration::from_secs(3),
            std::time::Duration::from_secs(3),
            std::time::Duration::from_millis(30),
            std::time::Duration::from_millis(30),
        )
        .await
        .expect("must recover after busy retries and slow start");

        assert_eq!(resp.content, "OK");
        assert!(
            updates
                .iter()
                .any(|u| u.phase == "waiting" && u.wait_attempt == Some(1)),
            "must emit waiting phase with retry attempt: {updates:?}"
        );
        assert!(
            busy_kinds.contains(&"busy_retry"),
            "must emit busy_retry signal: {busy_kinds:?}"
        );
        assert!(
            busy_kinds.contains(&"slow_start"),
            "must emit slow_start signal on delayed response: {busy_kinds:?}"
        );
    }
}
