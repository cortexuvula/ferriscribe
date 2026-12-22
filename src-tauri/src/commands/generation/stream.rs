//! Shared streaming driver for the generation commands: consumes the
//! provider's SSE stream, assembles the completion, enforces an idle
//! timeout, and reports throttled estimated-token progress via a callback.

use std::sync::Arc;

use medical_ai_providers::strip_leading_think_block;
use medical_core::error::{AppError, AppResult};
use medical_core::traits::AiProvider;
use medical_core::types::{CompletionRequest, CompletionResponse, StreamChunk, UsageInfo};
use tokio_util::sync::CancellationToken;

use super::GenerationProgressStats;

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

/// Drive a streamed completion to completion. `on_progress` is invoked at
/// most every 500ms with count-only stats, plus one terminal flush when the
/// stream ends; call sites wire it to the `generation-progress` event.
pub(super) async fn stream_to_completion(
    provider: &Arc<dyn AiProvider>,
    mut on_progress: impl FnMut(&GenerationProgressStats),
    request: CompletionRequest,
) -> AppResult<CompletionResponse> {
    stream_with_timeouts(
        provider,
        &mut on_progress,
        request,
        STREAM_FIRST_CHUNK_TIMEOUT,
        STREAM_IDLE_TIMEOUT,
    )
    .await
}

/// Testable core with injectable first-chunk and mid-stream idle budgets.
/// The callback stays generic (not erased to `dyn FnMut`) so a `Send`
/// closure at the call site keeps the whole future `Send` — Tauri command
/// futures must be.
async fn stream_with_timeouts(
    provider: &Arc<dyn AiProvider>,
    on_progress: &mut impl FnMut(&GenerationProgressStats),
    request: CompletionRequest,
    first_chunk_timeout: std::time::Duration,
    idle: std::time::Duration,
) -> AppResult<CompletionResponse> {
    use futures_util::StreamExt;

    let model = request.model.clone();
    let mut stream = provider.complete_stream(request).await?;

    let mut content = String::new();
    let mut usage = UsageInfo::default();
    // Live token estimate in fractional tokens (bytes ÷ ESTIMATED_BYTES_PER_TOKEN)
    // until the terminal Usage chunk supplies exact counts.
    let mut est_tokens: f64 = 0.0;
    let mut exact_tokens: Option<u64> = None;
    let mut first_chunk_at: Option<std::time::Instant> = None;
    let mut last_emit: Option<std::time::Instant> = None;

    loop {
        let waiting_for_first = first_chunk_at.is_none();
        let budget = if waiting_for_first {
            first_chunk_timeout
        } else {
            idle
        };
        let chunk = match tokio::time::timeout(budget, stream.next()).await {
            Err(_) => {
                if waiting_for_first {
                    return Err(AppError::ai_provider(format!(
                        "model did not start responding within {}s (still loading or processing prompt)",
                        budget.as_secs()
                    )));
                }
                return Err(AppError::ai_provider(format!(
                    "generation stalled — no data from the model for {}s",
                    budget.as_secs()
                )));
            }
            Ok(None) => break, // stream ended (with or without a Done chunk)
            Ok(Some(result)) => result?,
        };
        let now = std::time::Instant::now();
        if first_chunk_at.is_none() {
            first_chunk_at = Some(now);
        }
        match chunk {
            StreamChunk::Delta { text } => {
                est_tokens += text.len() as f64 / ESTIMATED_BYTES_PER_TOKEN;
                content.push_str(&text);
            }
            StreamChunk::ReasoningDelta { len } => {
                // Length only by construction — the reasoning text stays
                // inside the provider layer (AGENTS.md PHI rule).
                est_tokens += len as f64 / ESTIMATED_BYTES_PER_TOKEN;
            }
            StreamChunk::Usage(u) => {
                // The server's own completion count supersedes the byte
                // estimate — it covers reasoning and content alike.
                if u.completion_tokens > 0 {
                    exact_tokens = Some(u.completion_tokens as u64);
                }
                usage = u;
            }
            StreamChunk::Done => break,
            StreamChunk::ToolCallDelta { .. } => {}
        }
        let start = first_chunk_at.unwrap_or(now);
        let elapsed = now.duration_since(start);
        // Skip the very first chunk: elapsed is zero, so a rate would be
        // meaningless (and enormous). The next chunk provides a real rate.
        let due = !elapsed.is_zero()
            && last_emit.is_none_or(|t| now.duration_since(t) >= PROGRESS_THROTTLE);
        if due {
            let tokens = reported_tokens(est_tokens, exact_tokens);
            on_progress(&GenerationProgressStats {
                tokens,
                elapsed_ms: elapsed.as_millis() as u64,
                tokens_per_second: tokens as f64 / elapsed.as_secs_f64().max(f64::EPSILON),
            });
            last_emit = Some(now);
        }
    }

    // Terminal flush: the throttle may have suppressed the most recent
    // deltas, so emit one final update with the complete counts — unless
    // the whole stream was instantaneous (zero elapsed → meaningless rate).
    if let Some(start) = first_chunk_at {
        let now = std::time::Instant::now();
        let elapsed = now.duration_since(start);
        if !elapsed.is_zero() {
            let tokens = reported_tokens(est_tokens, exact_tokens);
            on_progress(&GenerationProgressStats {
                tokens,
                elapsed_ms: elapsed.as_millis() as u64,
                tokens_per_second: tokens as f64 / elapsed.as_secs_f64(),
            });
        }
    }

    Ok(CompletionResponse {
        // The provider layer already strips an inlined leading `<think>`
        // block (see ai-providers openai_compat::think); this second strip
        // keeps the driver correct for any provider that does not.
        content: strip_leading_think_block(&content).to_string(),
        model,
        usage,
        tool_calls: vec![],
    })
}

/// Progress snapshot emitted by [`stream_to_completion_cancellable`].
/// Counts and durations only — never content (AGENTS.md PHI rule).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct CancellableStreamProgress {
    /// `"thinking"` when the latest chunk was reasoning, else `"streaming"`.
    pub phase: &'static str,
    /// Estimated (or exact, once usage arrives) content/output tokens generated.
    pub tokens_generated: u64,
    /// Estimated thinking/reasoning tokens observed so far.
    pub thinking_tokens: u64,
    /// Milliseconds elapsed since the stream started.
    pub elapsed_ms: u64,
}

/// Drive a streamed completion with explicit cancellation support, enforcing
/// the same 600s first-chunk / 120s mid-stream idle timeouts as
/// [`stream_to_completion`].
pub(super) async fn stream_to_completion_cancellable(
    provider: &Arc<dyn AiProvider>,
    cancel: &CancellationToken,
    mut on_progress: impl FnMut(CancellableStreamProgress),
    request: CompletionRequest,
) -> AppResult<(CompletionResponse, CancellableStreamProgress)> {
    stream_with_timeouts_and_cancel(
        provider,
        cancel,
        &mut on_progress,
        request,
        STREAM_FIRST_CHUNK_TIMEOUT,
        STREAM_IDLE_TIMEOUT,
    )
    .await
}

/// Testable cancellable streaming core with injectable first-chunk and
/// mid-stream idle budgets.
pub(super) async fn stream_with_timeouts_and_cancel(
    provider: &Arc<dyn AiProvider>,
    cancel: &CancellationToken,
    on_progress: &mut impl FnMut(CancellableStreamProgress),
    request: CompletionRequest,
    first_chunk_timeout: std::time::Duration,
    idle: std::time::Duration,
) -> AppResult<(CompletionResponse, CancellableStreamProgress)> {
    use futures_util::StreamExt;

    if cancel.is_cancelled() {
        return Err(AppError::Cancelled);
    }

    let model = request.model.clone();
    let started_at = std::time::Instant::now();
    let mut stream = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(AppError::Cancelled),
        res = provider.complete_stream(request) => res?,
    };

    let mut content = String::new();
    let mut usage = UsageInfo::default();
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
        let budget = if waiting_for_first {
            first_chunk_timeout
        } else {
            idle
        };
        let chunk = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(AppError::Cancelled),
            next = tokio::time::timeout(budget, stream.next()) => match next {
                Err(_) => {
                    if waiting_for_first {
                        return Err(AppError::ai_provider(format!(
                            "model did not start responding within {}s (still loading or processing prompt)",
                            budget.as_secs()
                        )));
                    }
                    return Err(AppError::ai_provider(format!(
                        "generation stalled — no data from the model for {}s",
                        budget.as_secs()
                    )));
                }
                Ok(None) => break,
                Ok(Some(result)) => result?,
            },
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
    };

    Ok((
        CompletionResponse {
            content: strip_leading_think_block(&content).to_string(),
            model,
            usage,
            tool_calls: vec![],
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
        let mut seen = Vec::new();
        let resp = stream_to_completion(&p, |s| seen.push(*s), req())
            .await
            .expect("stream completes");
        assert_eq!(resp.content, "**S:** headache");
        assert_eq!(resp.model, "llama3");
        assert_eq!(resp.usage.completion_tokens, 3);
        assert!(!seen.is_empty());
        assert!(seen.last().unwrap().tokens >= 3);
    }

    #[tokio::test]
    async fn idle_timeout_errors_when_stalled() {
        let p = provider(vec![Ok(StreamChunk::Delta { text: "x".into() })], true);
        let err = stream_with_timeouts(
            &p,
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
        let err = stream_with_timeouts(
            &p,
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
        // First chunk takes 120ms (> 60ms idle budget), but < 500ms first-chunk budget.
        let resp = stream_with_timeouts(
            &p,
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
        let err = stream_to_completion(&p, |_| {}, req())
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
        let resp = stream_to_completion(&p, |_| {}, req())
            .await
            .expect("completes");
        assert_eq!(resp.content, "SOAP");
    }

    #[tokio::test]
    async fn no_bogus_rate_on_instant_streams() {
        // Regression: the very first chunk has zero elapsed time, which
        // once produced a ~4.5e15 "tok/s" flash. Emitted stats must always
        // carry a finite, sane rate.
        let p = provider(
            vec![
                Ok(StreamChunk::Delta { text: "x".into() }),
                Ok(StreamChunk::Done),
            ],
            false,
        );
        let mut seen = Vec::new();
        let _ = stream_to_completion(&p, |s| seen.push(*s), req()).await;
        assert!(
            seen.iter()
                .all(|s| s.tokens_per_second.is_finite() && s.tokens_per_second < 1e12)
        );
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
        let resp = stream_to_completion(&p, |_| {}, req())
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
        let mut seen = Vec::new();
        let _ = stream_to_completion(&p, |s| seen.push(*s), req()).await;
        let last = seen.last().expect("terminal flush");
        // 2 text events, but ~225 estimated tokens (never 2).
        assert!(
            (200..=250).contains(&last.tokens),
            "estimate should track text volume, got {}",
            last.tokens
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
        let mut seen = Vec::new();
        let resp = stream_to_completion(&p, |s| seen.push(*s), req())
            .await
            .expect("completes");
        assert_eq!(resp.usage.decode_tokens_per_second, Some(84.0));
        let last = seen.last().expect("terminal flush");
        assert_eq!(last.tokens, 6800, "exact count replaces the estimate");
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
}
