//! Chat commands: non-streaming completion, streaming completion with
//! chart-review document support, cancellation, agent execution, and provider
//! listing/selection.
//!
//! Split by responsibility:
//! - [`prompt`] — system grounding prompt, history trimming, and untrusted
//!   document sanitization/boundary neutralization.
//! - [`stream`] — cancellable SSE streaming worker, supervisor, typed event
//!   sink, and deterministic `std::sync::Mutex` cancel-slot management.
//! - [`agent`] — `chat_send`, `chat_with_agent`, `set_active_provider`, and
//!   `list_models` cores.

mod agent;
mod prompt;
mod stream;

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use serde::Deserialize;

use medical_core::error::{AppError, AppResult};
use medical_core::types::{Message, MessageContent, Role};

use crate::state::AppState;

use super::chat_docs;

/// Maximum total byte count for conversation / message history sent to
/// agents or chat completions. Protects against frontend-side loops or
/// malicious payloads that would blow the provider's token limit or exhaust
/// memory. 200k bytes is roughly 50k tokens — well above any sane
/// per-conversation size and below the 128k/200k context windows of modern
/// models.
pub(super) const MAX_HISTORY_CHARS: usize = 200_000;

/// Per-request cap on conversation history actually SENT (~15k tokens at
/// 4 bytes/token). [`prompt::trim_history`] keeps the newest whole messages
/// within this budget; documents are re-attached fresh every turn, so dropping
/// ancient turns degrades gracefully instead of tripping the model's context
/// limit mid-session.
pub(super) const HISTORY_TRIM_CHARS: usize = 60_000;

/// Backend monotonic counter keying ownership of `state.chat_stream_cancel`
/// and `state.chat_agent_cancels`. Prevents a colliding caller-supplied
/// `stream_id` from ever clearing a superseding stream's cancel slot.
static NEXT_CHAT_SLOT_ID: AtomicU64 = AtomicU64::new(1);

pub(super) fn next_slot_id() -> u64 {
    NEXT_CHAT_SLOT_ID.fetch_add(1, Ordering::Relaxed)
}

/// A document attached to the conversation by the chat UI (OCR'd on the
/// frontend, passed verbatim). `name` is the source filename; `content` is
/// the extracted text.
#[derive(Debug, Clone, Deserialize)]
pub struct ChatDocumentInput {
    pub name: String,
    pub content: String,
}

/// Lightweight message type received from the frontend.
#[derive(Debug, Clone, Deserialize)]
pub struct ChatMessageInput {
    pub role: String,
    pub content: String,
}

/// Parse a chat IPC role string. Only `"user"` and `"assistant"` are accepted
/// from untrusted chat history — `"system"` (would allow mid-conversation
/// system-role injection) and `"tool"` (would emit spec-invalid `tool_call_id:
/// None` payloads) are rejected.
pub(super) fn parse_chat_role(s: &str) -> AppResult<Role> {
    match s.trim().to_ascii_lowercase().as_str() {
        "user" => Ok(Role::User),
        "assistant" => Ok(Role::Assistant),
        other => Err(AppError::InvalidInput(format!(
            "Invalid chat message role '{other}': only 'user' and 'assistant' are allowed"
        ))),
    }
}

/// Validate that all roles are `"user"` / `"assistant"` and convert to core
/// [`Message`] values.
pub(super) fn validate_and_convert_messages(
    inputs: Vec<ChatMessageInput>,
) -> AppResult<Vec<Message>> {
    inputs
        .into_iter()
        .map(|m| {
            let role = parse_chat_role(&m.role)?;
            Ok(Message {
                role,
                content: MessageContent::Text(m.content),
                tool_calls: vec![],
            })
        })
        .collect()
}

/// Validate chat history inputs before allocating provider requests or
/// cancelling any active stream: rejects empty message lists, invalid roles,
/// and aggregate content exceeding `MAX_HISTORY_CHARS`.
pub(super) fn validate_chat_messages(messages: &[ChatMessageInput]) -> AppResult<()> {
    if messages.is_empty() {
        return Err(AppError::InvalidInput(
            "Conversation messages cannot be empty".to_string(),
        ));
    }
    for m in messages {
        let _ = parse_chat_role(&m.role)?;
    }
    check_history_size(messages)
}

/// Reject payloads whose aggregate message content exceeds `MAX_HISTORY_CHARS`.
pub(super) fn check_history_size(messages: &[ChatMessageInput]) -> AppResult<()> {
    let total: usize = messages
        .iter()
        .fold(0usize, |acc, m| acc.saturating_add(m.content.len()));
    if total > MAX_HISTORY_CHARS {
        return Err(AppError::Other(format!(
            "Conversation history too large: {total} chars, limit is {MAX_HISTORY_CHARS}"
        )));
    }
    Ok(())
}

/// Reject attached documents exceeding `MAX_RETRIEVAL_CHAR_LIMIT` upfront
/// before cancelling any active stream or running network preflight.
pub(super) fn check_document_size(documents: Option<&[ChatDocumentInput]>) -> AppResult<usize> {
    let doc_chars = documents.map(chat_docs::documents_total_chars).unwrap_or(0);
    if doc_chars > chat_docs::MAX_RETRIEVAL_CHAR_LIMIT {
        return Err(AppError::Other(format!(
            "Chat documents too large: {doc_chars} chars, limit is {}. Split the chart into smaller drops.",
            chat_docs::MAX_RETRIEVAL_CHAR_LIMIT
        )));
    }
    Ok(doc_chars)
}

// ---------------------------------------------------------------------------
// Tauri commands (thin IPC wrappers delegating to testable module cores)
// ---------------------------------------------------------------------------

/// Non-streaming chat completion.
///
/// Sends the provided messages to the configured AI provider and returns the
/// full response content as a string.
#[tauri::command]
pub async fn chat_send(
    state: tauri::State<'_, AppState>,
    messages: Vec<ChatMessageInput>,
    model: Option<String>,
    system_prompt: Option<String>,
) -> AppResult<String> {
    agent::chat_send_inner(&state, messages, model, system_prompt).await
}

/// Streaming chat completion via Tauri events.
///
/// Emits the following events on the given `AppHandle`, every payload
/// carrying the `stream_id` supplied by the caller so the frontend can
/// filter out events from a previous, still-draining stream:
/// - `chat-token`          — for each text delta
/// - `chat-thinking`       — throttled PHI-safe reasoning heartbeat
/// - `chat-indexing`       — throttled PHI-safe chunk indexing progress
/// - `chat-retrieval-mode` — once when documents are attached
/// - `chat-done`           — exactly once when the stream finishes
/// - `chat-error`          — on error
///
/// Only one stream is active at a time: starting a new one cancels the
/// previous worker (its remaining tokens are discarded server-side rather
/// than leaking into the new stream's global events).
#[tauri::command]
pub async fn chat_stream(
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
    messages: Vec<ChatMessageInput>,
    model: Option<String>,
    system_prompt: Option<String>,
    documents: Option<Vec<ChatDocumentInput>>,
    stream_id: Option<String>,
) -> AppResult<()> {
    let sink: Arc<dyn stream::ChatStreamSink> = Arc::new(stream::TauriChatSink(app));
    let _ = stream::chat_stream_inner(
        &state,
        sink,
        messages,
        model,
        system_prompt,
        documents,
        stream_id,
        stream::ChatStreamTimeouts::default(),
    )
    .await?;
    Ok(())
}

/// Cancel the active chat stream (and active agent runs when `stream_id` is
/// `None`). When `stream_id` is `Some(id)`, cancels ONLY if the active stream
/// matches `id` so a stale cancel from a finished turn can never kill a
/// superseding stream. Emits nothing itself — the worker's cancel branch emits
/// the terminal `chat-done`.
#[tauri::command]
pub async fn chat_cancel_stream(
    state: tauri::State<'_, AppState>,
    stream_id: Option<String>,
) -> AppResult<()> {
    let _ = stream::chat_cancel_stream_inner(&state, stream_id.as_deref())?;
    Ok(())
}

/// Execute a named agent against the configured AI provider.
///
/// Available agent names: `chat`, `medication`, `diagnostic`, `compliance`,
/// `data_extraction`, `workflow`, `referral`, `synopsis`.
///
/// Returns the full `AgentResponse` as a JSON value.
#[tauri::command]
pub async fn chat_with_agent(
    state: tauri::State<'_, AppState>,
    message: String,
    agent_name: String,
    conversation_history: Option<Vec<ChatMessageInput>>,
) -> AppResult<serde_json::Value> {
    agent::chat_with_agent_inner(&state, message, agent_name, conversation_history).await
}

/// List all registered AI provider names.
#[tauri::command]
pub async fn list_ai_providers(state: tauri::State<'_, AppState>) -> AppResult<Vec<String>> {
    let registry = state.ai_providers.lock().await;
    Ok(registry.list_available())
}

/// Set the active AI provider by name. Returns `true` if the provider exists
/// and was activated, `false` otherwise.
#[tauri::command]
pub async fn set_active_provider(
    state: tauri::State<'_, AppState>,
    name: String,
) -> AppResult<bool> {
    agent::set_active_provider_inner(&state, &name).await
}

/// Fetch available models for a given provider (or active provider if name is None).
#[tauri::command]
pub async fn list_models(
    state: tauri::State<'_, AppState>,
    provider_name: Option<String>,
) -> AppResult<Vec<medical_core::types::ModelInfo>> {
    agent::list_models_inner(&state, provider_name).await
}

#[cfg(test)]
pub(super) mod test_support {
    use std::sync::Arc;

    use futures_util::Stream;
    use futures_util::StreamExt;
    use medical_core::error::{AppError, AppResult};
    use medical_core::types::{
        CompletionRequest, CompletionResponse, ModelInfo, StreamChunk, ToolCompletionResponse,
        ToolDef, UsageInfo, settings::AppConfig,
    };
    use medical_db::settings::SettingsRepo;
    use tokio::sync::{Mutex, RwLock};

    use crate::state::AppState;

    use super::ChatMessageInput;

    pub(super) async fn build_chat_test_state(
        provider: &str,
        host: &str,
        port: u16,
    ) -> (AppState, tempfile::TempDir) {
        let mut config = AppConfig::default();
        config.ai_provider = provider.to_string();
        config.ollama_host = host.to_string();
        config.ollama_port = port;
        config.ai_model = "llama3".to_string();
        // Tests use non-localhost addresses (e.g. TEST-NET 192.0.2.1); allow
        // them so the provider can be registered and the offline path exercised.
        config.allow_public_endpoint = true;

        let db = Arc::new(medical_db::Database::open_in_memory().expect("open in-memory db"));
        {
            let conn = db.conn().expect("conn");
            SettingsRepo::save_config(&conn, &config).expect("save_config");
        }

        let mut registry = medical_ai_providers::ProviderRegistry::new();
        let ollama_host = if config.ollama_host.is_empty() {
            "localhost".to_string()
        } else {
            config.ollama_host.clone()
        };
        let ollama_url = format!("http://{}:{}", ollama_host, config.ollama_port);
        if let Ok(p) = medical_ai_providers::ollama::OllamaProvider::new_with_endpoint(
            Some(&ollama_url),
            config.allow_public_endpoint,
            None,
            medical_ai_providers::http_client::RetryConfig::default(),
            None,
        ) {
            registry.register(Arc::new(p) as Arc<dyn medical_core::traits::AiProvider>);
            registry.set_active(&config.ai_provider);
        }

        let tmp = tempfile::tempdir().expect("tempdir");
        let config_dir = tmp.path().join("config");
        let keys =
            medical_security::key_storage::KeyStorage::open(&config_dir).expect("KeyStorage::open");

        let tool_registry = medical_agents::tools::ToolRegistry::with_offline_clinical_tools();
        let orchestrator = Arc::new(medical_agents::orchestrator::AgentOrchestrator::new(
            tool_registry,
        ));
        let http_client = Arc::new(reqwest::Client::new());

        let state = AppState {
            _data_dir_ownership: crate::state::AppState::test_data_dir_lease(),
            edit_coordinator: Arc::new(crate::edit_coordinator::EditCoordinator::new(Arc::clone(
                &db,
            ))),
            db,
            keys: Arc::new(keys),
            data_dir: std::path::PathBuf::from("/tmp/test-data"),
            file_sweep_lock: Default::default(),
            active_purges: Default::default(),
            purge_done_notify: Default::default(),
            recording_active: Arc::new(Mutex::new(false)),
            pending_edit: Arc::new(Mutex::new(None)),
            ai_providers: Arc::new(Mutex::new(registry)),
            stt_providers: Arc::new(Mutex::new(None)),
            stt_generation: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            ai_generation: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            orchestrator,
            chat_doc_index: Arc::new(tokio::sync::Mutex::new(None)),
            capture_handle: Arc::new(std::sync::Mutex::new(crate::state::SendCaptureHandle(
                None, None,
            ))),
            current_recording: Arc::new(std::sync::Mutex::new(None)),
            translation: Arc::new(Mutex::new(crate::state::TranslationState::default())),
            active_translation_wav: Arc::new(std::sync::Mutex::new(None)),
            tts: Arc::new(Mutex::new(None)),
            pipeline_cancels: Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
            generation_locks: Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
            sharing: Arc::new(RwLock::new(None)),
            sharing_lifecycle: Arc::new(tokio::sync::Mutex::new(())),
            vocab_api: RwLock::new(None),
            ollama_provider: RwLock::new(None),
            lmstudio_provider: RwLock::new(None),
            omlx_provider: RwLock::new(None),
            remote_stt_provider: RwLock::new(None),
            local_stt_provider: Arc::new(RwLock::new(None)),
            http_client,
            content_sync_lock: Arc::new(tokio::sync::Mutex::new(())),
            chat_stream_cancel: Arc::new(std::sync::Mutex::new(None)),
            chat_agent_cancels: Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
            letter_writer_cancel: Arc::new(std::sync::Mutex::new(None)),
            content_sse_cancel: Arc::new(std::sync::Mutex::new(None)),
            condition_sse_cancel: Arc::new(std::sync::Mutex::new(None)),
            dict_sse_cancel: Arc::new(std::sync::Mutex::new(None)),
            pairing_cache: Arc::new(crate::state::PairingCache::new()),
            live_diarization: Arc::new(crate::live_diarization::LiveDiarizationManager::new()),
        };

        (state, tmp)
    }

    pub(super) async fn build_state_with_custom_provider(
        provider: Arc<dyn medical_core::traits::AiProvider>,
    ) -> AppState {
        let mut config = AppConfig::default();
        config.ai_provider = provider.name().to_string();
        config.ollama_host = "127.0.0.1".to_string();
        config.ai_model = "test-model".to_string();
        let (state, _) = crate::commands::generation::test_helpers::build_test_state_with_provider(
            config, "", provider,
        )
        .await;
        state
    }

    pub(super) struct ScriptedChatProvider {
        pub name: &'static str,
        pub chunks: Vec<Result<StreamChunk, String>>,
        pub stall_after_last: bool,
        pub start_error: Option<String>,
        pub hang_on_stream_start: bool,
        pub panic_in_stream: bool,
        pub immediate_agent_reply: Option<String>,
        pub models: Vec<ModelInfo>,
        pub captured_requests: std::sync::Mutex<Vec<CompletionRequest>>,
    }

    impl ScriptedChatProvider {
        pub(super) fn ok_stream(
            name: &'static str,
            chunks: Vec<Result<StreamChunk, String>>,
        ) -> Self {
            Self {
                name,
                chunks,
                stall_after_last: false,
                start_error: None,
                hang_on_stream_start: false,
                panic_in_stream: false,
                immediate_agent_reply: None,
                models: vec![ModelInfo {
                    id: format!("{name}-model"),
                    name: format!("{name}-model"),
                    provider: name.into(),
                }],
                captured_requests: std::sync::Mutex::new(vec![]),
            }
        }
    }

    #[async_trait::async_trait]
    impl medical_core::traits::AiProvider for ScriptedChatProvider {
        fn name(&self) -> &str {
            self.name
        }
        async fn available_models(&self) -> AppResult<Vec<ModelInfo>> {
            Ok(self.models.clone())
        }
        async fn complete(&self, req: CompletionRequest) -> AppResult<CompletionResponse> {
            self.captured_requests.lock().unwrap().push(req.clone());
            Ok(CompletionResponse {
                content: "reply".into(),
                model: req.model,
                usage: UsageInfo::default(),
                tool_calls: vec![],
                finish_reason: Some("stop".into()),
            })
        }
        async fn complete_stream(
            &self,
            req: CompletionRequest,
        ) -> AppResult<Box<dyn Stream<Item = AppResult<StreamChunk>> + Send + Unpin>> {
            self.captured_requests.lock().unwrap().push(req);
            if self.hang_on_stream_start {
                return std::future::pending().await;
            }
            if let Some(ref msg) = self.start_error {
                return Err(AppError::ai_provider(msg.clone()));
            }
            if self.panic_in_stream {
                let s = async_stream::stream! {
                    if true {
                        panic!("synthetic PHI secret panic payload Jane Doe");
                    }
                    yield Ok(StreamChunk::Done);
                };
                return Ok(Box::new(Box::pin(s)));
            }
            let items: Vec<AppResult<StreamChunk>> = self
                .chunks
                .iter()
                .map(|c| match c {
                    Ok(chunk) => Ok(chunk.clone()),
                    Err(msg) => Err(AppError::ai_provider(msg.clone())),
                })
                .collect();
            let base = tokio_stream::iter(items);
            if self.stall_after_last {
                Ok(Box::new(base.chain(tokio_stream::pending())))
            } else {
                Ok(Box::new(base))
            }
        }
        async fn complete_with_tools(
            &self,
            req: CompletionRequest,
            _tools: Vec<ToolDef>,
        ) -> AppResult<ToolCompletionResponse> {
            self.captured_requests.lock().unwrap().push(req);
            if let Some(ref reply) = self.immediate_agent_reply {
                return Ok(ToolCompletionResponse {
                    content: Some(reply.clone()),
                    tool_calls: vec![],
                    usage: UsageInfo::default(),
                });
            }
            std::future::pending().await
        }
    }

    pub(super) fn user_msg(text: &str) -> ChatMessageInput {
        ChatMessageInput {
            role: "user".into(),
            content: text.into(),
        }
    }
}
