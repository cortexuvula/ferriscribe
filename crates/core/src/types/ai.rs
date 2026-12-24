//! AI completion types — requests, responses, messages, and streaming.

use serde::{Deserialize, Serialize};

/// Metadata about an available AI model.
///
/// Returned by [`AiProvider::available_models`](crate::traits::AiProvider::available_models).
/// Only real, server-derived data lives here — per-model capability flags
/// (tool support, streaming, context window) were removed in 2026-09:
/// every provider fabricated them and no consumer ever read them.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelInfo {
    /// Provider-specific model identifier (e.g. `"llama3:8b"`).
    pub id: String,
    /// Human-readable model name for display.
    pub name: String,
    /// Canonical provider name (e.g. `"ollama"`, `"lmstudio"`).
    pub provider: String,
}

/// The `reasoning_effort` value that disables the reasoning/"thinking"
/// phase on servers that honor the parameter (Ollama's OpenAI-compatible
/// endpoint accepts `"none"`; allowlist `minimal|low|…|none`).
///
/// This is a shared WIRE CONTRACT, not a local convention: request
/// builders opt out of thinking by setting exactly this value, and
/// `LocalOpenAiProvider::apply_thinking_control` matches on it to fire
/// the per-request thinking control (the prefill variants need that
/// match — their servers drop the parameter itself). The value is
/// server-mandated; changing it is a provider-compat change, not a
/// rename.
pub const REASONING_EFFORT_DISABLE: &str = "none";

/// Model types that describe anything but a chat model — speech, embeddings,
/// reranking, images. Matched case-insensitively by [`is_chat_model_type`].
pub const NON_CHAT_MODEL_TYPES: [&str; 11] = [
    "audio_stt",
    "stt",
    "asr",
    "tts",
    "audio",
    "embedding",
    "embeddings",
    "rerank",
    "reranker",
    "image",
    "diffusion",
];

/// Whether a `/v1/models` entry can be used for chat generation: `false` only
/// for an explicitly non-chat `model_type`. `llm`, `vlm`, `chat`, `text`, and
/// an absent type all pass — a vision model may well be the clinical model
/// (and an OCR model typed `vlm` must stay listed for the OCR override), so
/// the type is only trusted when it rules generation out.
///
/// Single source of truth shared by `crates/ai-providers` and `crates/sharing`.
pub fn is_chat_model_type(model_type: Option<&str>) -> bool {
    !model_type.is_some_and(|t| {
        NON_CHAT_MODEL_TYPES
            .iter()
            .any(|non_chat| non_chat.eq_ignore_ascii_case(t.trim()))
    })
}

/// Id tokens that mark a model as dedicated to OCR (optical character
/// recognition). Subset of [`SPECIALIZED_MODEL_TOKENS`] so every OCR-tagged
/// model is consistently excluded from default clinical-note selection.
pub const OCR_MODEL_TOKENS: [&str; 1] = ["ocr"];

/// Whether `id` carries an explicit OCR token (e.g. `"GLM-OCR-bf16"`,
/// `"glm-ocr:latest"`, `"deepseek_ocr"`).
///
/// Uses the same ASCII-alphanumeric token-boundary splitting as
/// [`is_specialized_model`] (split on `!is_ascii_alphanumeric()` first, fold
/// ASCII case after) so substrings like `"xocrx-8b"` never false-positive.
///
/// Single source of truth shared by `crates/ai-providers` and `crates/sharing`.
pub fn is_ocr_model(id: &str) -> bool {
    id.split(|c: char| !c.is_ascii_alphanumeric()).any(|token| {
        OCR_MODEL_TOKENS
            .iter()
            .any(|t| t.eq_ignore_ascii_case(token))
    })
}

/// Id tokens that mark a model as built for a specialized task — OCR,
/// embeddings, reranking, speech-to-text / TTS, safety classification —
/// rather than chat generation. The trailing group names embedding-only
/// families whose ids carry no task word (`minilm`, `embeddinggemma`, `bge`,
/// `e5`, `gte`; `mxbai-embed` and `snowflake-arctic-embed` already carry
/// `embed`) — untyped listings offer them next to the chat models.
///
/// Mirrored by `SPECIALIZED_MODEL_TOKENS` in
/// `src/lib/utils/modelOverrides.ts` (a test pins the two lists together):
/// the pair flow and Settings → Models must agree on which ids can generate
/// clinical notes.
pub const SPECIALIZED_MODEL_TOKENS: [&str; 20] = [
    "ocr",
    "embed",
    "embedding",
    "rerank",
    "reranker",
    "whisper",
    "parakeet",
    "tts",
    "stt",
    "asr",
    "transcribe",
    "diarize",
    "vad",
    "guard",
    "moderation",
    "minilm",
    "embeddinggemma",
    "bge",
    "e5",
    "gte",
];

/// Whether `id` names a specialized (non-generation) model: one of
/// [`SPECIALIZED_MODEL_TOKENS`] appears as a whole id token, i.e. separated
/// from its neighbours by a non-alphanumeric character (`-`, `_`, `.`, `:`,
/// `/`). Case-insensitive.
///
/// Token boundaries matter: a token merely contained in a longer word does
/// not match, so ordinary chat model ids are never flagged. A model a
/// server explicitly types as non-chat is already excluded upstream by
/// `OpenAiCompatibleClient::list_models`; this catches the models the type
/// cannot — an OCR model an inference server reports as a plain `vlm`.
///
/// Tokenization order is part of the contract with the TypeScript mirror
/// (`isSpecializedModelId`): split on non-ASCII-alphanumeric characters
/// FIRST, fold ASCII case AFTER. Every Unicode letter is a separator here;
/// the mirror must not lowercase before splitting, because JS folds some
/// Unicode letters (U+212A `K`) into ASCII and would join tokens this side
/// keeps apart. A shared parity table pins both.
pub fn is_specialized_model(id: &str) -> bool {
    id.split(|c: char| !c.is_ascii_alphanumeric()).any(|token| {
        SPECIALIZED_MODEL_TOKENS
            .iter()
            .any(|t| t.eq_ignore_ascii_case(token))
    })
}

/// A request to generate a chat completion.
///
/// Passed to [`AiProvider::complete`](crate::traits::AiProvider::complete)
/// and related methods. The `system_prompt` field, if present, is
/// prepended as a system-role message.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CompletionRequest {
    /// Model identifier to use (must match a [`ModelInfo::id`]).
    pub model: String,
    /// Conversation messages in order.
    pub messages: Vec<Message>,
    /// Sampling temperature override (provider default if `None`).
    pub temperature: Option<f32>,
    /// Maximum tokens to generate (provider default if `None`).
    pub max_tokens: Option<u32>,
    /// System prompt prepended to the conversation.
    pub system_prompt: Option<String>,
    /// Reasoning/"thinking" effort hint for providers that support it
    /// (e.g. [`REASONING_EFFORT_DISABLE`], `"low"`, `"medium"`, `"high"`
    /// on Ollama's OpenAI-compatible endpoint, where `"none"` disables
    /// the thinking phase). `None` leaves the model's default behavior
    /// unchanged. Providers that ignore the parameter (LM Studio as of
    /// 0.4.16+) silently drop it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,
    /// Optional per-request wall-clock timeout override (not serialized on the
    /// wire). When `None`, the provider's default HTTP client timeout applies
    /// (900 s for long clinical/reasoning generations). Interactive callers
    /// such as live translation set a tighter cap (e.g. 60 s).
    #[serde(skip)]
    pub timeout: Option<std::time::Duration>,
}

/// A single message in a conversation.
///
/// The `tool_calls` field is populated only on assistant messages that
/// request tool invocations. Tool-result messages use
/// [`MessageContent::ToolResult`] as their content.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Message {
    /// The role of the message author.
    pub role: Role,
    /// The message body — either plain text or a tool result.
    pub content: MessageContent,
    /// Tool calls requested by the model (assistant messages only).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_calls: Vec<ToolCall>,
}

/// The role of a message author.
///
/// Serialized as `snake_case` strings to match the OpenAI-compatible API
/// format used by both Ollama and LM Studio.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    /// System instructions that prime the model.
    System,
    /// A message from the user.
    User,
    /// A response from the model.
    Assistant,
    /// The result of a tool invocation.
    Tool,
}

/// A single content part in a multipart (vision) message.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type")]
pub enum ContentPart {
    #[serde(rename = "text")]
    Text { text: String },
    #[serde(rename = "image_url")]
    ImageUrl { image_url: ImageUrlData },
}

/// The URL wrapper inside an image content part.
/// Carries a data URL like `"data:image/png;base64,iVBORw0K..."`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ImageUrlData {
    pub url: String,
}

/// The body of a message — either plain text or a tool result.
///
/// Uses `#[serde(untagged)]` so that text messages serialize as bare
/// strings (matching the OpenAI chat format), while tool results
/// serialize as objects with `tool_call_id` and `content`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum MessageContent {
    /// Plain text content.
    Text(String),
    /// The result of a tool invocation, linked by `tool_call_id`.
    ToolResult {
        /// The ID of the [`ToolCall`] this result responds to.
        tool_call_id: String,
        /// The tool's output as a string.
        content: String,
    },
    /// Multipart content for vision models (OpenAI format).
    /// Serialized as a JSON array of `{type: "text"|"image_url", ...}` parts.
    Parts(Vec<ContentPart>),
}

/// A complete response from the AI provider.
///
/// Returned by [`AiProvider::complete`](crate::traits::AiProvider::complete).
/// If the model requested tool calls, they appear in `tool_calls` and
/// `content` may be empty.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CompletionResponse {
    /// The model's text output (may be empty if tool calls were made).
    pub content: String,
    /// The model that produced the response.
    pub model: String,
    /// Token usage statistics.
    pub usage: UsageInfo,
    /// Tool calls requested by the model.
    pub tool_calls: Vec<ToolCall>,
    /// Server-reported stop reason (e.g. `"stop"`, `"length"`, `"tool_calls"`).
    /// `None` when omitted by the provider or in synthetic stream summaries.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finish_reason: Option<String>,
}

/// A tool invocation requested by the model.
///
/// When the model decides to call a tool, it emits a `ToolCall` in its
/// response. The agent orchestrator executes the tool and feeds the
/// result back as a [`MessageContent::ToolResult`] message.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolCall {
    /// Unique ID linking this call to its result.
    pub id: String,
    /// The tool name (must match a [`ToolDef::name`](crate::types::agent::ToolDef::name)).
    pub name: String,
    /// JSON arguments for the tool.
    pub arguments: serde_json::Value,
}

/// Token usage statistics for a completion.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct UsageInfo {
    /// Tokens consumed by the prompt (input).
    pub prompt_tokens: u32,
    /// Tokens consumed by the generated completion (output).
    pub completion_tokens: u32,
    /// Sum of prompt and completion tokens.
    pub total_tokens: u32,
    /// Server-reported decode-phase throughput in tokens/second, when the
    /// server reports one (oMLX's usage event carries
    /// `generation_tokens_per_second`). `None` for servers that don't report
    /// it (Ollama, LM Studio). Distinct from dividing `completion_tokens` by
    /// the whole-call wall clock: this excludes prompt evaluation and
    /// time-to-first-token, matching inference-server dashboards.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decode_tokens_per_second: Option<f64>,
}

/// A chunk of a streaming completion response.
///
/// Used by [`AiProvider::complete_stream`](crate::traits::AiProvider::complete_stream).
/// Tagged with `type` for JSON serialization so the frontend can
/// dispatch on chunk kind.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum StreamChunk {
    /// An incremental text delta from the model.
    Delta {
        /// The text fragment to append.
        text: String,
    },
    /// A reasoning/"thinking" delta, reduced to its byte length. The
    /// reasoning text itself never crosses the provider boundary — lengths
    /// and counts are safe to log/emit (AGENTS.md), content is not.
    ReasoningDelta {
        /// Byte length of the reasoning delta text.
        len: usize,
    },
    /// An incremental tool-call argument delta.
    ToolCallDelta {
        /// The tool call ID being built.
        id: String,
        /// Tool name (present only in the first delta for a call).
        name: Option<String>,
        /// JSON argument fragment to append.
        arguments_delta: String,
    },
    /// Server-reported stop reason (e.g. `"stop"`, `"length"`, `"tool_calls"`).
    FinishReason {
        /// The stop reason reported by the server.
        reason: String,
    },
    /// Signals that preceding streamed deltas belonged to a prompt-injected
    /// reasoning block (closed by a stray `</think>` / `</thought>`) and should
    /// be discarded in favor of subsequent answer deltas.
    ResetContent,
    /// Final usage statistics (sent just before `Done`).
    Usage(UsageInfo),
    /// Stream has ended.
    Done,
}

/// Response from a completion that may include tool calls.
///
/// Returned by [`AiProvider::complete_with_tools`](crate::traits::AiProvider::complete_with_tools).
/// Either `content` or `tool_calls` (or both) may be present.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolCompletionResponse {
    /// The model's text output, if any.
    pub content: Option<String>,
    /// Tool calls requested by the model.
    pub tool_calls: Vec<ToolCall>,
    /// Token usage statistics.
    pub usage: UsageInfo,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn message_content_text_serializes() {
        let content = MessageContent::Text("hello".into());
        let json = serde_json::to_value(&content).unwrap();
        assert_eq!(json, serde_json::json!("hello"));
    }

    #[test]
    fn message_content_tool_result_serializes() {
        let content = MessageContent::ToolResult {
            tool_call_id: "call_1".into(),
            content: "result text".into(),
        };
        let json = serde_json::to_value(&content).unwrap();
        assert_eq!(json["tool_call_id"], "call_1");
        assert_eq!(json["content"], "result text");
    }

    #[test]
    fn stream_chunk_tagged_serialization() {
        let delta = StreamChunk::Delta { text: "Hi".into() };
        let json = serde_json::to_value(&delta).unwrap();
        assert_eq!(json["type"], "delta");
        assert_eq!(json["text"], "Hi");
        let back: StreamChunk = serde_json::from_value(json).unwrap();
        assert!(matches!(back, StreamChunk::Delta { text } if text == "Hi"));

        let reasoning = StreamChunk::ReasoningDelta { len: 42 };
        let json = serde_json::to_value(&reasoning).unwrap();
        assert_eq!(json["type"], "reasoning_delta");
        assert_eq!(json["len"], 42);
        let back: StreamChunk = serde_json::from_value(json).unwrap();
        assert!(matches!(back, StreamChunk::ReasoningDelta { len: 42 }));

        let tc = StreamChunk::ToolCallDelta {
            id: "call_1".into(),
            name: Some("search_icd_codes".into()),
            arguments_delta: "{\"q\":".into(),
        };
        let json = serde_json::to_value(&tc).unwrap();
        assert_eq!(json["type"], "tool_call_delta");
        assert_eq!(json["id"], "call_1");
        let back: StreamChunk = serde_json::from_value(json).unwrap();
        assert!(matches!(
            back,
            StreamChunk::ToolCallDelta { id, name: Some(n), arguments_delta }
                if id == "call_1" && n == "search_icd_codes" && arguments_delta == "{\"q\":"
        ));

        let finish = StreamChunk::FinishReason {
            reason: "length".into(),
        };
        let json = serde_json::to_value(&finish).unwrap();
        assert_eq!(json["type"], "finish_reason");
        assert_eq!(json["reason"], "length");
        let back: StreamChunk = serde_json::from_value(json).unwrap();
        assert!(matches!(back, StreamChunk::FinishReason { reason } if reason == "length"));

        let reset = StreamChunk::ResetContent;
        let json = serde_json::to_value(&reset).unwrap();
        assert_eq!(json["type"], "reset_content");
        let back: StreamChunk = serde_json::from_value(json).unwrap();
        assert!(matches!(back, StreamChunk::ResetContent));

        let usage = StreamChunk::Usage(UsageInfo {
            prompt_tokens: 10,
            completion_tokens: 20,
            total_tokens: 30,
            decode_tokens_per_second: Some(55.5),
        });
        let json = serde_json::to_value(&usage).unwrap();
        assert_eq!(json["type"], "usage");
        assert_eq!(json["completion_tokens"], 20);
        let back: StreamChunk = serde_json::from_value(json).unwrap();
        assert!(matches!(
            back,
            StreamChunk::Usage(u) if u.total_tokens == 30 && u.decode_tokens_per_second == Some(55.5)
        ));

        let done = StreamChunk::Done;
        let json = serde_json::to_value(&done).unwrap();
        assert_eq!(json["type"], "done");
        let back: StreamChunk = serde_json::from_value(json).unwrap();
        assert!(matches!(back, StreamChunk::Done));
    }

    #[test]
    fn role_serializes_snake_case() {
        let role = Role::Assistant;
        let json = serde_json::to_value(&role).unwrap();
        assert_eq!(json, "assistant");

        let system: Role = serde_json::from_str("\"system\"").unwrap();
        assert_eq!(system, Role::System);
    }

    #[test]
    fn completion_response_round_trip() {
        let resp = CompletionResponse {
            content: "Hello".into(),
            model: "gpt-4o".into(),
            usage: UsageInfo {
                prompt_tokens: 10,
                completion_tokens: 5,
                total_tokens: 15,
                decode_tokens_per_second: None,
            },
            tool_calls: vec![],
            finish_reason: None,
        };
        let json = serde_json::to_string(&resp).unwrap();
        let back: CompletionResponse = serde_json::from_str(&json).unwrap();
        assert_eq!(back.content, "Hello");
        assert_eq!(back.usage.total_tokens, 15);
    }

    #[test]
    fn parts_with_image_serializes_to_multipart_array() {
        let msg = Message {
            role: Role::User,
            content: MessageContent::Parts(vec![
                ContentPart::Text {
                    text: "Extract all text".to_string(),
                },
                ContentPart::ImageUrl {
                    image_url: ImageUrlData {
                        url: "data:image/png;base64,iVBOR=".to_string(),
                    },
                },
            ]),
            tool_calls: vec![],
        };
        let json_val = serde_json::to_value(&msg).expect("serialize");
        // content should be a JSON array (multipart), not a bare string
        let content = json_val.get("content").expect("content field");
        assert!(
            content.is_array(),
            "Parts should serialize as array: {content}"
        );
        let arr = content.as_array().unwrap();
        assert_eq!(arr.len(), 2);
        assert_eq!(arr[0]["type"], "text");
        assert_eq!(arr[0]["text"], "Extract all text");
        assert_eq!(arr[1]["type"], "image_url");
        assert_eq!(arr[1]["image_url"]["url"], "data:image/png;base64,iVBOR=");
    }

    #[test]
    fn text_variant_still_serializes_as_string() {
        // Regression: the existing Text variant must still produce a bare JSON
        // string, not be broken by adding Parts.
        let msg = Message {
            role: Role::User,
            content: MessageContent::Text("hello".to_string()),
            tool_calls: vec![],
        };
        let json_val = serde_json::to_value(&msg).expect("serialize");
        assert_eq!(json_val["content"], serde_json::json!("hello"));
    }

    #[test]
    fn completion_request_reasoning_effort_round_trip() {
        let req = CompletionRequest {
            model: "qwen3.8:27b".into(),
            messages: vec![],
            temperature: None,
            max_tokens: None,
            system_prompt: None,
            reasoning_effort: Some("none".into()),
            timeout: None,
        };
        let json = serde_json::to_value(&req).expect("serialize");
        assert_eq!(json["reasoning_effort"], "none");
        let back: CompletionRequest = serde_json::from_value(json).expect("deserialize");
        assert_eq!(back.reasoning_effort.as_deref(), Some("none"));
    }

    /// The pair flow and Settings → Models must agree on which ids are
    /// generation models, so the token list has one source of truth per
    /// language and this pin keeps the two from drifting.
    #[test]
    fn specialized_tokens_mirror_the_frontend_helper() {
        let ts = include_str!("../../../../src/lib/utils/modelOverrides.ts");
        let list = ts
            .split("SPECIALIZED_MODEL_TOKENS = [")
            .nth(1)
            .and_then(|rest| rest.split("];").next())
            .expect("TS token list");
        let ts_tokens: Vec<&str> = list
            .split(',')
            .map(|t| t.trim().trim_matches(|c| c == '\'' || c == '"'))
            .filter(|t| !t.is_empty())
            .collect();
        assert_eq!(ts_tokens, SPECIALIZED_MODEL_TOKENS);
    }

    /// Field-reported shape: oMLX serves its OCR model and its STT model
    /// alongside the clinical chat model, typed `vlm` / `audio_stt` / `vlm`
    /// — only the id tells the OCR model apart from the chat model.
    #[test]
    fn specialized_model_ids_are_flagged_on_token_boundaries() {
        for id in [
            "GLM-OCR-bf16",
            "mlx-community--parakeet-tdt-0.6b-v2",
            "mlx-community/nomic-embed-text-v1.5",
            "text-embedding-3-small",
            "bge-reranker-v2-m3",
            "whisper-large-v3-turbo",
            "Kokoro_TTS",
            "faster_stt",
            "some_asr_model",
            "cohere-transcribe-2.0",
            "speaker-diarize",
            "silero-vad",
            "Llama-Prompt-Guard-2-86M",
            "omlx-moderation",
        ] {
            assert!(is_specialized_model(id), "{id} must be flagged");
        }
    }

    /// A chat model is never flagged: the tokens must sit on id-token
    /// boundaries, so ordinary names — and words that merely contain a
    /// token as a substring — stay general-chat models.
    #[test]
    fn chat_model_ids_are_not_flagged() {
        for id in [
            "",
            "default",
            "llama3",
            "llama3:8b",
            "qwen3:8b",
            "Qwen4-35B-A3B-oQ4e-mtp",
            "mlx-community--Qwen2.5-0.5B-Instruct-4bit",
            "gpt-oss:20b",
            "mistral",
            "mistral-nemo",
            "mistral-small-3.1-24b-instruct-2503",
            "claude",
            "medgemma",
            "gemma-4-E2B-it-qat-4bit",
            "Falcon-H1-Micro",
            "xocrx-8b",
            "asrdf",
            "Translator",
        ] {
            assert!(!is_specialized_model(id), "{id} is a chat model");
        }
    }

    /// Untyped listings (Ollama, LM Studio) offer embedding models next to
    /// the chat models with nothing but the id to tell them apart, and the
    /// main embedding families carry none of the task tokens. A family
    /// token must still sit on a token boundary: `medgemma` and
    /// `gemma-4-E2B-it-qat-4bit` are chat models.
    #[test]
    fn embedding_only_families_are_flagged() {
        for id in [
            "all-minilm:latest",
            "all-MiniLM-L6-v2",
            "embeddinggemma:300m",
            "EmbeddingGemma-300m",
            "mxbai-embed-large-v1",
            "snowflake-arctic-embed-l",
            "bge-small-en-v1.5",
            "bge-base-en-v1.5",
            "bge-large-en-v1.5",
            "bge-m3",
            "e5-small",
            "intfloat/e5-base-v2",
            "e5-large",
            "thenlper/gte-small",
            "gte-base",
            "gte-large",
        ] {
            assert!(is_specialized_model(id), "{id} must be flagged");
        }
    }

    /// One table, two languages. The vectors live in the vitest suite, which
    /// asserts the TypeScript mirror against them; this test asserts the
    /// Rust classifier against the very same rows. It pins the
    /// tokenization ORDER as well as the tokens: JS folds U+212A (`K`,
    /// KELVIN SIGN) to ASCII `k` when lowercased, so a TypeScript side that
    /// lowercased BEFORE the ASCII split read `KOCR` as one unbroken token
    /// while Rust — which splits first — saw `ocr`.
    #[test]
    fn specialized_model_ids_match_the_shared_parity_table() {
        let ts = include_str!("../../../../src/lib/components/settings/Models.test.ts");
        let table = ts
            .split("SPECIALIZED_ID_PARITY_VECTORS")
            .nth(1)
            .and_then(|rest| rest.split("String.raw`").nth(1))
            .and_then(|rest| rest.split('`').next())
            .expect("parity table literal");
        let vectors: Vec<(String, bool)> =
            serde_json::from_str(table).expect("parity table is JSON");
        assert!(
            vectors.iter().any(|(id, _)| id.contains('\u{212A}')),
            "the table must keep the Unicode rows that motivated it"
        );
        for (id, expected) in vectors {
            assert_eq!(is_specialized_model(&id), expected, "{id:?}");
        }
    }

    #[test]
    fn completion_request_without_reasoning_effort_deserializes() {
        // Pre-thinking-control JSON must still load — the field is
        // `#[serde(default)]` and absent from the wire when `None`.
        let json = serde_json::json!({
            "model": "llama3",
            "messages": []
        });
        let req: CompletionRequest = serde_json::from_value(json).expect("deserialize legacy");
        assert_eq!(req.reasoning_effort, None);
        let serialized = serde_json::to_value(&req).expect("serialize");
        assert!(
            serialized.get("reasoning_effort").is_none(),
            "None must be skipped on the wire: {serialized}"
        );
    }

    #[test]
    fn is_chat_model_type_accepts_chat_vision_and_untyped_and_rejects_non_chat() {
        for kept in [
            None,
            Some(""),
            Some("llm"),
            Some("LLM"),
            Some("vlm"),
            Some("VLM"),
            Some("chat"),
            Some("Text"),
            Some("  vlm  "),
        ] {
            assert!(is_chat_model_type(kept), "{kept:?} must be kept");
        }
        for dropped in [
            "audio_stt",
            "AUDIO_STT",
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
            "  audio_stt  ",
        ] {
            assert!(
                !is_chat_model_type(Some(dropped)),
                "{dropped:?} must be dropped"
            );
        }
    }

    #[test]
    fn is_ocr_model_matches_token_boundaries_and_stays_aligned_with_specialized() {
        for token in OCR_MODEL_TOKENS {
            assert!(
                SPECIALIZED_MODEL_TOKENS.contains(&token),
                "every OCR token ({token}) must also be in SPECIALIZED_MODEL_TOKENS"
            );
        }

        for ocr_id in [
            "GLM-OCR-bf16",
            "glm-ocr:latest",
            "deepseek_ocr",
            "org/Nanonets-OCR-s",
            "ocr",
            "OCR",
            // U+212A KELVIN SIGN is non-ASCII, so ASCII-first splitting isolates "OCR".
            "\u{212A}OCR",
        ] {
            assert!(is_ocr_model(ocr_id), "{ocr_id:?} must match is_ocr_model");
            assert!(
                is_specialized_model(ocr_id),
                "{ocr_id:?} must also be flagged as specialized"
            );
        }

        for non_ocr_id in [
            "",
            "llama3:8b",
            "qwen3:8b",
            "Qwen4-35B-A3B-oQ4e-mtp",
            "xocrx-8b",
            "microcr-7b",
            "whisper-large-v3-turbo",
            "nomic-embed-text",
        ] {
            assert!(
                !is_ocr_model(non_ocr_id),
                "{non_ocr_id:?} must not match is_ocr_model"
            );
        }
    }
}
