//! Private serde types for the OpenAI chat-completions wire protocol.
//!
//! These types model the JSON shapes exchanged with Ollama and LM Studio.
//! They are `pub(super)` — not part of the crate's public API. Core types
//! ([`CompletionRequest`], [`CompletionResponse`]) are converted to/from
//! these wire types by [`OpenAiCompatibleClient`].
//!
//! # Type inventory
//!
//! **Request types (serialized):**
//! - [`ChatRequest`] — top-level chat completion request body
//! - [`ChatMessage`] — a single message in the conversation
//! - [`StreamOptions`] — `include_usage: true` for streaming requests
//! - [`ApiTool`] / [`ApiToolDef`] — tool definitions sent to the model
//! - [`ApiToolCall`] / [`ApiFunction`] — tool call references in messages
//!
//! **Response types (deserialized):**
//! - [`ChatResponse`] — top-level chat completion response
//! - [`ChatChoice`] — a single completion choice (message or delta)
//! - [`ChatResponseMessage`] — full message in non-streaming responses
//! - [`ChatDelta`] — incremental delta in streaming responses
//! - [`ApiToolCallDelta`] / [`ApiFunctionDelta`] — partial tool call deltas
//! - [`ApiUsage`] — token usage statistics
//! - [`ModelsListResponse`] / [`ApiModelEntry`] — model enumeration response
//!
//! Many fields are deserialized for completeness even when never read on our
//! side (e.g. `ApiToolCallDelta::index`); the blanket `dead_code` allow keeps
//! that explicit-schema discipline without forcing per-field annotations.
//!
//! [`CompletionRequest`]: medical_core::types::CompletionRequest
//! [`CompletionResponse`]: medical_core::types::CompletionResponse
//! [`OpenAiCompatibleClient`]: super::OpenAiCompatibleClient

#![allow(dead_code)]

use serde::{Deserialize, Serialize};

#[derive(Debug, Serialize)]
pub(super) struct ChatRequest {
    pub model: String,
    pub messages: Vec<ChatMessage>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stream: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tools: Option<Vec<ApiTool>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stream_options: Option<StreamOptions>,
    /// Reasoning/"thinking" effort hint (e.g. `"none"` disables thinking on
    /// Ollama). Honored by Ollama's OpenAI-compatible endpoint; silently
    /// dropped by LM Studio (as of 0.4.16+). Never serialized when `None`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,
}

#[derive(Debug, Serialize)]
pub(super) struct StreamOptions {
    pub include_usage: bool,
}

#[derive(Debug, Serialize, Deserialize)]
pub(super) struct ChatMessage {
    pub role: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_calls: Option<Vec<ApiToolCall>>,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub(super) struct ApiToolCall {
    pub id: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub function: ApiFunction,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub(super) struct ApiFunction {
    pub name: String,
    pub arguments: String,
}

#[derive(Debug, Deserialize, Clone)]
pub(super) struct ApiToolCallDelta {
    pub index: Option<usize>,
    pub id: Option<String>,
    #[serde(rename = "type")]
    pub kind: Option<String>,
    pub function: Option<ApiFunctionDelta>,
}

#[derive(Debug, Deserialize, Clone)]
pub(super) struct ApiFunctionDelta {
    pub name: Option<String>,
    pub arguments: Option<String>,
}

#[derive(Debug, Serialize)]
pub(super) struct ApiTool {
    #[serde(rename = "type")]
    pub kind: String,
    pub function: ApiToolDef,
}

#[derive(Debug, Serialize)]
pub(super) struct ApiToolDef {
    pub name: String,
    pub description: String,
    pub parameters: serde_json::Value,
}

#[derive(Debug, Deserialize)]
pub(super) struct ChatResponse {
    pub model: Option<String>,
    /// `#[serde(default)]`: SSE servers may emit `data:` frames without a
    /// `choices` member at all (keep-alive/usage-only events). A missing
    /// field means "no deltas this frame" — deserializing it as an empty
    /// vec lets the stream skip the frame instead of failing the parse
    /// (which would kill the whole stream mid-generation).
    #[serde(default)]
    pub choices: Vec<ChatChoice>,
    pub usage: Option<ApiUsage>,
}

#[derive(Debug, Deserialize)]
pub(super) struct ChatChoice {
    pub message: Option<ChatResponseMessage>,
    pub delta: Option<ChatDelta>,
    pub finish_reason: Option<String>,
}

#[derive(Debug, Deserialize)]
pub(super) struct ChatResponseMessage {
    pub content: Option<String>,
    /// Reasoning/"thinking" content returned in a separate field on
    /// non-streaming responses (LM Studio, vLLM, oMLX, llama.cpp). Used ONLY
    /// to detect whether tokens were spent on reasoning — never logged or
    /// returned (PHI constraint).
    #[serde(default)]
    pub reasoning_content: Option<String>,
    /// Alternate non-streaming reasoning field (Ollama `/v1/chat/completions`).
    #[serde(default)]
    pub reasoning: Option<String>,
    /// Alternate non-streaming reasoning field (Ollama-compatible proxies).
    #[serde(default)]
    pub thinking: Option<String>,
    pub tool_calls: Option<Vec<ApiToolCall>>,
}

impl ChatResponseMessage {
    /// Byte length of the first populated reasoning field (0 if none).
    /// Reasoning text itself never leaves this module (PHI constraint).
    pub(super) fn reasoning_len(&self) -> usize {
        self.reasoning_content
            .as_deref()
            .filter(|s| !s.is_empty())
            .or_else(|| self.reasoning.as_deref().filter(|s| !s.is_empty()))
            .or_else(|| self.thinking.as_deref().filter(|s| !s.is_empty()))
            .map(str::len)
            .unwrap_or(0)
    }
}

#[derive(Debug, Deserialize)]
pub(super) struct ChatDelta {
    pub content: Option<String>,
    /// Reasoning/"thinking" delta (LM Studio, oMLX, vLLM, llama.cpp). Used
    /// ONLY to compute a length for progress counting — never surfaced as text.
    #[serde(default)]
    pub reasoning_content: Option<String>,
    /// Alternate reasoning field emitted by Ollama (`/v1/chat/completions`)
    /// and newer OpenAI-compatible servers. Same length-only rule as
    /// `reasoning_content`.
    #[serde(default)]
    pub reasoning: Option<String>,
    /// Alternate reasoning field emitted by some Ollama-compatible proxies.
    /// Same length-only rule as `reasoning_content`.
    #[serde(default)]
    pub thinking: Option<String>,
    pub tool_calls: Option<Vec<ApiToolCallDelta>>,
}

#[derive(Debug, Deserialize, Clone)]
pub(super) struct ApiUsage {
    pub prompt_tokens: u32,
    pub completion_tokens: u32,
    pub total_tokens: u32,
    /// Decode-phase throughput in tokens/second, reported by some servers
    /// (oMLX's usage event carries `generation_tokens_per_second`). Absent
    /// on Ollama/LM Studio.
    #[serde(default)]
    pub generation_tokens_per_second: Option<f64>,
}

#[derive(Debug, Deserialize)]
pub(super) struct ModelsListResponse {
    pub data: Vec<ApiModelEntry>,
}

#[derive(Debug, Deserialize)]
pub(super) struct ApiModelEntry {
    pub id: String,
    #[serde(default)]
    pub owned_by: Option<String>,
    /// How the server classifies the model (oMLX: `"llm"`, `"vlm"`,
    /// `"audio_stt"`, …). Ollama and LM Studio omit it, so it is optional —
    /// an untyped entry is treated as a chat model.
    #[serde(default)]
    pub model_type: Option<String>,
}

/// Whether a `/models` entry can be used for chat generation.
///
/// Delegates to [`medical_core::types::ai::is_chat_model_type`] so
/// `crates/ai-providers` and `crates/sharing` share one source of truth.
pub(super) fn is_chat_model_type(model_type: Option<&str>) -> bool {
    medical_core::types::ai::is_chat_model_type(model_type)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deserialize_non_streaming_response() {
        // A typical Ollama/LM Studio non-streaming chat completion response.
        let json = serde_json::json!({
            "model": "llama3:8b",
            "choices": [{
                "message": {
                    "content": "Hello, world!",
                    "tool_calls": null
                },
                "delta": null,
                "finish_reason": "stop"
            }],
            "usage": {
                "prompt_tokens": 10,
                "completion_tokens": 3,
                "total_tokens": 13
            }
        });
        let resp: ChatResponse = serde_json::from_value(json).expect("must deserialize");
        assert_eq!(resp.model.as_deref(), Some("llama3:8b"));
        assert_eq!(resp.choices.len(), 1);
        let msg = resp.choices[0].message.as_ref().expect("message present");
        assert_eq!(msg.content.as_deref(), Some("Hello, world!"));
        assert_eq!(resp.choices[0].finish_reason.as_deref(), Some("stop"));
        let usage = resp.usage.expect("usage present");
        assert_eq!(usage.total_tokens, 13);
    }

    #[test]
    fn deserialize_streaming_delta() {
        // A single SSE delta chunk from a streaming response.
        let json = serde_json::json!({
            "model": "llama3:8b",
            "choices": [{
                "message": null,
                "delta": {
                    "content": "Hello",
                    "tool_calls": null
                },
                "finish_reason": null
            }],
            "usage": null
        });
        let resp: ChatResponse = serde_json::from_value(json).expect("must deserialize");
        let delta = resp.choices[0].delta.as_ref().expect("delta present");
        assert_eq!(delta.content.as_deref(), Some("Hello"));
        assert!(resp.usage.is_none());
    }

    #[test]
    fn deserialize_streaming_reasoning_delta() {
        let raw = r#"{"choices":[{"delta":{"reasoning_content":"thinking hard"}}]}"#;
        let resp: ChatResponse = serde_json::from_str(raw).expect("parse");
        let delta = resp.choices[0].delta.as_ref().expect("delta present");
        assert_eq!(delta.reasoning_content.as_deref(), Some("thinking hard"));
        assert_eq!(delta.content, None);

        // Ollama `/v1/chat/completions` and newer OpenAI-compat servers emit `delta.reasoning`.
        let raw_ollama = r#"{"choices":[{"delta":{"reasoning":"ollama thinking"}}]}"#;
        let resp_ollama: ChatResponse = serde_json::from_str(raw_ollama).expect("parse");
        let delta_ollama = resp_ollama.choices[0].delta.as_ref().expect("delta");
        assert_eq!(delta_ollama.reasoning.as_deref(), Some("ollama thinking"));
        assert_eq!(delta_ollama.reasoning_content, None);

        // Some Ollama-compatible proxies emit `delta.thinking`.
        let raw_thinking = r#"{"choices":[{"delta":{"thinking":"proxy thinking"}}]}"#;
        let resp_thinking: ChatResponse = serde_json::from_str(raw_thinking).expect("parse");
        let delta_thinking = resp_thinking.choices[0].delta.as_ref().expect("delta");
        assert_eq!(delta_thinking.thinking.as_deref(), Some("proxy thinking"));
    }

    #[test]
    fn deserialize_tool_call_delta() {
        // A streaming chunk with a partial tool call delta.
        let json = serde_json::json!({
            "model": "llama3:8b",
            "choices": [{
                "delta": {
                    "content": null,
                    "tool_calls": [{
                        "index": 0,
                        "id": "call_abc123",
                        "type": "function",
                        "function": {
                            "name": "search_icd_codes",
                            "arguments": "{\"query\":\"hype"
                        }
                    }]
                }
            }],
            "usage": null
        });
        let resp: ChatResponse = serde_json::from_value(json).expect("must deserialize");
        let delta = resp.choices[0].delta.as_ref().expect("delta present");
        let tc = delta.tool_calls.as_ref().expect("tool_calls present");
        assert_eq!(tc.len(), 1);
        assert_eq!(tc[0].id.as_deref(), Some("call_abc123"));
        let func = tc[0].function.as_ref().expect("function present");
        assert!(func.arguments.as_deref().unwrap().starts_with("{\"query"));
    }

    #[test]
    fn deserialize_empty_content_field() {
        // Some providers send content: null instead of omitting it.
        let json = serde_json::json!({
            "model": "llama3:8b",
            "choices": [{
                "message": { "content": null },
                "finish_reason": "stop"
            }],
            "usage": null
        });
        let resp: ChatResponse = serde_json::from_value(json).expect("must deserialize");
        assert!(resp.choices[0].message.as_ref().unwrap().content.is_none());
    }

    #[test]
    fn deserialize_models_list() {
        let json = serde_json::json!({
            "data": [
                { "id": "llama3:8b", "owned_by": "meta" },
                { "id": "qwen2.5:7b" }
            ]
        });
        let resp: ModelsListResponse = serde_json::from_value(json).expect("must deserialize");
        assert_eq!(resp.data.len(), 2);
        assert_eq!(resp.data[0].owned_by.as_deref(), Some("meta"));
        assert_eq!(resp.data[1].owned_by, None); // #[serde(default)]
    }

    /// oMLX types every entry (`model_type`); Ollama and LM Studio omit the
    /// field. It must stay optional so the untyped listings still parse.
    #[test]
    fn deserialize_models_list_carries_optional_model_type() {
        let json = serde_json::json!({
            "object": "list",
            "data": [
                { "id": "GLM-OCR-bf16", "object": "model", "owned_by": "omlx", "model_type": "vlm", "max_model_len": 16384 },
                { "id": "mlx-community--parakeet-tdt-0.6b-v2", "model_type": "audio_stt" },
                { "id": "llama3:8b", "owned_by": "meta" }
            ]
        });
        let resp: ModelsListResponse = serde_json::from_value(json).expect("must deserialize");
        assert_eq!(resp.data[0].model_type.as_deref(), Some("vlm"));
        assert_eq!(resp.data[1].model_type.as_deref(), Some("audio_stt"));
        assert_eq!(resp.data[2].model_type, None, "untyped listings must parse");
    }

    #[test]
    fn chat_model_types_keep_chat_vision_and_untyped_entries() {
        for kept in [None, Some("llm"), Some("VLM"), Some("chat"), Some("Text")] {
            assert!(is_chat_model_type(kept), "{kept:?} must be kept");
        }
        for dropped in [
            "audio_stt",
            "STT",
            "asr",
            "TTS",
            "audio",
            "embedding",
            "Embeddings",
            "rerank",
            "reranker",
            "image",
            "diffusion",
        ] {
            assert!(
                !is_chat_model_type(Some(dropped)),
                "{dropped} must be dropped"
            );
        }
    }

    #[test]
    fn deserialize_usage_with_omlx_timing_extras() {
        // Shape captured from a live oMLX stream: the standard usage fields
        // plus server-specific timing metrics. Unknown extras are ignored;
        // `generation_tokens_per_second` is kept (decode-phase throughput).
        let json = serde_json::json!({
            "prompt_tokens": 22,
            "completion_tokens": 120,
            "total_tokens": 142,
            "input_tokens": 22,
            "output_tokens": 120,
            "prompt_tokens_details": { "cached_tokens": 0 },
            "time_to_first_token": 0.75,
            "total_time": 1.96,
            "prompt_eval_duration": 0.75,
            "generation_duration": 1.21,
            "prompt_tokens_per_second": 29.23,
            "generation_tokens_per_second": 99.34
        });
        let u: ApiUsage = serde_json::from_value(json).expect("must deserialize");
        assert_eq!(u.prompt_tokens, 22);
        assert_eq!(u.completion_tokens, 120);
        assert_eq!(u.generation_tokens_per_second, Some(99.34));
    }

    #[test]
    fn deserialize_frame_without_choices() {
        // An SSE frame with no `choices` member at all (keep-alive /
        // usage-only events) must parse — a missing field means "no deltas
        // this frame", not a malformed stream.
        let raw = r#"{"model":"llama3:8b","usage":null}"#;
        let resp: ChatResponse = serde_json::from_str(raw).expect("parse");
        assert!(
            resp.choices.is_empty(),
            "missing choices must default to an empty vec"
        );

        // And the usage-only frame shape some servers send between deltas.
        let raw = r#"{"usage":{"prompt_tokens":1,"completion_tokens":2,"total_tokens":3}}"#;
        let resp: ChatResponse = serde_json::from_str(raw).expect("parse");
        assert!(resp.choices.is_empty());
        assert_eq!(resp.usage.expect("usage present").total_tokens, 3);
    }

    #[test]
    fn deserialize_usage_without_extras() {
        // Ollama / LM Studio shape: no timing fields at all.
        let json = serde_json::json!({
            "prompt_tokens": 1,
            "completion_tokens": 2,
            "total_tokens": 3
        });
        let u: ApiUsage = serde_json::from_value(json).expect("must deserialize");
        assert_eq!(u.generation_tokens_per_second, None);
    }
}
