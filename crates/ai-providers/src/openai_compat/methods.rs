//! Public methods on [`OpenAiCompatibleClient`]: list_models, complete,
//! complete_stream, complete_with_tools.

use std::pin::Pin;

use futures_core::Stream;
use futures_util::StreamExt;
use tracing::{debug, warn};

use medical_core::{
    error::{AppError, AppResult},
    types::{
        CompletionRequest, CompletionResponse, StreamChunk, ToolCall, ToolCompletionResponse,
        ToolDef, UsageInfo,
    },
};

use crate::sse::{SseEvent, parse_sse_response};

use super::client::OpenAiCompatibleClient;
use super::think::{ThinkStripStream, strip_leading_think_block};
use super::wire::{
    ApiTool, ApiToolDef, ChatResponse, ModelsListResponse, StreamOptions, is_chat_model_type,
};

/// Hard ceiling for a single streamed generation. Long enough for a
/// reasoning model to think + write; the meaningful limit is the
/// consumer-side idle timeout (no data for N seconds), not this cap.
const STREAM_TOTAL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3600);

/// Maximum time to wait for HTTP response headers (TTFB) when opening a
/// streamed completion. Bounded separately from [`STREAM_TOTAL_TIMEOUT`] so a
/// wedged local server that accepts TCP but never sends SSE headers fails
/// promptly instead of hanging for an hour before the consumer's idle timeout
/// even begins.
const STREAM_HEADER_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);

/// Explicit timeout for `GET /models` discovery so an unresponsive local
/// server cannot stall Settings or pairing flows for the 15-minute completion
/// budget.
const LIST_MODELS_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(20);

/// PHI-safe summary of a `serde_json::Error` — avoids `Display` (`%e`), which
/// can include literal string values on `Unexpected::Str(...)` mismatches
/// (potentially echoing model output or clinical PHI into logs or errors).
fn sanitize_json_error(e: &serde_json::Error) -> String {
    format!(
        "{:?} at line {} column {}",
        e.classify(),
        e.line(),
        e.column()
    )
}

/// Whether a JSON error identifier (`error.type` / `error.code`) is safe to
/// include in an `AppError`: short, single-token ASCII identifier only.
/// Never admits free-form prose (`error.message`) or echoed prompt fragments.
fn is_safe_error_token(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 64
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.' | b'/'))
}

/// Format a non-2xx HTTP error without echoing raw response body text (PHI
/// defense-in-depth: a local inference server can echo malformed prompt
/// snippets inside `error.message` or plain-text error bodies). Extracts only
/// validated structured `error.type` / `error.code` identifiers when present.
async fn format_http_error(status: reqwest::StatusCode, response: reqwest::Response) -> String {
    let body = medical_core::http_error_body::read_error_body(response, 4096).await;
    if let Ok(json) = serde_json::from_str::<serde_json::Value>(&body)
        && let Some(err_obj) = json.get("error").and_then(|v| v.as_object())
    {
        let err_type = err_obj
            .get("type")
            .and_then(|v| v.as_str())
            .filter(|s| is_safe_error_token(s));
        let err_code = err_obj
            .get("code")
            .and_then(|v| v.as_str())
            .filter(|s| is_safe_error_token(s));
        return match (err_type, err_code) {
            (Some(t), Some(c)) => format!("HTTP {status} (type={t}, code={c})"),
            (Some(t), None) => format!("HTTP {status} (type={t})"),
            (None, Some(c)) => format!("HTTP {status} (code={c})"),
            (None, None) => format!("HTTP {status}"),
        };
    }
    format!("HTTP {status}")
}

impl OpenAiCompatibleClient {
    /// Fetch the list of model IDs from the `/models` endpoint.
    ///
    /// Calls `GET {base_url}/models` and extracts the `id` field from each
    /// entry in the `data` array. The returned list is sorted alphabetically.
    ///
    /// Entries the server explicitly types as non-chat models (speech,
    /// embeddings, reranking, image — see
    /// [`medical_core::types::ai::is_chat_model_type`]) are left
    /// out: they cannot generate text, and listing them made them
    /// candidates for the generation model.
    ///
    /// # Errors
    ///
    /// - `EndpointOffline` if the server is unreachable.
    /// - `AiProvider(String)` on HTTP errors or JSON parse failures.
    pub async fn list_models(&self) -> AppResult<Vec<String>> {
        self.list_models_with_timeout(LIST_MODELS_TIMEOUT).await
    }

    pub(crate) async fn list_models_with_timeout(
        &self,
        timeout: std::time::Duration,
    ) -> AppResult<Vec<String>> {
        let url = format!("{}/models", self.base_url);
        let response = crate::http_client::send_with_retry(&self.policy, || {
            self.get_with_timeout(&url, timeout)
        })
        .await
        .map_err(|e| self.classify_send_error(e))?;

        if !response.status().is_success() {
            let status = response.status();
            let msg = format_http_error(status, response).await;
            return Err(AppError::ai_provider(msg));
        }

        let resp: ModelsListResponse = response.json().await.map_err(|e| {
            if e.is_timeout() {
                self.classify_send_error(e)
            } else {
                AppError::ai_provider_with_source(e.to_string(), e)
            }
        })?;

        let mut ids: Vec<String> = resp
            .data
            .into_iter()
            .filter(|m| is_chat_model_type(m.model_type.as_deref()))
            .map(|m| m.id)
            .collect();
        ids.sort();
        Ok(ids)
    }

    /// Send a non-streaming chat completion request and return the full response.
    ///
    /// Posts a `ChatRequest` to `{base_url}/chat/completions` with `stream: null`,
    /// parses the JSON response into a [`CompletionResponse`], and extracts
    /// content, usage, model name, and any tool calls.
    ///
    /// # Context window detection
    ///
    /// When the response has choices but empty content and `finish_reason: "length"`,
    /// this method returns a descriptive error suggesting the model's context
    /// window was exceeded. This heuristic catches cases where the prompt is
    /// too long for the model to produce any output.
    ///
    /// # Errors
    ///
    /// - `EndpointOffline` if the server is unreachable after retries.
    /// - `AiProvider(String)` on HTTP errors, JSON parse failures, or
    ///   context-window-exceeded conditions.
    pub async fn complete(&self, request: &CompletionRequest) -> AppResult<CompletionResponse> {
        let url = format!("{}/chat/completions", self.base_url);
        let body = self.build_request(request);

        let response = crate::http_client::send_with_retry(&self.policy, || {
            self.post_json_opt_timeout(&url, &body, request.timeout)
        })
        .await
        .map_err(|e| self.classify_send_error(e))?;

        let status = response.status();
        if !status.is_success() {
            let msg = format_http_error(status, response).await;
            return Err(AppError::ai_provider(msg));
        }

        // Read the full body on 2xx. Propagate body-read errors (e.g., total
        // timeout expiring while a reasoning model streams a slow response, or
        // a mid-body TCP reset) through `classify_send_error` instead of
        // swallowing them into an empty string that surfaces as a JSON EOF error.
        let raw_body = response.text().await.map_err(|e| {
            warn!(error = %e, "failed to read response body");
            self.classify_send_error(e)
        })?;

        let resp: ChatResponse = serde_json::from_str(&raw_body).map_err(|e| {
            warn!(
                body_len = raw_body.len(),
                category = ?e.classify(),
                line = e.line(),
                col = e.column(),
                "Failed to parse AI response JSON"
            );
            AppError::ai_provider(format!("JSON parse error ({})", sanitize_json_error(&e)))
        })?;

        debug!(
            url = %url,
            model = %request.model,
            choices = resp.choices.len(),
            "AI completion response received"
        );

        let raw_had_content = resp
            .choices
            .first()
            .and_then(|c| c.message.as_ref())
            .and_then(|m| m.content.as_deref())
            .is_some_and(|c| !c.trim().is_empty());
        let reasoning_len = resp
            .choices
            .first()
            .and_then(|c| c.message.as_ref())
            .map(|m| m.reasoning_len())
            .unwrap_or(0);

        let parsed = self.parse_response(resp, &request.model);

        if parsed.content.trim().is_empty() && parsed.finish_reason.as_deref() == Some("length") {
            let provider_label = if self.provider_name.is_empty() {
                "your AI provider"
            } else {
                &self.provider_name
            };
            // Either the server populated a separate reasoning field OR
            // `raw_had_content` was non-empty before `strip_leading_think_block`
            // discarded an unclosed inlined `<think>` / `<thought>` block.
            if reasoning_len > 0 || raw_had_content {
                return Err(AppError::ai_provider(format!(
                    "Model '{}' exhausted its output token limit while reasoning (thinking) \
                     and produced no final answer. Disable reasoning for this model in {}, \
                     or choose a non-reasoning model.",
                    request.model, provider_label,
                )));
            }
            return Err(AppError::ai_provider(format!(
                "Model '{}' context window exceeded: the prompt is too long for the model, \
                 leaving no room for output. Try a model with a larger context window, \
                 reduce the prompt size, or increase the model's context length in {}.",
                request.model, provider_label,
            )));
        }

        Ok(parsed)
    }

    /// Send a streaming chat completion request and return an SSE-backed stream.
    ///
    /// Posts a `ChatRequest` with `stream: true` and `stream_options.include_usage: true`
    /// to `{base_url}/chat/completions`. The response body is parsed as SSE
    /// via [`parse_sse_response`]. Each SSE data line is deserialized into a
    /// `ChatResponse` and mapped to one or more [`StreamChunk`] items:
    ///
    /// - `delta.content` → `StreamChunk::Delta { text }`
    /// - `delta.reasoning_content` / `delta.reasoning` / `delta.thinking` → `StreamChunk::ReasoningDelta { len }` (length only)
    /// - `delta.tool_calls` → `StreamChunk::ToolCallDelta { id, name, arguments_delta }`
    /// - `choice.finish_reason` → `StreamChunk::FinishReason { reason }`
    /// - `usage` → `StreamChunk::Usage(...)`
    /// - SSE `data: [DONE]` → `StreamChunk::Done`
    ///
    /// Malformed JSON lines are propagated as stream errors (logged with
    /// error category, line/column, and byte length only — never raw data or
    /// `serde_json::Error` Display prose).
    ///
    /// Streamed requests use a per-request 1h total-timeout override
    /// ([`STREAM_TOTAL_TIMEOUT`]); the meaningful limit for consumers is
    /// the idle timeout in the generation stream driver, not this cap.
    ///
    /// # Errors
    ///
    /// - `EndpointOffline` if the server is unreachable after retries.
    /// - `AiProvider(String)` on non-2xx HTTP responses.
    pub async fn complete_stream(
        &self,
        request: &CompletionRequest,
    ) -> AppResult<Pin<Box<dyn Stream<Item = AppResult<StreamChunk>> + Send>>> {
        let url = format!("{}/chat/completions", self.base_url);
        let mut body = self.build_request(request);
        body.stream = Some(true);
        body.stream_options = Some(StreamOptions {
            include_usage: true,
        });

        // Bound the header/TTFB wait separately from the 1h total stream
        // ceiling so a deadlocked local server fails promptly before the
        // consumer's idle-chunk timer has even started.
        let header_timeout = request.timeout.unwrap_or(STREAM_HEADER_TIMEOUT);
        let response = tokio::time::timeout(
            header_timeout,
            crate::http_client::send_with_retry(&self.policy, || {
                self.post_json_with_timeout(&url, &body, STREAM_TOTAL_TIMEOUT)
            }),
        )
        .await
        .map_err(|_| {
            AppError::ai_provider(
                "AI streaming request timed out waiting for response headers — the local model \
                 server accepted the connection but did not start streaming in time. Retry, \
                 verify the server is responsive, or pick a faster model.",
            )
        })?
        .map_err(|e| self.classify_send_error(e))?;

        if !response.status().is_success() {
            let status = response.status();
            let msg = format_http_error(status, response).await;
            return Err(AppError::ai_provider(msg));
        }

        let sse = parse_sse_response(response);

        // Convert each SSE event into zero or more StreamChunks.
        let mapped = sse
            .map(|item| -> Vec<AppResult<StreamChunk>> {
                match item {
                    Err(e) => vec![Err(AppError::ai_provider(e))],
                    Ok(SseEvent::Done) => vec![Ok(StreamChunk::Done)],
                    Ok(SseEvent::Data(data)) => match serde_json::from_str::<ChatResponse>(&data) {
                        Err(e) => {
                            // Log PHI-safe parse metadata only (category + line/col
                            // + byte length — never the raw data or `Display` prose,
                            // which can echo unexpected string values containing PHI).
                            // Propagate as a stream error so the consumer knows the
                            // stream was truncated.
                            warn!(
                                category = ?e.classify(),
                                line = e.line(),
                                col = e.column(),
                                data_len = data.len(),
                                "malformed SSE event; propagating as stream error"
                            );
                            vec![Err(AppError::ai_provider(format!(
                                "malformed SSE event ({} bytes, {})",
                                data.len(),
                                sanitize_json_error(&e)
                            )))]
                        }
                        Ok(resp) => map_chat_event(&resp),
                    },
                }
            })
            .flat_map(tokio_stream::iter);

        // Strip an inlined leading `<think>` block from the delta stream so
        // reasoning text never crosses the provider boundary — covers chat
        // streaming and every other `complete_stream` consumer.
        Ok(Box::pin(ThinkStripStream::new(Box::pin(mapped))))
    }

    /// Send a chat completion request with tool definitions and return the response.
    ///
    /// Posts a `ChatRequest` with a `tools` array to `{base_url}/chat/completions`.
    /// The response may contain text content, tool calls, or both. The agent
    /// orchestrator uses this to implement the tool-calling loop: the model
    /// can request tool invocations, the caller executes them, and the results
    /// are fed back as `tool` role messages in a subsequent request.
    ///
    /// # Tool call format
    ///
    /// Tools are sent in the OpenAI `function` tool format:
    /// ```json
    /// { "type": "function", "function": { "name": "...", "description": "...", "parameters": {...} } }
    /// ```
    ///
    /// # Errors
    ///
    /// - `EndpointOffline` if the server is unreachable after retries.
    /// - `AiProvider(String)` on HTTP errors or JSON parse failures.
    pub async fn complete_with_tools(
        &self,
        request: &CompletionRequest,
        tools: Vec<ToolDef>,
    ) -> AppResult<ToolCompletionResponse> {
        let url = format!("{}/chat/completions", self.base_url);
        let mut body = self.build_request(request);
        body.tools = Some(
            tools
                .into_iter()
                .map(|t| ApiTool {
                    kind: "function".into(),
                    function: ApiToolDef {
                        name: t.name,
                        description: t.description,
                        parameters: t.parameters,
                    },
                })
                .collect(),
        );

        let response = crate::http_client::send_with_retry(&self.policy, || {
            self.post_json_opt_timeout(&url, &body, request.timeout)
        })
        .await
        .map_err(|e| self.classify_send_error(e))?;

        if !response.status().is_success() {
            let status = response.status();
            let msg = format_http_error(status, response).await;
            return Err(AppError::ai_provider(msg));
        }

        // Read the full body on 2xx and classify transport/timeout failures the
        // same way `complete()` does so mid-body timeouts and disconnects keep
        // actionable timeout / `EndpointOffline` errors.
        let raw_body = response.text().await.map_err(|e| {
            warn!(error = %e, "failed to read tool-completion response body");
            self.classify_send_error(e)
        })?;

        let resp: ChatResponse = serde_json::from_str(&raw_body).map_err(|e| {
            warn!(
                body_len = raw_body.len(),
                category = ?e.classify(),
                line = e.line(),
                col = e.column(),
                "Failed to parse AI tool-completion response JSON"
            );
            AppError::ai_provider(format!("JSON parse error ({})", sanitize_json_error(&e)))
        })?;

        let usage = resp
            .usage
            .map(|u| UsageInfo {
                prompt_tokens: u.prompt_tokens,
                completion_tokens: u.completion_tokens,
                total_tokens: u.total_tokens,
                decode_tokens_per_second: u.generation_tokens_per_second,
            })
            .unwrap_or_default();

        let first_choice = resp.choices.into_iter().next();
        let finish_reason = first_choice
            .as_ref()
            .and_then(|c| c.finish_reason.as_deref());
        let raw_had_content = first_choice
            .as_ref()
            .and_then(|c| c.message.as_ref())
            .and_then(|m| m.content.as_deref())
            .is_some_and(|c| !c.trim().is_empty());
        let reasoning_len = first_choice
            .as_ref()
            .and_then(|c| c.message.as_ref())
            .map(|m| m.reasoning_len())
            .unwrap_or(0);

        let content = first_choice
            .as_ref()
            .and_then(|c| c.message.as_ref())
            .and_then(|m| m.content.as_ref())
            // Same leading-think-strip as `parse_response`: an agent's final
            // answer (no tool calls) arrives through this path too.
            .map(|c| strip_leading_think_block(c).to_string());

        let tool_calls = first_choice
            .as_ref()
            .and_then(|c| c.message.as_ref())
            .and_then(|m| m.tool_calls.as_ref())
            .map(|tcs| {
                tcs.iter()
                    .map(|tc| {
                        let arguments =
                            match serde_json::from_str::<serde_json::Value>(&tc.function.arguments)
                            {
                                Ok(val) => val,
                                Err(e) => {
                                    // Never log raw tool arguments or `Display` prose
                                    // (may contain PHI); pass a structured parse-error
                                    // sentinel so the orchestrator can tell the model
                                    // to retry with valid JSON instead of passing `null`.
                                    warn!(
                                        tool = %tc.function.name,
                                        args_len = tc.function.arguments.len(),
                                        category = ?e.classify(),
                                        line = e.line(),
                                        col = e.column(),
                                        "malformed JSON in model tool-call arguments"
                                    );
                                    serde_json::json!({
                                        "__malformed_json_error": format!(
                                            "Invalid JSON in tool arguments ({} bytes, {})",
                                            tc.function.arguments.len(),
                                            sanitize_json_error(&e)
                                        )
                                    })
                                }
                            };
                        ToolCall {
                            id: tc.id.clone(),
                            name: tc.function.name.clone(),
                            arguments,
                        }
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();

        if content.as_deref().unwrap_or("").trim().is_empty()
            && tool_calls.is_empty()
            && finish_reason == Some("length")
        {
            let provider_label = if self.provider_name.is_empty() {
                "your AI provider"
            } else {
                &self.provider_name
            };
            if reasoning_len > 0 || raw_had_content {
                return Err(AppError::ai_provider(format!(
                    "Model '{}' exhausted its output token limit while reasoning (thinking) \
                     and produced no final answer. Disable reasoning for this model in {}, \
                     or choose a non-reasoning model.",
                    request.model, provider_label,
                )));
            }
            return Err(AppError::ai_provider(format!(
                "Model '{}' context window exceeded: the prompt is too long for the model, \
                 leaving no room for output. Try a model with a larger context window, \
                 reduce the prompt size, or increase the model's context length in {}.",
                request.model, provider_label,
            )));
        }

        Ok(ToolCompletionResponse {
            content,
            tool_calls,
            usage,
        })
    }
}

/// Map one parsed SSE `ChatResponse` event into stream chunks (pure; testable).
///
/// Handles only successfully parsed events; the malformed-JSON path stays in
/// `complete_stream`'s closure (it needs the raw `data` for `data_len`).
fn map_chat_event(resp: &ChatResponse) -> Vec<AppResult<StreamChunk>> {
    let mut out = Vec::new();
    if let Some(choice) = resp.choices.first() {
        if let Some(delta) = &choice.delta {
            // Text delta
            if let Some(text) = &delta.content
                && !text.is_empty()
            {
                out.push(Ok(StreamChunk::Delta { text: text.clone() }));
            }
            // Reasoning/"thinking" delta — length only, never the text itself
            // (PHI: reasoning can echo clinical content; lengths are safe to emit).
            // Check `reasoning_content` (LM Studio/vLLM/oMLX), `reasoning` (Ollama
            // `/v1/chat/completions` and newer OpenAI-compat servers), and `thinking`
            // (Ollama-compatible proxies). Take the first populated field so servers
            // that alias two fields in one delta are not double-counted.
            let reasoning = delta
                .reasoning_content
                .as_deref()
                .filter(|s| !s.is_empty())
                .or_else(|| delta.reasoning.as_deref().filter(|s| !s.is_empty()))
                .or_else(|| delta.thinking.as_deref().filter(|s| !s.is_empty()));
            if let Some(reasoning) = reasoning {
                out.push(Ok(StreamChunk::ReasoningDelta {
                    len: reasoning.len(),
                }));
            }
            // Tool-call deltas
            if let Some(tc_deltas) = &delta.tool_calls {
                for tc in tc_deltas {
                    let id = tc.id.clone().unwrap_or_default();
                    let name = tc.function.as_ref().and_then(|f| f.name.clone());
                    let args_delta = tc
                        .function
                        .as_ref()
                        .and_then(|f| f.arguments.clone())
                        .unwrap_or_default();
                    out.push(Ok(StreamChunk::ToolCallDelta {
                        id,
                        name,
                        arguments_delta: args_delta,
                    }));
                }
            }
        }
        // Propagate server-reported stop reason (e.g. `"stop"`, `"length"`).
        if let Some(reason) = choice
            .finish_reason
            .as_deref()
            .map(str::trim)
            .filter(|r| !r.is_empty())
        {
            out.push(Ok(StreamChunk::FinishReason {
                reason: reason.to_string(),
            }));
        }
    }
    // Usage chunk (may arrive on intermediate or terminal SSE frames; `Done` is
    // emitted ONLY by the explicit SSE `data: [DONE]` terminator so running
    // usage frames never prematurely truncate the stream).
    if let Some(u) = &resp.usage {
        out.push(Ok(StreamChunk::Usage(UsageInfo {
            prompt_tokens: u.prompt_tokens,
            completion_tokens: u.completion_tokens,
            total_tokens: u.total_tokens,
            decode_tokens_per_second: u.generation_tokens_per_second,
        })));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use medical_core::types::{Message, MessageContent, Role};
    use std::time::Duration;

    use crate::http_client::RetryConfig;

    fn fast_policy(max_retries: u32) -> RetryConfig {
        RetryConfig {
            max_retries,
            initial_delay: Duration::from_millis(20),
            backoff_factor: 2.0,
            max_delay: Duration::from_millis(200),
        }
    }

    fn build_test_client() -> reqwest::Client {
        reqwest::Client::builder()
            .timeout(Duration::from_secs(5))
            .build()
            .expect("test client")
    }

    fn make_retry_request() -> CompletionRequest {
        CompletionRequest {
            model: "test-model".into(),
            messages: vec![Message {
                role: Role::User,
                content: MessageContent::Text("hello".into()),
                tool_calls: vec![],
            }],
            temperature: Some(0.0),
            max_tokens: None,
            system_prompt: None,
            reasoning_effort: None,
            timeout: None,
        }
    }

    #[tokio::test]
    async fn complete_recovers_from_503() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let server = MockServer::start().await;

        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(503))
            .up_to_n_times(2)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "model": "test-model",
                "choices": [{
                    "message": {"content": "hi back"},
                    "finish_reason": "stop"
                }]
            })))
            .mount(&server)
            .await;

        let client = OpenAiCompatibleClient::new(
            build_test_client(),
            format!("{}/v1", server.uri()),
            fast_policy(3),
        );

        let resp = client
            .complete(&make_retry_request())
            .await
            .expect("complete should recover");
        assert_eq!(resp.content, "hi back");
        assert_eq!(server.received_requests().await.unwrap().len(), 3);
    }

    #[tokio::test]
    async fn complete_does_not_retry_400() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(400).set_body_string("bad request"))
            .mount(&server)
            .await;

        let client = OpenAiCompatibleClient::new(
            build_test_client(),
            format!("{}/v1", server.uri()),
            fast_policy(3),
        );

        let err = client
            .complete(&make_retry_request())
            .await
            .expect_err("400 should be permanent");
        let msg = format!("{err}");
        assert!(msg.contains("400"), "expected 400 in error: {msg}");
        assert_eq!(server.received_requests().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn complete_stream_retries_initial_send() {
        use futures_util::StreamExt;
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let server = MockServer::start().await;

        // First two POSTs to /v1/chat/completions return 503 — the initial
        // SSE send should retry them.
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(503))
            .up_to_n_times(2)
            .mount(&server)
            .await;

        // Third POST returns a minimal SSE stream with one delta and a usage chunk.
        let sse_body = "data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\n\
                        data: {\"choices\":[],\"usage\":{\"prompt_tokens\":1,\"completion_tokens\":1,\"total_tokens\":2}}\n\n\
                        data: [DONE]\n\n";
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/event-stream")
                    .set_body_string(sse_body),
            )
            .mount(&server)
            .await;

        let client = OpenAiCompatibleClient::new(
            build_test_client(),
            format!("{}/v1", server.uri()),
            fast_policy(3),
        );

        let mut stream = client
            .complete_stream(&make_retry_request())
            .await
            .expect("stream should be established after retries");

        // Drain the stream; ensure at least one Delta with text "hi" is observed.
        let mut saw_delta = false;
        while let Some(item) = stream.next().await {
            let chunk = item.expect("no stream errors");
            if let medical_core::types::StreamChunk::Delta { text } = chunk
                && text == "hi"
            {
                saw_delta = true;
            }
        }
        assert!(saw_delta, "expected to see 'hi' delta");
        assert_eq!(server.received_requests().await.unwrap().len(), 3);
    }

    #[test]
    fn maps_reasoning_delta_to_length_only() {
        for (raw, expected_len) in [
            (r#"{"choices":[{"delta":{"reasoning_content":"abc"}}]}"#, 3),
            (r#"{"choices":[{"delta":{"reasoning":"abcd"}}]}"#, 4),
            (r#"{"choices":[{"delta":{"thinking":"abcde"}}]}"#, 5),
            // Dual-aliased fields in one delta must not double-count.
            (
                r#"{"choices":[{"delta":{"reasoning_content":"abc","reasoning":"abc"}}]}"#,
                3,
            ),
        ] {
            let resp: ChatResponse = serde_json::from_str(raw).unwrap();
            let chunks = map_chat_event(&resp);
            assert_eq!(chunks.len(), 1, "raw={raw}");
            assert!(
                matches!(chunks[0], Ok(StreamChunk::ReasoningDelta { len }) if len == expected_len),
                "raw={raw}, chunks={chunks:?}"
            );
        }
    }

    #[test]
    fn maps_content_delta_and_usage() {
        let raw = r#"{"choices":[{"delta":{"content":"hi"}}],"usage":{"prompt_tokens":1,"completion_tokens":2,"total_tokens":3}}"#;
        let resp: ChatResponse = serde_json::from_str(raw).unwrap();
        let chunks = map_chat_event(&resp);
        assert_eq!(chunks.len(), 2, "usage must not synthesize Done");
        assert!(matches!(&chunks[0], Ok(StreamChunk::Delta { text }) if text == "hi"));
        assert!(matches!(&chunks[1], Ok(StreamChunk::Usage(u)) if u.completion_tokens == 2));
    }

    // oMLX's terminal usage event carries timing extras alongside the
    // standard fields; `generation_tokens_per_second` must survive the
    // mapping so recorded stats can match the server dashboard.
    #[test]
    fn maps_omlx_usage_extras() {
        let raw = r#"{"choices":[],"usage":{"prompt_tokens":22,"completion_tokens":120,"total_tokens":142,"input_tokens":22,"output_tokens":120,"time_to_first_token":0.75,"total_time":1.96,"prompt_eval_duration":0.75,"generation_duration":1.21,"prompt_tokens_per_second":29.23,"generation_tokens_per_second":99.34}}"#;
        let resp: ChatResponse = serde_json::from_str(raw).unwrap();
        let chunks = map_chat_event(&resp);
        assert_eq!(chunks.len(), 1);
        assert!(matches!(
            &chunks[0],
            Ok(StreamChunk::Usage(u)) if u.completion_tokens == 120
                && u.decode_tokens_per_second == Some(99.34)
        ));
    }

    /// Field-reported oMLX listing: the OCR model, the clinical chat model,
    /// and an STT model sit side by side. A server that TYPES an entry as
    /// non-chat (speech, embeddings, reranking, image, …) is obeyed and the
    /// entry is dropped; `vlm` / `llm` / untyped entries stay, because the
    /// OCR model is typed `vlm` exactly like the chat model and must remain
    /// selectable as the OCR / Vision override.
    #[tokio::test]
    async fn list_models_drops_entries_typed_as_non_chat_models() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "object": "list",
                "data": [
                    { "id": "GLM-OCR-bf16", "object": "model", "owned_by": "omlx", "model_type": "vlm", "max_model_len": 16384 },
                    { "id": "Qwen4-35B-A3B-oQ4e-mtp", "object": "model", "owned_by": "omlx", "model_type": "vlm", "max_model_len": 131072 },
                    { "id": "mlx-community--parakeet-tdt-0.6b-v2", "object": "model", "owned_by": "omlx", "model_type": "audio_stt", "max_model_len": 131072 },
                    { "id": "nomic-embed-text", "model_type": "embedding" },
                    { "id": "bge-reranker-v2-m3", "model_type": "Reranker" },
                    { "id": "Kokoro-82M", "model_type": "tts" },
                    { "id": "sdxl", "model_type": "image" },
                    { "id": "flux", "model_type": "diffusion" },
                    { "id": "silero", "model_type": "audio" },
                    { "id": "x-asr", "model_type": "ASR" },
                    { "id": "x-stt", "model_type": "stt" },
                    { "id": "llama3:8b", "owned_by": "meta" },
                    { "id": "qwen3", "model_type": "llm" },
                    { "id": "gemma", "model_type": "chat" },
                    { "id": "tiny", "model_type": "text" },
                ]
            })))
            .mount(&server)
            .await;

        let client = OpenAiCompatibleClient::new(
            build_test_client(),
            format!("{}/v1", server.uri()),
            fast_policy(0),
        );
        let ids = client.list_models().await.expect("list models");
        assert_eq!(
            ids,
            [
                "GLM-OCR-bf16",
                "Qwen4-35B-A3B-oQ4e-mtp",
                "gemma",
                "llama3:8b",
                "qwen3",
                "tiny",
            ]
        );
    }

    #[tokio::test]
    async fn complete_propagates_body_read_timeout_instead_of_json_parse_error() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut req_buf = [0u8; 4096];
            let _ = socket.read(&mut req_buf).await;
            // Send 200 headers promising a 100-byte body, then stall so the
            // client's total timeout fires inside `response.text().await`.
            let _ = socket
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 100\r\n\r\n{\"id\":\"partial")
                .await;
            tokio::time::sleep(Duration::from_secs(2)).await;
        });

        let http = reqwest::Client::builder()
            .timeout(Duration::from_millis(150))
            .build()
            .unwrap();
        let client = OpenAiCompatibleClient::new(http, format!("http://{addr}/v1"), fast_policy(0));

        let err = client
            .complete(&make_retry_request())
            .await
            .expect_err("mid-body timeout must fail");
        let msg = format!("{err}");
        assert!(
            msg.contains("timed out"),
            "expected actionable timeout error, got: {msg}"
        );
        assert!(
            !msg.contains("JSON parse error"),
            "body-read timeout must not be masked as JSON parse error: {msg}"
        );
        server.abort();
    }

    #[tokio::test]
    async fn http_error_redacts_raw_body_and_extracts_only_safe_error_identifiers() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(400).set_body_json(serde_json::json!({
                "error": {
                    "type": "invalid_request_error",
                    "code": "model_not_found",
                    "message": "Patient Jane Doe metformin 500mg prompt echo"
                }
            })))
            .expect(1)
            .mount(&server)
            .await;

        let client = OpenAiCompatibleClient::new(
            build_test_client(),
            format!("{}/v1", server.uri()),
            fast_policy(0),
        );
        let err = client
            .complete(&make_retry_request())
            .await
            .expect_err("400 must fail");
        let msg = err.to_string();
        assert!(msg.contains("400"), "{msg}");
        assert!(msg.contains("type=invalid_request_error"), "{msg}");
        assert!(msg.contains("code=model_not_found"), "{msg}");
        assert!(!msg.contains("Jane Doe"), "PHI message leaked: {msg}");
        assert!(!msg.contains("metformin"), "PHI message leaked: {msg}");
    }

    #[tokio::test]
    async fn complete_distinguishes_reasoning_exhaustion_from_context_window_and_uses_provider_name()
     {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        // Case 1: separate `reasoning_content` field exhausted `max_tokens`.
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "model": "qwen3:8b",
                "choices": [{
                    "message": {
                        "content": "",
                        "reasoning_content": "secret clinical thinking that hit the cap"
                    },
                    "finish_reason": "length"
                }]
            })))
            .mount(&server)
            .await;

        let client = OpenAiCompatibleClient::new_with_bearer_and_name(
            build_test_client(),
            format!("{}/v1", server.uri()),
            fast_policy(0),
            None,
            "Ollama",
        );
        let err = client
            .complete(&make_retry_request())
            .await
            .expect_err("reasoning exhaustion must error");
        let msg = err.to_string();
        assert!(msg.contains("reasoning"), "{msg}");
        assert!(msg.contains("Ollama"), "{msg}");
        assert!(!msg.contains("LM Studio"), "{msg}");
        assert!(!msg.contains("secret clinical"), "reasoning leaked: {msg}");

        // Case 2: unclosed inlined `<think>` stripped to empty with `finish_reason: "length"`.
        let server2 = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "model": "qwen3:8b",
                "choices": [{
                    "message": { "content": "<think>still reasoning when cut off" },
                    "finish_reason": "length"
                }]
            })))
            .mount(&server2)
            .await;
        let client2 = OpenAiCompatibleClient::new_with_bearer_and_name(
            build_test_client(),
            format!("{}/v1", server2.uri()),
            fast_policy(0),
            None,
            "oMLX",
        );
        let err2 = client2
            .complete(&make_retry_request())
            .await
            .expect_err("unclosed think hitting length must error");
        let msg2 = err2.to_string();
        assert!(msg2.contains("reasoning"), "{msg2}");
        assert!(msg2.contains("oMLX"), "{msg2}");

        // Case 3: genuinely empty content + no reasoning + `finish_reason: "length"` -> context window.
        let server3 = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "model": "llama3:8b",
                "choices": [{
                    "message": { "content": "" },
                    "finish_reason": "length"
                }]
            })))
            .mount(&server3)
            .await;
        let client3 = OpenAiCompatibleClient::new_with_bearer_and_name(
            build_test_client(),
            format!("{}/v1", server3.uri()),
            fast_policy(0),
            None,
            "Ollama",
        );
        let err3 = client3
            .complete(&make_retry_request())
            .await
            .expect_err("context window exhaustion must error");
        let msg3 = err3.to_string();
        assert!(msg3.contains("context window exceeded"), "{msg3}");
        assert!(msg3.contains("Ollama"), "{msg3}");
        assert!(!msg3.contains("LM Studio"), "{msg3}");
    }

    #[tokio::test]
    async fn complete_honors_per_request_timeout_override() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_secs(2)))
            .mount(&server)
            .await;

        let client = OpenAiCompatibleClient::new(
            build_test_client(), // client-level timeout is 5 s
            format!("{}/v1", server.uri()),
            fast_policy(0),
        );
        let mut req = make_retry_request();
        req.timeout = Some(Duration::from_millis(150));

        let started = std::time::Instant::now();
        let err = client
            .complete(&req)
            .await
            .expect_err("per-request timeout must trigger before client timeout");
        assert!(err.to_string().contains("timed out"), "{err}");
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "per-request timeout did not override client timeout: {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn maps_finish_reason_chunk_in_order() {
        let raw = r#"{"choices":[{"delta":{"content":"tail"},"finish_reason":"length"}],"usage":{"prompt_tokens":10,"completion_tokens":4096,"total_tokens":4106}}"#;
        let resp: ChatResponse = serde_json::from_str(raw).unwrap();
        let chunks = map_chat_event(&resp);
        assert_eq!(chunks.len(), 3);
        assert!(matches!(&chunks[0], Ok(StreamChunk::Delta { text }) if text == "tail"));
        assert!(
            matches!(&chunks[1], Ok(StreamChunk::FinishReason { reason }) if reason == "length")
        );
        assert!(matches!(&chunks[2], Ok(StreamChunk::Usage(u)) if u.completion_tokens == 4096));
    }

    #[tokio::test]
    async fn sse_done_vs_intermediate_usage_vs_unexpected_eof() {
        use futures_util::StreamExt;
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        // 1. Intermediate running `usage` frame must NOT emit `Done` or truncate
        //    subsequent deltas; `data: [DONE]` emits the single `StreamChunk::Done`.
        let server = MockServer::start().await;
        let sse_body = "\
data: {\"choices\":[{\"delta\":{\"content\":\"Hello \"}}],\"usage\":{\"prompt_tokens\":5,\"completion_tokens\":1,\"total_tokens\":6}}\n\n\
data: {\"choices\":[{\"delta\":{\"content\":\"world\"},\"finish_reason\":\"stop\"}]}\n\n\
data: {\"choices\":[],\"usage\":{\"prompt_tokens\":5,\"completion_tokens\":2,\"total_tokens\":7}}\n\n\
data: [DONE]\n\n";
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/event-stream")
                    .set_body_string(sse_body),
            )
            .mount(&server)
            .await;

        let client = OpenAiCompatibleClient::new(
            build_test_client(),
            format!("{}/v1", server.uri()),
            fast_policy(0),
        );
        let chunks: Vec<StreamChunk> = client
            .complete_stream(&make_retry_request())
            .await
            .expect("stream")
            .collect::<Vec<_>>()
            .await
            .into_iter()
            .map(|r| r.expect("ok chunk"))
            .collect();

        let text: String = chunks
            .iter()
            .filter_map(|c| match c {
                StreamChunk::Delta { text } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(text, "Hello world");
        assert_eq!(
            chunks
                .iter()
                .filter(|c| matches!(c, StreamChunk::Done))
                .count(),
            1
        );
        assert!(matches!(chunks.last(), Some(StreamChunk::Done)));

        // 2. Abrupt EOF without `data: [DONE]` must NOT emit `StreamChunk::Done`.
        let server_eof = MockServer::start().await;
        let eof_body = "data: {\"choices\":[{\"delta\":{\"content\":\"partial\"}}]}\n\n";
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/event-stream")
                    .set_body_string(eof_body),
            )
            .mount(&server_eof)
            .await;
        let client_eof = OpenAiCompatibleClient::new(
            build_test_client(),
            format!("{}/v1", server_eof.uri()),
            fast_policy(0),
        );
        let eof_chunks: Vec<StreamChunk> = client_eof
            .complete_stream(&make_retry_request())
            .await
            .expect("stream")
            .collect::<Vec<_>>()
            .await
            .into_iter()
            .map(|r| r.expect("ok chunk"))
            .collect();
        assert!(
            !eof_chunks.iter().any(|c| matches!(c, StreamChunk::Done)),
            "EOF without [DONE] must not synthesize Done: {eof_chunks:?}"
        );
    }

    #[tokio::test]
    async fn json_parse_errors_never_echo_unexpected_string_phi() {
        use futures_util::StreamExt;
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        // `usage` expects an object, receiving a PHI string triggers `Unexpected::Str(...)`
        // whose `serde_json::Error` Display would echo the raw string.
        let phi_payload = r#"{"choices":[],"usage":"Patient Jane Doe takes metformin 500mg"}"#;

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_string(phi_payload))
            .mount(&server)
            .await;

        let client = OpenAiCompatibleClient::new(
            build_test_client(),
            format!("{}/v1", server.uri()),
            fast_policy(0),
        );
        let err = client
            .complete(&make_retry_request())
            .await
            .expect_err("type mismatch must fail");
        let msg = err.to_string();
        assert!(!msg.contains("Jane Doe"), "PHI leaked into error: {msg}");
        assert!(!msg.contains("metformin"), "PHI leaked into error: {msg}");

        // Same check on malformed SSE stream event.
        let server_sse = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/event-stream")
                    .set_body_string(format!("data: {phi_payload}\n\n")),
            )
            .mount(&server_sse)
            .await;
        let client_sse = OpenAiCompatibleClient::new(
            build_test_client(),
            format!("{}/v1", server_sse.uri()),
            fast_policy(0),
        );
        let mut stream = client_sse
            .complete_stream(&make_retry_request())
            .await
            .expect("stream");
        let sse_err = stream
            .next()
            .await
            .expect("error item")
            .expect_err("malformed SSE must fail");
        let sse_msg = sse_err.to_string();
        assert!(
            !sse_msg.contains("Jane Doe") && !sse_msg.contains("metformin"),
            "PHI leaked into SSE error: {sse_msg}"
        );
    }

    #[tokio::test]
    async fn complete_with_tools_classifies_mid_body_timeout_and_length_exhaustion_and_malformed_args()
     {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        // 1. Mid-body timeout surfaces actionable timeout message (not opaque json decode).
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server_task = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut req_buf = [0u8; 4096];
            let _ = socket.read(&mut req_buf).await;
            let _ = socket
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 100\r\n\r\n{\"id\":\"partial")
                .await;
            tokio::time::sleep(Duration::from_secs(2)).await;
        });
        let http = reqwest::Client::builder()
            .timeout(Duration::from_millis(150))
            .build()
            .unwrap();
        let client = OpenAiCompatibleClient::new(http, format!("http://{addr}/v1"), fast_policy(0));
        let err = client
            .complete_with_tools(&make_retry_request(), vec![])
            .await
            .expect_err("mid-body timeout must fail");
        assert!(err.to_string().contains("timed out"), "{err}");
        server_task.abort();

        // 2. Empty content + no tool calls + finish_reason="length" errors cleanly.
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "model": "qwen3:8b",
                "choices": [{
                    "message": { "content": "", "reasoning_content": "thinking..." },
                    "finish_reason": "length"
                }]
            })))
            .mount(&server)
            .await;
        let client2 = OpenAiCompatibleClient::new_with_bearer_and_name(
            build_test_client(),
            format!("{}/v1", server.uri()),
            fast_policy(0),
            None,
            "Ollama",
        );
        let err2 = client2
            .complete_with_tools(&make_retry_request(), vec![])
            .await
            .expect_err("reasoning exhaustion must error");
        assert!(err2.to_string().contains("reasoning"), "{err2}");

        // 3. Malformed tool-call JSON produces structured sentinel without echoing raw args.
        let server3 = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "model": "llama3",
                "choices": [{
                    "message": {
                        "content": null,
                        "tool_calls": [{
                            "id": "call_bad_1",
                            "type": "function",
                            "function": {
                                "name": "search_icd_codes",
                                "arguments": "{\"query\": \"Patient Jane Doe"
                            }
                        }]
                    },
                    "finish_reason": "tool_calls"
                }]
            })))
            .mount(&server3)
            .await;
        let client3 = OpenAiCompatibleClient::new(
            build_test_client(),
            format!("{}/v1", server3.uri()),
            fast_policy(0),
        );
        let resp3 = client3
            .complete_with_tools(&make_retry_request(), vec![])
            .await
            .expect("response parses with sentinel");
        assert_eq!(resp3.tool_calls.len(), 1);
        let err_msg = resp3.tool_calls[0]
            .arguments
            .get("__malformed_json_error")
            .and_then(|v| v.as_str())
            .expect("malformed JSON sentinel present");
        assert!(err_msg.contains("Invalid JSON"), "{err_msg}");
        assert!(!err_msg.contains("Jane Doe"), "raw PHI leaked: {err_msg}");
    }

    #[tokio::test]
    async fn list_models_with_timeout_bounds_hanging_server() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_secs(5)))
            .mount(&server)
            .await;

        // Client timeout is generous (30 s), but list_models_with_timeout must
        // override it so discovery cannot inherit the 15-minute completion cap.
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .build()
            .unwrap();
        let client =
            OpenAiCompatibleClient::new(http, format!("{}/v1", server.uri()), fast_policy(2));

        let started = std::time::Instant::now();
        let err = client
            .list_models_with_timeout(Duration::from_millis(150))
            .await
            .expect_err("hanging /models must time out");
        assert!(err.to_string().contains("timed out"), "{err}");
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "list_models did not honor per-request timeout: {:?}",
            started.elapsed()
        );
    }

    #[tokio::test]
    async fn complete_stream_times_out_when_response_headers_stall() {
        use tokio::io::AsyncReadExt;
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut req_buf = [0u8; 4096];
            let _ = socket.read(&mut req_buf).await;
            // Accept TCP and read request, but never send HTTP response headers.
            tokio::time::sleep(Duration::from_secs(10)).await;
        });

        let client = OpenAiCompatibleClient::new(
            build_test_client(),
            format!("http://{addr}/v1"),
            fast_policy(0),
        );
        let mut req = make_retry_request();
        req.timeout = Some(Duration::from_millis(150));

        let started = std::time::Instant::now();
        let err = match client.complete_stream(&req).await {
            Ok(_) => panic!("stalled SSE headers must time out"),
            Err(e) => e,
        };
        assert!(err.to_string().contains("timed out"), "{err}");
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "complete_stream header wait was not bounded separately from 1h total timeout: {:?}",
            started.elapsed()
        );
        server.abort();
    }
}
