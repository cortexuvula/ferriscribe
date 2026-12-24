//! Agent orchestration engine.
//!
//! The [`AgentOrchestrator`] drives the multi-step reasoning loop: it builds
//! a message list from the [`AgentContext`], then iteratively calls the AI
//! provider with tool definitions, executes any tool calls the provider
//! requests, and feeds results back until the provider produces a final
//! text-only response (or the iteration limit is hit).

use std::time::Instant;

use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};

use medical_core::{
    error::{AppError, AppResult},
    traits::{Agent, AiProvider},
    types::{
        AgentContext, AgentResponse, AgentToolCallRecord, CompletionRequest, Message,
        MessageContent, Role, ToolDef, UsageInfo, settings::IcdVersion,
    },
};

use crate::tools::ToolRegistry;

/// Map the configured [`IcdVersion`] to the `version` parameter accepted by
/// `search_icd_codes`.
fn icd_version_tool_arg(version: &IcdVersion) -> &'static str {
    match version {
        IcdVersion::Icd9 => "ICD-9",
        IcdVersion::Icd10 => "ICD-10",
        IcdVersion::Icd11 => "ICD-11",
        IcdVersion::Both => "both",
    }
}

/// Per-request system-prompt directive informing the agent which ICD coding
/// standard the clinician has configured in Settings.
fn icd_version_system_directive(version: &IcdVersion) -> &'static str {
    match version {
        IcdVersion::Icd9 => {
            "Active ICD coding standard: ICD-9 (BC MSP). When providing diagnostic codes or calling `search_icd_codes`, default to ICD-9 unless the user explicitly asks for another standard."
        }
        IcdVersion::Icd10 => {
            "Active ICD coding standard: ICD-10 (ICD-10-CM). When providing diagnostic codes or calling `search_icd_codes`, default to ICD-10 unless the user explicitly asks for another standard."
        }
        IcdVersion::Icd11 => {
            "Active ICD coding standard: ICD-11 (WHO MMS). When providing diagnostic codes or calling `search_icd_codes`, default to ICD-11 unless the user explicitly asks for another standard."
        }
        IcdVersion::Both => {
            "Active ICD coding standard: ICD-9 (BC MSP) and ICD-10 (ICD-10-CM). When providing diagnostic codes or calling `search_icd_codes`, default to both ICD-9 and ICD-10 unless the user explicitly asks for another standard."
        }
    }
}

/// Tailor per-request `ToolDef` metadata so `search_icd_codes` advertises the
/// user's configured `icd_version` as its default.
fn tailor_tool_defs(defs: Vec<ToolDef>, version: &IcdVersion) -> Vec<ToolDef> {
    let default_arg = icd_version_tool_arg(version);
    defs.into_iter()
        .map(|mut def| {
            if def.name == "search_icd_codes" {
                def.description = format!(
                    "Search offline ICD-9 (BC MSP), ICD-10-CM, and WHO ICD-11 MMS diagnostic codes by description or code. Defaults to {default_arg} per current settings."
                );
                if let Some(version_prop) = def
                    .parameters
                    .get_mut("properties")
                    .and_then(|p| p.get_mut("version"))
                    .and_then(|v| v.as_object_mut())
                {
                    version_prop.insert("default".to_string(), serde_json::json!(default_arg));
                    version_prop.insert(
                        "description".to_string(),
                        serde_json::json!(format!(
                            "Code system to search: 'ICD-9', 'ICD-10', 'ICD-11', 'both' (ICD-9 + ICD-10), or 'all' (default: '{default_arg}')"
                        )),
                    );
                }
            }
            def
        })
        .collect()
}

/// Inject the configured `icd_version` into `search_icd_codes` calls whenever
/// the model omits `"version"` (or passes null / blank). Explicit overrides
/// from the model (e.g. `"ICD-9"` when the user asked for ICD-9) are preserved.
fn prepare_tool_arguments(
    tool_name: &str,
    mut args: serde_json::Value,
    version: &IcdVersion,
) -> serde_json::Value {
    if tool_name == "search_icd_codes"
        && let Some(obj) = args.as_object_mut()
    {
        let missing_or_blank = match obj.get("version") {
            None => true,
            Some(serde_json::Value::Null) => true,
            Some(serde_json::Value::String(s)) => s.trim().is_empty(),
            Some(_) => false,
        };
        if missing_or_blank {
            obj.insert(
                "version".to_string(),
                serde_json::json!(icd_version_tool_arg(version)),
            );
        }
    }
    args
}

/// Maximum number of tool-use iterations before aborting.
///
/// If the model keeps requesting tool calls without producing a final text
/// response after this many rounds, the orchestrator returns
/// [`AppError::Agent`] with a "max iterations" message.
const MAX_ITERATIONS: u32 = 10;

/// Maximum byte length of a single tool output appended back into the
/// conversation history (~8k tokens). Prevents a verbose tool result across
/// multiple iterations from blowing the model's context window.
const MAX_TOOL_OUTPUT_BYTES: usize = 32_000;

/// Truncate an oversized tool output at a valid UTF-8 character boundary.
fn truncate_tool_output(content: String) -> String {
    if content.len() <= MAX_TOOL_OUTPUT_BYTES {
        return content;
    }
    let mut end = MAX_TOOL_OUTPUT_BYTES;
    while end > 0 && !content.is_char_boundary(end) {
        end -= 1;
    }
    let mut truncated = content[..end].to_string();
    truncated.push_str("\n[Tool output truncated to fit context budget]");
    truncated
}

/// Drives an [`Agent`] through a reasoning + tool-use loop, delegating
/// AI completions to an [`AiProvider`] and tool execution to a [`ToolRegistry`].
///
/// # Lifecycle
///
/// 1. Construct with a [`ToolRegistry`] (typically [`ToolRegistry::with_defaults()`]).
/// 2. Call [`execute()`](Self::execute) for each user turn, passing the agent,
///    context, provider, model name, temperature, and a cancellation token.
/// 3. The orchestrator returns an [`AgentResponse`] containing the final text,
///    all tool-call records, cumulative token usage, and iteration count.
///
/// The orchestrator is stateless across calls — all per-turn state lives in
/// local variables inside `execute()`.
pub struct AgentOrchestrator {
    tool_registry: ToolRegistry,
}

impl AgentOrchestrator {
    /// Create a new orchestrator with the given tool registry.
    ///
    /// The registry determines which tools are available during execution.
    /// Use [`ToolRegistry::with_defaults()`] to get all five built-in tools,
    /// or [`ToolRegistry::new()`] for an empty registry you populate yourself.
    pub fn new(tool_registry: ToolRegistry) -> Self {
        Self { tool_registry }
    }

    /// Execute an agent run for the given context using the provided AI provider.
    ///
    /// Builds the message list from context, then iterates:
    /// 1. Call provider with tool definitions
    /// 2. If the provider requests tool calls, execute them and append results
    /// 3. If no tool calls remain, return the final response
    ///
    /// # Arguments
    ///
    /// * `agent` — the agent whose system prompt and tool set define this run
    /// * `context` — user message, conversation history, patient/RAG context
    /// * `provider` — the AI provider that handles completion with tool calling
    /// * `model` — model identifier forwarded on every `CompletionRequest`
    /// * `temperature` — sampling temperature forwarded on every request
    /// * `cancel` — token checked at the top of each iteration and after tool
    ///   execution; cancelling aborts the run with [`AppError::Cancelled`]
    ///
    /// # Errors
    ///
    /// Returns [`AppError::Cancelled`] if the token is cancelled,
    /// [`AppError::Agent`] if `MAX_ITERATIONS` is exceeded, or the underlying
    /// provider error if a completion call fails.
    ///
    /// `model` is the model identifier to pass into every `CompletionRequest`.
    /// `temperature` is the sampling temperature forwarded on every request.
    /// Callers should source both from user settings for the active provider.
    pub async fn execute(
        &self,
        agent: &dyn Agent,
        context: AgentContext,
        provider: &dyn AiProvider,
        model: &str,
        temperature: f32,
        cancel: CancellationToken,
    ) -> AppResult<AgentResponse> {
        // Get only the tools that are both requested by the agent and present in the registry,
        // tailoring `search_icd_codes` to advertise the per-request `icd_version`.
        let agent_tool_defs = agent.available_tools();
        let available_tool_defs = tailor_tool_defs(
            agent_tool_defs
                .iter()
                .filter(|def| self.tool_registry.get(&def.name).is_some())
                .cloned()
                .collect(),
            &context.icd_version,
        );

        // Fold agent prompt, ICD directive, patient context, and RAG excerpts
        // into ONE leading system prompt so strict local Jinja templates that
        // reject multiple `system` messages accept every agent turn.
        let effective_system_prompt = build_system_prompt(agent.system_prompt(), &context);

        // Build the initial conversational message list (history + user turn)
        let mut messages = build_messages(&context);

        let mut tool_calls_made: Vec<AgentToolCallRecord> = Vec::new();
        let mut total_usage = UsageInfo::default();
        let mut iterations: u32 = 0;

        loop {
            // Check for cancellation at the top of each iteration
            if cancel.is_cancelled() {
                return Err(AppError::Cancelled);
            }

            if iterations >= MAX_ITERATIONS {
                warn!(
                    "Agent '{}' reached max iterations ({})",
                    agent.name(),
                    MAX_ITERATIONS
                );
                return Err(AppError::agent(format!(
                    "max iterations ({}) reached without a final response",
                    MAX_ITERATIONS
                )));
            }

            iterations += 1;

            let request = CompletionRequest {
                model: model.to_string(),
                messages: messages.clone(),
                temperature: Some(temperature),
                max_tokens: Some(4096),
                system_prompt: Some(effective_system_prompt.clone()),
                reasoning_effort: None,
                timeout: None,
            };

            debug!(
                "Agent '{}' iteration {} — calling provider with {} tool(s)",
                agent.name(),
                iterations,
                available_tool_defs.len()
            );

            let response = tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err(AppError::Cancelled),
                res = provider.complete_with_tools(request, available_tool_defs.clone()) => res?,
            };

            // Accumulate token usage (saturating to avoid overflow on long sessions)
            total_usage.prompt_tokens = total_usage
                .prompt_tokens
                .saturating_add(response.usage.prompt_tokens);
            total_usage.completion_tokens = total_usage
                .completion_tokens
                .saturating_add(response.usage.completion_tokens);
            total_usage.total_tokens = total_usage
                .total_tokens
                .saturating_add(response.usage.total_tokens);

            if response.tool_calls.is_empty() {
                // No tool calls — this is the final response
                let content = response.content.unwrap_or_default();
                return Ok(AgentResponse {
                    content,
                    tool_calls_made,
                    usage: total_usage,
                    iterations,
                });
            }

            // Append the assistant message that contains the tool call requests.
            // The tool_calls field is required by OpenAI/Anthropic so that subsequent
            // tool-result messages can reference the tool_call_id.
            let assistant_content = response.content.clone().unwrap_or_default();
            messages.push(Message {
                role: Role::Assistant,
                content: MessageContent::Text(assistant_content),
                tool_calls: response.tool_calls.clone(),
            });

            // Execute each requested tool call
            for tool_call in &response.tool_calls {
                if cancel.is_cancelled() {
                    return Err(AppError::Cancelled);
                }

                let start = Instant::now();
                let (effective_args, tool_result) = if let Some(parse_err) = tool_call
                    .arguments
                    .get("__malformed_json_error")
                    .and_then(|v| v.as_str())
                {
                    (
                        tool_call.arguments.clone(),
                        medical_core::types::ToolOutput::error(format!(
                            "{parse_err}. Retry the tool call with valid JSON arguments."
                        )),
                    )
                } else {
                    let effective_args = prepare_tool_arguments(
                        &tool_call.name,
                        tool_call.arguments.clone(),
                        &context.icd_version,
                    );
                    let result = match self.tool_registry.get(&tool_call.name) {
                        Some(tool) => tokio::select! {
                            biased;
                            _ = cancel.cancelled() => return Err(AppError::Cancelled),
                            res = tool.execute(effective_args.clone()) => {
                                res.unwrap_or_else(|e| {
                                    medical_core::types::ToolOutput::error(e.to_string())
                                })
                            }
                        },
                        None => medical_core::types::ToolOutput::error(format!(
                            "Tool '{}' not found in registry",
                            tool_call.name
                        )),
                    };
                    (effective_args, result)
                };

                let duration_ms = start.elapsed().as_millis() as u64;

                debug!(
                    "Tool '{}' executed in {}ms, is_error={}",
                    tool_call.name, duration_ms, tool_result.is_error
                );

                // Record the tool call for the response
                tool_calls_made.push(AgentToolCallRecord {
                    tool_name: tool_call.name.clone(),
                    arguments: effective_args,
                    result: tool_result.clone(),
                    duration_ms,
                });

                // Append bounded tool result as a tool message
                messages.push(Message {
                    role: Role::Tool,
                    content: MessageContent::ToolResult {
                        tool_call_id: tool_call.id.clone(),
                        content: truncate_tool_output(tool_result.content),
                    },
                    tool_calls: vec![],
                });
            }

            // Check cancellation again after tool execution
            if cancel.is_cancelled() {
                return Err(AppError::Cancelled);
            }
        }
    }
}

/// Assemble the single leading system prompt for an agent turn:
/// base agent instructions + ICD coding standard directive + optional patient
/// context + optional RAG excerpts. Keeping all system context inside one
/// `system_prompt` guarantees strict Jinja chat templates (which often reject
/// multiple `Role::System` messages) never fail with HTTP 400.
fn build_system_prompt(base_prompt: &str, context: &AgentContext) -> String {
    let mut prompt = format!(
        "{base_prompt}\n\n{}",
        icd_version_system_directive(&context.icd_version)
    );

    if let Some(patient) = &context.patient_context {
        prompt.push_str("\n\nPatient Context:\n");
        if let Some(name) = &patient.patient_name {
            prompt.push_str(&format!("- Name: {name}\n"));
        }
        if !patient.medications.is_empty() {
            prompt.push_str(&format!(
                "- Current medications: {}\n",
                patient.medications.join(", ")
            ));
        }
        if !patient.conditions.is_empty() {
            prompt.push_str(&format!(
                "- Known conditions: {}\n",
                patient.conditions.join(", ")
            ));
        }
        if !patient.allergies.is_empty() {
            prompt.push_str(&format!("- Allergies: {}\n", patient.allergies.join(", ")));
        }
        if !patient.prior_soap_notes.is_empty() {
            prompt.push_str(&format!(
                "- Prior SOAP notes available: {}\n",
                patient.prior_soap_notes.len()
            ));
        }
    }

    if !context.rag_context.is_empty() {
        let rag_text = context
            .rag_context
            .iter()
            .map(|r| format!("[Source: score={:.2}]\n{}", r.score, r.content))
            .collect::<Vec<_>>()
            .join("\n\n");
        prompt.push_str(&format!(
            "\n\nRelevant knowledge base excerpts:\n\n{rag_text}"
        ));
    }

    prompt
}

/// Build the conversational message list from the agent context:
/// 1. Conversation history (verbatim)
/// 2. The current user message as a `User` message
///
/// Patient and RAG context are folded into [`build_system_prompt`] so only one
/// leading `system` message is ever sent on the wire.
fn build_messages(context: &AgentContext) -> Vec<Message> {
    let mut messages: Vec<Message> = Vec::with_capacity(context.conversation_history.len() + 1);
    messages.extend(context.conversation_history.clone());
    messages.push(Message {
        role: Role::User,
        content: MessageContent::Text(context.user_message.clone()),
        tool_calls: vec![],
    });
    messages
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::ToolRegistry;

    #[test]
    fn orchestrator_creates() {
        let registry = ToolRegistry::with_defaults();
        let orchestrator = AgentOrchestrator::new(registry);
        // Verify the orchestrator was constructed without panicking
        // and holds the registry (indirectly via tool access)
        let _ = orchestrator;
    }

    #[test]
    fn orchestrator_default_registry() {
        let registry = ToolRegistry::default();
        let orchestrator = AgentOrchestrator::new(registry);
        let _ = orchestrator;
    }

    #[test]
    fn build_messages_empty_context() {
        let context = AgentContext {
            user_message: "What is the treatment for hypertension?".into(),
            conversation_history: vec![],
            patient_context: None,
            rag_context: vec![],
            recording: None,
            icd_version: IcdVersion::default(),
        };
        let messages = build_messages(&context);
        // Should have exactly 1 message: the user message
        assert_eq!(messages.len(), 1);
        assert!(matches!(messages[0].role, Role::User));
    }

    #[test]
    fn build_messages_with_patient_context() {
        use medical_core::types::PatientContext;

        let context = AgentContext {
            user_message: "Check drug interactions".into(),
            conversation_history: vec![],
            patient_context: Some(PatientContext {
                patient_name: Some("John Doe".into()),
                prior_soap_notes: vec![],
                medications: vec!["warfarin".into(), "aspirin".into()],
                conditions: vec!["atrial fibrillation".into()],
                allergies: vec!["penicillin".into()],
            }),
            rag_context: vec![],
            recording: None,
            icd_version: IcdVersion::default(),
        };
        let sys = build_system_prompt("base", &context);
        assert!(sys.contains("warfarin"));
        assert!(sys.contains("atrial fibrillation"));
        let messages = build_messages(&context);
        // Patient context lives in the single leading system_prompt, not an
        // extra Role::System message.
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].role, Role::User);
    }

    use async_trait::async_trait;
    use futures_core::Stream;
    use medical_core::error::AppResult;
    use medical_core::traits::AiProvider;
    use medical_core::types::{
        CompletionRequest, CompletionResponse, ModelInfo, StreamChunk, ToolCompletionResponse,
        ToolDef, UsageInfo,
    };
    use std::sync::Mutex;

    /// Test double that records every model name and temperature it sees.
    struct ModelCapturingProvider {
        captured_models: Mutex<Vec<String>>,
        captured_temperatures: Mutex<Vec<Option<f32>>>,
    }

    impl ModelCapturingProvider {
        fn new() -> Self {
            Self {
                captured_models: Mutex::new(Vec::new()),
                captured_temperatures: Mutex::new(Vec::new()),
            }
        }
    }

    #[async_trait]
    impl AiProvider for ModelCapturingProvider {
        fn name(&self) -> &str {
            "capturing"
        }
        async fn available_models(&self) -> AppResult<Vec<ModelInfo>> {
            Ok(vec![])
        }
        async fn complete(&self, _req: CompletionRequest) -> AppResult<CompletionResponse> {
            unreachable!("orchestrator uses complete_with_tools")
        }
        async fn complete_stream(
            &self,
            _req: CompletionRequest,
        ) -> AppResult<Box<dyn Stream<Item = AppResult<StreamChunk>> + Send + Unpin>> {
            unreachable!()
        }
        async fn complete_with_tools(
            &self,
            request: CompletionRequest,
            _tools: Vec<ToolDef>,
        ) -> AppResult<ToolCompletionResponse> {
            self.captured_models
                .lock()
                .unwrap()
                .push(request.model.clone());
            self.captured_temperatures
                .lock()
                .unwrap()
                .push(request.temperature);
            Ok(ToolCompletionResponse {
                content: Some("done".into()),
                tool_calls: vec![],
                usage: UsageInfo::default(),
            })
        }
    }

    #[tokio::test]
    async fn execute_forwards_caller_supplied_model() {
        use crate::agents::ChatAgent;
        use medical_core::types::AgentContext;
        use tokio_util::sync::CancellationToken;

        let registry = ToolRegistry::default();
        let orchestrator = AgentOrchestrator::new(registry);
        let provider = ModelCapturingProvider::new();
        let agent = ChatAgent;
        let context = AgentContext {
            user_message: "hi".into(),
            conversation_history: vec![],
            patient_context: None,
            rag_context: vec![],
            recording: None,
            icd_version: IcdVersion::default(),
        };

        let _ = orchestrator
            .execute(
                &agent,
                context,
                &provider,
                "claude-sonnet-4-6",
                0.5,
                CancellationToken::new(),
            )
            .await
            .expect("run");

        let captured_models = provider.captured_models.lock().unwrap();
        assert_eq!(
            captured_models.as_slice(),
            &["claude-sonnet-4-6".to_string()],
            "orchestrator must pass the caller-supplied model, not a hardcoded default"
        );
        let captured_temps = provider.captured_temperatures.lock().unwrap();
        assert_eq!(
            captured_temps.as_slice(),
            &[Some(0.5)],
            "orchestrator must pass the caller-supplied temperature, not a hardcoded default"
        );
    }

    #[tokio::test]
    async fn execute_forwards_caller_supplied_temperature() {
        use crate::agents::ChatAgent;
        use medical_core::types::AgentContext;
        use tokio_util::sync::CancellationToken;

        let registry = ToolRegistry::default();
        let orchestrator = AgentOrchestrator::new(registry);
        let provider = ModelCapturingProvider::new();
        let agent = ChatAgent;
        let context = AgentContext {
            user_message: "hi".into(),
            conversation_history: vec![],
            patient_context: None,
            rag_context: vec![],
            recording: None,
            icd_version: IcdVersion::default(),
        };

        let _ = orchestrator
            .execute(
                &agent,
                context,
                &provider,
                "some-model",
                0.9,
                CancellationToken::new(),
            )
            .await
            .expect("run");

        let captured_temps = provider.captured_temperatures.lock().unwrap();
        assert_eq!(
            captured_temps.as_slice(),
            &[Some(0.9)],
            "orchestrator must not hardcode temperature — it must forward the caller-supplied value"
        );
    }

    /// Test double that emits one `search_icd_codes` tool call on the first
    /// iteration (with caller-configured arguments) and records the system
    /// prompt and `ToolDef`s passed to it.
    struct IcdToolCallingProvider {
        call_args: serde_json::Value,
        calls_issued: Mutex<u32>,
        captured_system_prompts: Mutex<Vec<Option<String>>>,
        captured_tools: Mutex<Vec<Vec<ToolDef>>>,
    }

    impl IcdToolCallingProvider {
        fn new(call_args: serde_json::Value) -> Self {
            Self {
                call_args,
                calls_issued: Mutex::new(0),
                captured_system_prompts: Mutex::new(Vec::new()),
                captured_tools: Mutex::new(Vec::new()),
            }
        }
    }

    #[async_trait]
    impl AiProvider for IcdToolCallingProvider {
        fn name(&self) -> &str {
            "icd-tool-calling"
        }
        async fn available_models(&self) -> AppResult<Vec<ModelInfo>> {
            Ok(vec![])
        }
        async fn complete(&self, _req: CompletionRequest) -> AppResult<CompletionResponse> {
            unreachable!("orchestrator uses complete_with_tools")
        }
        async fn complete_stream(
            &self,
            _req: CompletionRequest,
        ) -> AppResult<Box<dyn Stream<Item = AppResult<StreamChunk>> + Send + Unpin>> {
            unreachable!()
        }
        async fn complete_with_tools(
            &self,
            request: CompletionRequest,
            tools: Vec<ToolDef>,
        ) -> AppResult<ToolCompletionResponse> {
            self.captured_system_prompts
                .lock()
                .unwrap()
                .push(request.system_prompt.clone());
            self.captured_tools.lock().unwrap().push(tools);

            let mut count = self.calls_issued.lock().unwrap();
            *count += 1;
            if *count == 1 {
                Ok(ToolCompletionResponse {
                    content: None,
                    tool_calls: vec![medical_core::types::ToolCall {
                        id: "call_icd_1".into(),
                        name: "search_icd_codes".into(),
                        arguments: self.call_args.clone(),
                    }],
                    usage: UsageInfo::default(),
                })
            } else {
                Ok(ToolCompletionResponse {
                    content: Some("Codes verified.".into()),
                    tool_calls: vec![],
                    usage: UsageInfo::default(),
                })
            }
        }
    }

    #[tokio::test]
    async fn execute_routes_omitted_icd_version_to_configured_standard() {
        use crate::agents::DiagnosticAgent;
        use serde_json::json;

        // Mirrors production wiring in `src-tauri/src/state.rs`:
        // `AgentOrchestrator::new(ToolRegistry::with_defaults())` shared across requests.
        let orchestrator = AgentOrchestrator::new(ToolRegistry::with_defaults());
        let agent = DiagnosticAgent;

        // 1. Settings switched to ICD-10; model omits `version` on `search_icd_codes`.
        let provider_icd10 = IcdToolCallingProvider::new(json!({ "query": "hypertension" }));
        let resp_icd10 = orchestrator
            .execute(
                &agent,
                AgentContext {
                    user_message: "Code essential hypertension".into(),
                    conversation_history: vec![],
                    patient_context: None,
                    rag_context: vec![],
                    recording: None,
                    icd_version: IcdVersion::Icd10,
                },
                &provider_icd10,
                "local-model",
                0.2,
                CancellationToken::new(),
            )
            .await
            .expect("ICD-10 orchestrator run");

        assert_eq!(resp_icd10.tool_calls_made.len(), 1);
        let icd10_record = &resp_icd10.tool_calls_made[0];
        assert!(!icd10_record.result.is_error);
        let icd10_payload: serde_json::Value =
            serde_json::from_str(&icd10_record.result.content).expect("json tool result");
        assert_eq!(icd10_payload["version"], "ICD-10");
        assert!(
            icd10_payload["results"]
                .as_array()
                .unwrap()
                .iter()
                .any(|r| r["code"] == "I10" && r["version"] == "ICD-10"),
            "omitted version under IcdVersion::Icd10 must return ICD-10-CM I10: {icd10_payload}"
        );
        let prompt_10 = provider_icd10.captured_system_prompts.lock().unwrap()[0]
            .clone()
            .unwrap_or_default();
        assert!(prompt_10.contains("ICD-10 (ICD-10-CM)"));
        let tool_10 = provider_icd10.captured_tools.lock().unwrap()[0]
            .iter()
            .find(|t| t.name == "search_icd_codes")
            .cloned()
            .expect("search_icd_codes tool def");
        assert_eq!(
            tool_10.parameters["properties"]["version"]["default"],
            json!("ICD-10")
        );

        // 2. Same orchestrator instance after switching settings to ICD-11; model still omits `version`.
        let provider_icd11 = IcdToolCallingProvider::new(json!({ "query": "hypertension" }));
        let resp_icd11 = orchestrator
            .execute(
                &agent,
                AgentContext {
                    user_message: "Code essential hypertension".into(),
                    conversation_history: vec![],
                    patient_context: None,
                    rag_context: vec![],
                    recording: None,
                    icd_version: IcdVersion::Icd11,
                },
                &provider_icd11,
                "local-model",
                0.2,
                CancellationToken::new(),
            )
            .await
            .expect("ICD-11 orchestrator run");

        assert_eq!(resp_icd11.tool_calls_made.len(), 1);
        let icd11_record = &resp_icd11.tool_calls_made[0];
        assert!(!icd11_record.result.is_error);
        let icd11_payload: serde_json::Value =
            serde_json::from_str(&icd11_record.result.content).expect("json tool result");
        assert_eq!(icd11_payload["version"], "ICD-11");
        let ba00 = icd11_payload["results"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["code"] == "BA00" && r["version"] == "ICD-11")
            .expect("omitted version under IcdVersion::Icd11 must return WHO ICD-11 BA00");
        assert!(
            ba00["uri"]
                .as_str()
                .is_some_and(|u| u.starts_with("http://id.who.int/icd/")),
            "ICD-11 tool result must preserve official WHO URI: {ba00}"
        );
        let prompt_11 = provider_icd11.captured_system_prompts.lock().unwrap()[0]
            .clone()
            .unwrap_or_default();
        assert!(prompt_11.contains("ICD-11 (WHO MMS)"));
        let tool_11 = provider_icd11.captured_tools.lock().unwrap()[0]
            .iter()
            .find(|t| t.name == "search_icd_codes")
            .cloned()
            .expect("search_icd_codes tool def");
        assert_eq!(
            tool_11.parameters["properties"]["version"]["default"],
            json!("ICD-11")
        );

        // 3. Explicit version supplied by the model is respected even when settings say ICD-11.
        let provider_explicit =
            IcdToolCallingProvider::new(json!({ "query": "hypertension", "version": "ICD-9" }));
        let resp_explicit = orchestrator
            .execute(
                &agent,
                AgentContext {
                    user_message: "Give me the BC MSP ICD-9 code for hypertension".into(),
                    conversation_history: vec![],
                    patient_context: None,
                    rag_context: vec![],
                    recording: None,
                    icd_version: IcdVersion::Icd11,
                },
                &provider_explicit,
                "local-model",
                0.2,
                CancellationToken::new(),
            )
            .await
            .expect("explicit ICD-9 override run");
        let explicit_payload: serde_json::Value =
            serde_json::from_str(&resp_explicit.tool_calls_made[0].result.content).unwrap();
        assert_eq!(explicit_payload["version"], "ICD-9");
        assert!(
            explicit_payload["results"]
                .as_array()
                .unwrap()
                .iter()
                .any(|r| r["version"] == "ICD-9")
        );
    }

    #[test]
    fn build_messages_places_system_context_before_conversation_history() {
        use medical_core::types::{PatientContext, RagChunkMetadata, RagResult, SearchSource};

        let context = AgentContext {
            user_message: "Follow-up question".into(),
            conversation_history: vec![
                Message {
                    role: Role::User,
                    content: MessageContent::Text("First question".into()),
                    tool_calls: vec![],
                },
                Message {
                    role: Role::Assistant,
                    content: MessageContent::Text("First answer".into()),
                    tool_calls: vec![],
                },
            ],
            patient_context: Some(PatientContext {
                patient_name: None,
                prior_soap_notes: vec![],
                medications: vec!["lisinopril".into()],
                conditions: vec!["hypertension".into()],
                allergies: vec![],
            }),
            rag_context: vec![RagResult {
                chunk_id: Default::default(),
                document_id: Default::default(),
                content: "Guideline excerpt".into(),
                score: 0.9,
                source: SearchSource::Fused,
                metadata: RagChunkMetadata {
                    document_title: None,
                    chunk_index: 0,
                    total_chunks: 1,
                    page_number: None,
                },
            }],
            recording: None,
            icd_version: IcdVersion::default(),
        };

        let sys = build_system_prompt("base", &context);
        assert!(sys.contains("lisinopril"));
        assert!(sys.contains("Guideline excerpt"));

        let messages = build_messages(&context);
        assert_eq!(messages.len(), 3);
        assert!(
            messages.iter().all(|m| m.role != Role::System),
            "patient/RAG context must be folded into the single leading system_prompt"
        );
        assert_eq!(messages[0].role, Role::User);
        assert_eq!(messages[1].role, Role::Assistant);
        assert_eq!(messages[2].role, Role::User);
    }

    #[tokio::test]
    async fn execute_cancels_while_provider_is_in_flight() {
        use crate::agents::ChatAgent;

        struct HangingProvider;
        #[async_trait]
        impl AiProvider for HangingProvider {
            fn name(&self) -> &str {
                "hanging"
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
                unreachable!()
            }
            async fn complete_with_tools(
                &self,
                _request: CompletionRequest,
                _tools: Vec<ToolDef>,
            ) -> AppResult<ToolCompletionResponse> {
                std::future::pending().await
            }
        }

        let orchestrator = AgentOrchestrator::new(ToolRegistry::new());
        let cancel = CancellationToken::new();
        let cancel_trigger = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(30)).await;
            cancel_trigger.cancel();
        });

        let err = orchestrator
            .execute(
                &ChatAgent,
                AgentContext {
                    user_message: "hi".into(),
                    conversation_history: vec![],
                    patient_context: None,
                    rag_context: vec![],
                    recording: None,
                    icd_version: IcdVersion::default(),
                },
                &HangingProvider,
                "local",
                0.2,
                cancel,
            )
            .await
            .expect_err("cancelled call must return Err");
        assert!(matches!(err, AppError::Cancelled), "got {err:?}");
    }

    #[tokio::test]
    async fn execute_cancels_while_tool_is_in_flight_and_truncates_oversized_tool_output() {
        use crate::agents::ChatAgent;
        use medical_core::traits::Tool;
        use medical_core::types::ToolOutput;
        use std::sync::Arc;

        struct SlowTool;
        #[async_trait]
        impl Tool for SlowTool {
            fn definition(&self) -> ToolDef {
                ToolDef {
                    name: "extract_vitals".into(),
                    description: "slow".into(),
                    parameters: serde_json::json!({}),
                }
            }
            async fn execute(&self, _args: serde_json::Value) -> AppResult<ToolOutput> {
                std::future::pending().await
            }
        }

        struct SingleToolProvider {
            tool_name: &'static str,
            args: serde_json::Value,
            calls: Mutex<u32>,
            seen_tool_results: Mutex<Vec<String>>,
        }
        #[async_trait]
        impl AiProvider for SingleToolProvider {
            fn name(&self) -> &str {
                "single-tool"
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
                unreachable!()
            }
            async fn complete_with_tools(
                &self,
                request: CompletionRequest,
                _tools: Vec<ToolDef>,
            ) -> AppResult<ToolCompletionResponse> {
                for m in &request.messages {
                    if let MessageContent::ToolResult { content, .. } = &m.content {
                        self.seen_tool_results.lock().unwrap().push(content.clone());
                    }
                }
                let mut count = self.calls.lock().unwrap();
                *count += 1;
                if *count == 1 {
                    Ok(ToolCompletionResponse {
                        content: None,
                        tool_calls: vec![medical_core::types::ToolCall {
                            id: "call_1".into(),
                            name: self.tool_name.into(),
                            arguments: self.args.clone(),
                        }],
                        usage: UsageInfo::default(),
                    })
                } else {
                    Ok(ToolCompletionResponse {
                        content: Some("ok".into()),
                        tool_calls: vec![],
                        usage: UsageInfo::default(),
                    })
                }
            }
        }

        // 1. Cancellation during tool execution
        let mut slow_reg = ToolRegistry::new();
        slow_reg.register(Arc::new(SlowTool));
        let slow_orch = AgentOrchestrator::new(slow_reg);
        let cancel = CancellationToken::new();
        let trigger = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(30)).await;
            trigger.cancel();
        });
        let p_slow = SingleToolProvider {
            tool_name: "extract_vitals",
            args: serde_json::json!({"text": "BP 120/80"}),
            calls: Mutex::new(0),
            seen_tool_results: Mutex::new(vec![]),
        };
        let err = slow_orch
            .execute(
                &ChatAgent,
                AgentContext {
                    user_message: "check".into(),
                    conversation_history: vec![],
                    patient_context: None,
                    rag_context: vec![],
                    recording: None,
                    icd_version: IcdVersion::default(),
                },
                &p_slow,
                "local",
                0.2,
                cancel,
            )
            .await
            .expect_err("tool cancel must abort");
        assert!(matches!(err, AppError::Cancelled), "got {err:?}");

        // 2. Oversized tool output truncation (with multi-byte UTF-8 boundary)
        struct HugeTool;
        #[async_trait]
        impl Tool for HugeTool {
            fn definition(&self) -> ToolDef {
                ToolDef {
                    name: "extract_vitals".into(),
                    description: "huge".into(),
                    parameters: serde_json::json!({}),
                }
            }
            async fn execute(&self, _args: serde_json::Value) -> AppResult<ToolOutput> {
                Ok(ToolOutput::success("é".repeat(MAX_TOOL_OUTPUT_BYTES)))
            }
        }
        let mut huge_reg = ToolRegistry::new();
        huge_reg.register(Arc::new(HugeTool));
        let huge_orch = AgentOrchestrator::new(huge_reg);
        let p_huge = SingleToolProvider {
            tool_name: "extract_vitals",
            args: serde_json::json!({"text": "x"}),
            calls: Mutex::new(0),
            seen_tool_results: Mutex::new(vec![]),
        };
        let _ = huge_orch
            .execute(
                &ChatAgent,
                AgentContext {
                    user_message: "check".into(),
                    conversation_history: vec![],
                    patient_context: None,
                    rag_context: vec![],
                    recording: None,
                    icd_version: IcdVersion::default(),
                },
                &p_huge,
                "local",
                0.2,
                CancellationToken::new(),
            )
            .await
            .expect("completes");
        {
            let results = p_huge.seen_tool_results.lock().unwrap();
            assert_eq!(results.len(), 1);
            assert!(results[0].contains("[Tool output truncated"));
            assert!(results[0].len() <= MAX_TOOL_OUTPUT_BYTES + 64);
        }

        // 3. Malformed JSON sentinel turns into actionable ToolOutput::error
        //    WITHOUT mutating the sentinel object with a synthetic `version` key.
        let p_bad_json = SingleToolProvider {
            tool_name: "search_icd_codes",
            args: serde_json::json!({"__malformed_json_error": "Invalid JSON in tool arguments"}),
            calls: Mutex::new(0),
            seen_tool_results: Mutex::new(vec![]),
        };
        let resp = huge_orch
            .execute(
                &ChatAgent,
                AgentContext {
                    user_message: "check".into(),
                    conversation_history: vec![],
                    patient_context: None,
                    rag_context: vec![],
                    recording: None,
                    icd_version: IcdVersion::Icd10,
                },
                &p_bad_json,
                "local",
                0.2,
                CancellationToken::new(),
            )
            .await
            .expect("recovers");
        assert!(resp.tool_calls_made[0].result.is_error);
        assert!(
            resp.tool_calls_made[0]
                .result
                .content
                .contains("valid JSON arguments")
        );
        assert!(
            resp.tool_calls_made[0].arguments.get("version").is_none(),
            "malformed JSON sentinel must not be mutated with synthetic version: {:?}",
            resp.tool_calls_made[0].arguments
        );
    }

    #[tokio::test]
    async fn execute_aborts_when_max_iterations_reached() {
        use crate::agents::ChatAgent;

        struct InfiniteToolProvider {
            calls: Mutex<u32>,
        }
        #[async_trait]
        impl AiProvider for InfiniteToolProvider {
            fn name(&self) -> &str {
                "infinite-tool"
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
                unreachable!()
            }
            async fn complete_with_tools(
                &self,
                _request: CompletionRequest,
                _tools: Vec<ToolDef>,
            ) -> AppResult<ToolCompletionResponse> {
                let mut n = self.calls.lock().unwrap();
                *n += 1;
                Ok(ToolCompletionResponse {
                    content: None,
                    tool_calls: vec![medical_core::types::ToolCall {
                        id: format!("call_{}", *n),
                        name: "extract_vitals".into(),
                        arguments: serde_json::json!({"text": "BP 120/80"}),
                    }],
                    usage: UsageInfo::default(),
                })
            }
        }

        let orchestrator = AgentOrchestrator::new(ToolRegistry::with_offline_clinical_tools());
        let provider = InfiniteToolProvider {
            calls: Mutex::new(0),
        };
        let err = orchestrator
            .execute(
                &ChatAgent,
                AgentContext {
                    user_message: "loop forever".into(),
                    conversation_history: vec![],
                    patient_context: None,
                    rag_context: vec![],
                    recording: None,
                    icd_version: IcdVersion::default(),
                },
                &provider,
                "local",
                0.2,
                CancellationToken::new(),
            )
            .await
            .expect_err("must abort at MAX_ITERATIONS");
        assert!(matches!(err, AppError::Agent { .. }), "got {err:?}");
        assert!(err.to_string().contains("max iterations"), "{err}");
        assert_eq!(*provider.calls.lock().unwrap(), MAX_ITERATIONS);
    }
}
