//! Non-streaming chat completion, agent execution, and provider selection cores.

use std::sync::Arc;
use std::sync::atomic::Ordering;

use tokio_util::sync::CancellationToken;
use tracing::debug;

use medical_agents::agents::{
    ChatAgent, ComplianceAgent, DataExtractionAgent, DiagnosticAgent, MedicationAgent,
    ReferralAgent, SynopsisAgent, WorkflowAgent,
};
use medical_core::error::{AppError, AppResult};
use medical_core::traits::Agent;
use medical_core::types::{AgentContext, CompletionRequest};

use crate::state::AppState;

use super::prompt::{resolve_model, resolve_system_prompt, trim_history, trim_history_with_budget};
use super::{
    ChatMessageInput, HISTORY_TRIM_CHARS, MAX_HISTORY_CHARS, next_slot_id, parse_chat_role,
    validate_and_convert_messages, validate_chat_messages,
};

/// Look up an agent by name and return a boxed trait object.
fn get_agent_by_name(name: &str) -> Option<Box<dyn Agent>> {
    match name {
        "chat" => Some(Box::new(ChatAgent)),
        "medication" => Some(Box::new(MedicationAgent)),
        "diagnostic" => Some(Box::new(DiagnosticAgent)),
        "compliance" => Some(Box::new(ComplianceAgent)),
        "data_extraction" => Some(Box::new(DataExtractionAgent)),
        "workflow" => Some(Box::new(WorkflowAgent)),
        "referral" => Some(Box::new(ReferralAgent)),
        "synopsis" => Some(Box::new(SynopsisAgent)),
        _ => None,
    }
}

/// RAII guard removing a `chat_with_agent` cancellation token from
/// `state.chat_agent_cancels` on every exit path (normal return, error, cancel,
/// or panic).
struct AgentCancelGuard {
    cancels: Arc<std::sync::Mutex<std::collections::HashMap<u64, CancellationToken>>>,
    slot_id: u64,
}

impl Drop for AgentCancelGuard {
    fn drop(&mut self) {
        let mut map = self.cancels.lock().unwrap_or_else(|e| e.into_inner());
        map.remove(&self.slot_id);
    }
}

/// Inner implementation of `chat_send`, testable without the Tauri runtime.
pub(super) async fn chat_send_inner(
    state: &AppState,
    messages: Vec<ChatMessageInput>,
    model: Option<String>,
    system_prompt: Option<String>,
) -> AppResult<String> {
    validate_chat_messages(&messages)?;

    // Load full config FIRST so dispatch, model, and temperature come from the
    // same saved configuration.
    let cfg = crate::commands::load_app_config(&state.db, "chat").await?;
    let settings_model = cfg.ai_model.clone();
    let settings_temp = cfg.temperature;

    // Capture exact configured provider and preflight that exact bound target
    // so concurrent config/sharing changes cannot split preflight from inference.
    let dispatch =
        crate::commands::providers::capture_exact_ai_dispatch(state, &cfg.ai_provider).await?;
    crate::commands::providers::preflight_ai_dispatch(
        state,
        medical_core::preflight::CommandKind::Chat,
        &cfg,
        &dispatch,
    )
    .await?;
    let provider = dispatch.provider;

    let messages = trim_history(messages);
    let core_messages = validate_and_convert_messages(messages)?;

    let request = CompletionRequest {
        model: resolve_model(model, settings_model),
        messages: core_messages,
        temperature: Some(settings_temp),
        max_tokens: Some(4096),
        system_prompt: resolve_system_prompt(system_prompt),
        reasoning_effort: None,
        timeout: None,
    };

    debug!("chat_send: calling provider '{}'", provider.name());

    let response = provider.complete(request).await.map_err(|e| match e {
        // Preserve EndpointOffline as-is so the frontend dialog can fire.
        AppError::EndpointOffline { .. } => e,
        _ => AppError::ai_provider(format!(
            "AI completion failed: {}",
            crate::commands::unwrap_app_error_message(e)
        )),
    })?;

    Ok(response.content)
}

/// Inner implementation of `chat_with_agent`, testable without the Tauri runtime.
pub(super) async fn chat_with_agent_inner(
    state: &AppState,
    message: String,
    agent_name: String,
    conversation_history: Option<Vec<ChatMessageInput>>,
) -> AppResult<serde_json::Value> {
    if message.trim().is_empty() {
        return Err(AppError::InvalidInput(
            "Agent message cannot be empty".to_string(),
        ));
    }

    // Guard against unbounded payloads inside `_inner` so both the IPC entry
    // point and direct Rust callers enforce `MAX_HISTORY_CHARS`.
    let history_chars: usize = conversation_history
        .as_ref()
        .map(|h| {
            h.iter()
                .fold(0usize, |acc, m| acc.saturating_add(m.content.len()))
        })
        .unwrap_or(0);
    let total = history_chars.saturating_add(message.len());
    if total > MAX_HISTORY_CHARS {
        return Err(AppError::Other(format!(
            "Conversation history too large: {total} chars, limit is {MAX_HISTORY_CHARS}"
        )));
    }

    let agent = get_agent_by_name(&agent_name)
        .ok_or_else(|| AppError::agent(format!("Unknown agent: '{agent_name}'")))?;

    // Budget history against the remaining trim window after accounting for
    // `message`, and strip leading `assistant` turns unconditionally
    // (`keep_at_least_one = false`) because `message` is appended separately
    // as the trailing `User` turn by `AgentOrchestrator`.
    let history_budget = HISTORY_TRIM_CHARS.saturating_sub(message.len());
    let history = match conversation_history {
        Some(h) => {
            for m in &h {
                let _ = parse_chat_role(&m.role)?;
            }
            validate_and_convert_messages(trim_history_with_budget(h, history_budget, false))?
        }
        None => Vec::new(),
    };

    // Register a cancellation token in `AppState` so `chat_cancel_stream(None)`
    // and coordinated quit (`quit.rs`) can abort an in-flight agent loop.
    let cancel = CancellationToken::new();
    let slot_id = next_slot_id();
    {
        let mut map = state
            .chat_agent_cancels
            .lock()
            .map_err(|e| AppError::MutexPoisoned(format!("chat_agent_cancels: {e}")))?;
        map.insert(slot_id, cancel.clone());
    }
    let _cancel_guard = AgentCancelGuard {
        cancels: Arc::clone(&state.chat_agent_cancels),
        slot_id,
    };

    let cfg = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(AppError::Cancelled),
        res = crate::commands::load_app_config(&state.db, "chat") => res?,
    };
    let model = cfg.ai_model.clone();
    let temperature = cfg.temperature;

    let dispatch = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(AppError::Cancelled),
        res = crate::commands::providers::capture_exact_ai_dispatch(state, &cfg.ai_provider) => res?,
    };
    let provider = dispatch.provider.clone();

    let context = AgentContext {
        user_message: message,
        conversation_history: history,
        patient_context: None,
        rag_context: vec![],
        recording: None,
        icd_version: cfg.icd_version.clone(),
    };

    tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(AppError::Cancelled),
        res = crate::commands::providers::preflight_ai_dispatch(
            state,
            medical_core::preflight::CommandKind::Chat,
            &cfg,
            &dispatch,
        ) => res.map_err(|e| match e {
            AppError::EndpointOffline { .. } => e,
            other => AppError::agent(format!(
                "Pre-flight check failed: {}",
                crate::commands::unwrap_app_error_message(other)
            )),
        })?,
    };

    debug!(
        "chat_with_agent: running agent '{}' with model '{}' (temperature={})",
        agent_name, model, temperature
    );

    let response = state
        .orchestrator
        .execute(
            agent.as_ref(),
            context,
            provider.as_ref(),
            &model,
            temperature,
            cancel,
        )
        .await
        .map_err(|e| match e {
            AppError::EndpointOffline { .. } | AppError::Cancelled => e,
            other => AppError::agent(format!(
                "Agent execution failed: {}",
                crate::commands::unwrap_app_error_message(other)
            )),
        })?;

    Ok(serde_json::to_value(&response)?)
}

/// Testable core of `set_active_provider`. Guarded under `cohere_settings_lock`
/// and bumps `state.ai_generation` so a concurrent `reinit_providers` cannot
/// overwrite the newly selected active provider with a stale snapshot.
pub(super) async fn set_active_provider_inner(state: &AppState, name: &str) -> AppResult<bool> {
    let _mutation = medical_stt_providers::models::cohere_settings_lock().await;
    let mut registry = state.ai_providers.lock().await;
    let changed = registry.set_active(name);
    if changed {
        state.ai_generation.fetch_add(1, Ordering::SeqCst);
    }
    Ok(changed)
}

/// Testable core of `list_models`. Uses `capture_exact_ai_dispatch` when an
/// explicit `provider_name` is supplied so missing/unconfigured providers
/// never silently fall back to the active provider's model list.
pub(super) async fn list_models_inner(
    state: &AppState,
    provider_name: Option<String>,
) -> AppResult<Vec<medical_core::types::ModelInfo>> {
    let dispatch = match provider_name.filter(|s| !s.trim().is_empty()) {
        Some(name) => crate::commands::providers::capture_exact_ai_dispatch(state, &name).await,
        None => crate::commands::providers::capture_active_ai_dispatch(state).await,
    }
    .map_err(|_| AppError::ai_provider("Provider not found or not configured".to_string()))?;
    dispatch.provider.available_models().await
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use medical_core::types::Role;

    use crate::commands::chat::stream::chat_cancel_stream_inner;
    use crate::commands::chat::test_support::{
        ScriptedChatProvider, build_chat_test_state, build_state_with_custom_provider, user_msg,
    };

    use super::*;

    #[tokio::test]
    async fn chat_send_returns_endpoint_offline_when_ai_unreachable() {
        let (state, _tmp) = build_chat_test_state("ollama", "192.0.2.1", 11434).await;

        let start = std::time::Instant::now();
        let result = chat_send_inner(&state, vec![user_msg("Hello")], None, None).await;
        crate::commands::generation::test_helpers::assert_endpoint_offline(result, "Ollama", start);
    }

    #[tokio::test]
    async fn chat_with_agent_inner_returns_endpoint_offline_when_ai_unreachable() {
        let (state, _tmp) = build_chat_test_state("ollama", "192.0.2.1", 11434).await;

        let start = std::time::Instant::now();
        let result =
            chat_with_agent_inner(&state, "Hello".to_string(), "chat".to_string(), None).await;
        crate::commands::generation::test_helpers::assert_endpoint_offline(result, "Ollama", start);
        assert!(
            state.chat_agent_cancels.lock().unwrap().is_empty(),
            "agent cancel slot must be cleaned up after preflight failure"
        );
    }

    #[tokio::test]
    async fn list_models_exact_lookup_and_chat_dispatches_cfg_provider_and_set_active_bumps_gen() {
        let ollama = Arc::new(ScriptedChatProvider::ok_stream("ollama", vec![]));
        let lmstudio = Arc::new(ScriptedChatProvider::ok_stream("lmstudio", vec![]));
        let state = build_state_with_custom_provider(Arc::clone(&ollama) as _).await;
        {
            let mut reg = state.ai_providers.lock().await;
            reg.register(Arc::clone(&lmstudio) as _);
        }

        let err = list_models_inner(&state, Some("omlx".into()))
            .await
            .expect_err("unregistered provider must fail");
        assert!(err.to_string().contains("not found"), "{err}");

        let lm_models = list_models_inner(&state, Some("lmstudio".into()))
            .await
            .expect("lmstudio registered");
        assert_eq!(lm_models[0].provider, "lmstudio");

        let gen_before = state.ai_generation.load(Ordering::SeqCst);
        assert!(set_active_provider_inner(&state, "lmstudio").await.unwrap());
        assert_eq!(state.ai_generation.load(Ordering::SeqCst), gen_before + 1);
        assert!(
            !set_active_provider_inner(&state, "nonexistent")
                .await
                .unwrap()
        );
        assert_eq!(state.ai_generation.load(Ordering::SeqCst), gen_before + 1);

        let reply = chat_send_inner(&state, vec![user_msg("hi")], None, None)
            .await
            .expect("chat_send succeeds");
        assert_eq!(reply, "reply");
        assert_eq!(ollama.captured_requests.lock().unwrap().len(), 1);
        assert_eq!(lmstudio.captured_requests.lock().unwrap().len(), 0);
    }

    #[tokio::test]
    async fn chat_cancel_stream_none_cancels_inflight_chat_with_agent() {
        let hanging = Arc::new(ScriptedChatProvider::ok_stream("ollama", vec![]));
        let state = Arc::new(build_state_with_custom_provider(hanging).await);

        let state_bg = Arc::clone(&state);
        let task = tokio::spawn(async move {
            chat_with_agent_inner(&state_bg, "Check meds".into(), "chat".into(), None).await
        });

        for _ in 0..50 {
            if !state.chat_agent_cancels.lock().unwrap().is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(!state.chat_agent_cancels.lock().unwrap().is_empty());

        assert!(chat_cancel_stream_inner(&state, None).unwrap());
        let err = task.await.expect("join").expect_err("must cancel");
        assert!(matches!(err, AppError::Cancelled), "got {err:?}");
        assert!(state.chat_agent_cancels.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn chat_with_agent_inner_enforces_max_history_and_drops_orphaned_leading_assistant() {
        let mut provider = ScriptedChatProvider::ok_stream("ollama", vec![]);
        provider.immediate_agent_reply = Some("Agent answer".into());
        let provider = Arc::new(provider);
        let state = build_state_with_custom_provider(Arc::clone(&provider) as _).await;

        // 1. Over-limit payload rejected inside `_inner`.
        let err = chat_with_agent_inner(
            &state,
            "q".repeat(MAX_HISTORY_CHARS + 1),
            "chat".into(),
            None,
        )
        .await
        .expect_err("oversized agent payload must fail inside _inner");
        assert!(err.to_string().contains("too large"), "{err}");

        // 2. Oversized history ending in a large `assistant` turn trims down
        //    WITHOUT leaving an orphaned leading `assistant` before the user turn.
        let history = vec![
            ChatMessageInput {
                role: "user".into(),
                content: "u".repeat(25_000),
            },
            ChatMessageInput {
                role: "assistant".into(),
                content: "a".repeat(45_000),
            },
        ];
        let _ = chat_with_agent_inner(&state, "Follow-up".into(), "chat".into(), Some(history))
            .await
            .expect("agent succeeds");

        let reqs = provider.captured_requests.lock().unwrap();
        assert_eq!(reqs.len(), 1);
        assert_eq!(
            reqs[0].messages.first().map(|m| &m.role),
            Some(&Role::User),
            "conversation must start with Role::User, never an orphaned Role::Assistant: {:?}",
            reqs[0].messages
        );
        assert_eq!(reqs[0].messages.len(), 1);
    }
}
