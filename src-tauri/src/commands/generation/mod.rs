//! Tauri commands for AI-powered document generation (SOAP, referral, letter, synopsis).
//!
//! Each command lives in its own submodule; helpers shared between them sit in
//! [`helpers`]. Tauri command names and the public path
//! `commands::generation::*` are unchanged from the pre-split layout.

use serde::{Deserialize, Serialize};

use medical_core::error::{AppError, AppResult};

use crate::state::AppState;

#[cfg(test)]
mod e2_frontend_bridge_tests;
#[cfg(test)]
mod e2_journey_tests;
#[cfg(test)]
mod e2_ownership_tests;
pub mod e2_publish;
#[cfg(test)]
mod e2_stt_backup_tests;
pub mod freshness;
#[cfg(test)]
pub mod freshness_acceptance;
#[cfg(test)]
pub mod freshness_acceptance2;
mod helpers;
pub mod letter;
pub mod letter_writer;
pub mod peer_discussion;
pub mod referral;
pub mod soap;
#[cfg(feature = "synthetic-native")]
pub(crate) mod stage19;
pub(super) mod stream;
pub mod synopsis;
#[cfg(test)]
pub(crate) mod test_helpers;

// Re-exposed for `commands::pipeline`, which validates the same payload before
// kicking off its own generation flow.
pub(super) use helpers::validate_patient_context;

// Re-exposed for `commands::letter_audiences`, which shares the exact same
// character-count cap on audience prompts as generation time.
pub(crate) use helpers::ensure_audience_prompt_within_cap;

// Re-exposed for `commands::ocr`, which needs to resolve the configured AI
// provider before calling the OCR pipeline.

// ---------------------------------------------------------------------------
// Input size bounds
// ---------------------------------------------------------------------------

/// Maximum size of a user-supplied `context` string (roughly ~12k tokens).
/// Prevents pasting multi-megabyte documents that would blow past provider
/// token limits or cause excessive memory usage.
pub(crate) const MAX_CONTEXT_CHARS: usize = 50_000;

/// Maximum length of a `letter_type` field (e.g. "Follow-up & Return-to-Work").
pub(super) const MAX_LETTER_TYPE_CHARS: usize = 120;

/// Per-list item count cap on `PatientContext`. Generous against realistic
/// clinical input; exists to reject pathological payloads.
pub(super) const PATIENT_CTX_MAX_ITEMS_PER_LIST: usize = 50;

/// Per-item character cap on `PatientContext` entries. A single med string
/// like "Lisinopril 10mg PO daily once in the morning with food" is well
/// under this; an entry over 500 chars is malformed input.
pub(super) const PATIENT_CTX_MAX_ITEM_CHARS: usize = 500;

/// Maximum size of a recording transcript we will send to a provider.
/// A 2-hour transcript at ~150 wpm is ~180k chars; 500k gives comfortable
/// headroom while still catching obviously-corrupt or runaway inputs.
pub(super) const MAX_TRANSCRIPT_CHARS: usize = 500_000;

/// Maximum size of a SOAP note re-fed into downstream document generation
/// (referral / letter / synopsis). SOAP notes are AI-generated, so this is
/// a sanity upper bound rather than an expected boundary.
pub(super) const MAX_SOAP_NOTE_CHARS: usize = 500_000;

/// Maximum size of a source document (e.g. OCR'd text) accepted by the
/// standalone Letter Writer. Multi-page scans can run long, so this matches
/// the SOAP/transcript headroom; it exists to reject pathological input.
pub(super) const MAX_DOCUMENT_CHARS: usize = 500_000;

// ---------------------------------------------------------------------------
// Progress event payload
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct GenerationProgress {
    #[serde(rename = "type")]
    pub doc_type: String,
    pub status: String,
    pub recording_id: String,
    /// Omitted from the JSON when absent; defaults back to `None` on
    /// deserialize (the mobile registry ignores it either way).
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub progress: Option<GenerationProgressStats>,
}

/// Live throughput stats for an in-flight streaming generation.
/// Counts and durations only — never content (AGENTS.md PHI rule).
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub(crate) struct GenerationProgressStats {
    /// Approximate tokens streamed so far (one SSE delta ≈ one token;
    /// the persisted generation stat remains exact via the usage chunk).
    pub tokens: u64,
    /// Ms since the first streamed chunk.
    pub elapsed_ms: u64,
    /// Tokens/sec since the first streamed chunk.
    pub tokens_per_second: f64,
}

/// Typed producer outcome crossing Rust → Tauri IPC → TypeScript (W1).
///
/// `"applied"` — output auto-applied cleanly (text is the generated text).
/// `"draft_retained"` — clinician edits were kept; the output is stored as
/// an encrypted `unapplied` draft (`draft_id` names it).
/// `"preservation_failed"` — the output could not be persisted; it is held
/// in bounded session retry memory (`job_id` names it; Retry Save Draft).
///
/// No caller receives a bare `Ok(String)` for a non-applied outcome, and
/// no consumer may show a success toast/chime for a non-applied outcome.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct GenerationOutcome {
    pub outcome: String,
    pub text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub draft_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub job_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub conflict_reason: Option<String>,
}

impl GenerationOutcome {
    pub(crate) fn applied(text: String) -> Self {
        Self {
            outcome: "applied".into(),
            text,
            draft_id: None,
            job_id: None,
            conflict_reason: None,
        }
    }

    pub(crate) fn draft_retained(
        text: String,
        draft_id: impl Into<String>,
        conflict_reason: impl Into<String>,
    ) -> Self {
        Self {
            outcome: "draft_retained".into(),
            text,
            draft_id: Some(draft_id.into()),
            job_id: None,
            conflict_reason: Some(conflict_reason.into()),
        }
    }

    pub(crate) fn preservation_failed(
        text: String,
        job_id: impl Into<String>,
        conflict_reason: impl Into<String>,
    ) -> Self {
        Self {
            outcome: "preservation_failed".into(),
            text,
            draft_id: None,
            job_id: Some(job_id.into()),
            conflict_reason: Some(conflict_reason.into()),
        }
    }

    pub(crate) fn is_applied(&self) -> bool {
        self.outcome == "applied"
    }
}

/// Emit the truthful terminal `generation-progress` status for a typed
/// producer outcome (W1): `completed` ONLY for `applied`; the distinct
/// `draft_retained` / `preservation_failed` statuses otherwise — never a
/// misleading "completed" for non-applied output.
pub(super) fn emit_outcome_progress(
    app: &tauri::AppHandle,
    doc_type: &str,
    recording_id: &str,
    outcome: &GenerationOutcome,
) {
    use tauri::{Emitter, Manager};
    if outcome.is_applied()
        && let Some(state) = app.try_state::<crate::state::AppState>()
    {
        state.notify_content_changed(recording_id);
    }
    let status = match outcome.outcome.as_str() {
        "applied" => crate::job_stages::COMPLETED,
        "draft_retained" => crate::job_stages::DRAFT_RETAINED,
        "preservation_failed" => crate::job_stages::PRESERVATION_FAILED,
        _ => crate::job_stages::COMPLETED,
    };
    let _ = app.emit(
        "generation-progress",
        GenerationProgress {
            doc_type: doc_type.into(),
            status: status.into(),
            recording_id: recording_id.to_string(),
            progress: None,
        },
    );
}

/// Cancel an in-flight recording document generation (SOAP, referral, letter,
/// synopsis, or peer discussion).
///
/// Returns `Ok(true)` if an active generation for `recording_id` was found and
/// signalled to cancel, or `Ok(false)` if no generation is currently running
/// for that recording (or it was already cancelled).
#[tauri::command]
pub async fn cancel_generation(
    state: tauri::State<'_, AppState>,
    recording_id: String,
) -> AppResult<bool> {
    cancel_generation_inner(&state, &recording_id)
}

pub(crate) fn cancel_generation_inner(state: &AppState, recording_id: &str) -> AppResult<bool> {
    let guard = state
        .generation_locks
        .lock()
        .map_err(|e| AppError::MutexPoisoned(format!("generation_locks: {e}")))?;
    if let Some(token) = guard.get(recording_id) {
        let was_active = !token.is_cancelled();
        token.cancel();
        if was_active {
            tracing::info!(
                recording_id = %recording_id,
                "generation cancellation requested"
            );
        }
        Ok(was_active)
    } else {
        Ok(false)
    }
}

/// `generation-progress` status (and mobile/pipeline stage) for a user-initiated
/// cancellation (`AppError::Cancelled`). Distinct from `job_stages::FAILED` so
/// neither the mobile job registry nor `pipeline.rs` treats cancellation as an
/// unexpected failure.
pub(crate) const STATUS_CANCELLED: &str = "cancelled";

/// Format an error for a `generation-progress` terminal event.
///
/// `AppError::Cancelled` emits the distinct `"cancelled"` status instead of
/// `"failed: Cancelled"`. Other errors emit `"failed: <message>"`, falling back
/// to a kind-tagged placeholder when `unwrap_app_error_message_ref` returns an
/// empty or whitespace-only string so the frontend never sees just `"failed: "`.
pub(super) fn format_progress_error(err: &AppError) -> String {
    if matches!(err, AppError::Cancelled) {
        return STATUS_CANCELLED.to_string();
    }
    let msg = crate::commands::unwrap_app_error_message_ref(err);
    let trimmed = msg.trim();
    if trimmed.is_empty() {
        format!(
            "{}: unknown error ({})",
            crate::job_stages::FAILED,
            err.kind_str()
        )
    } else {
        format!("{}: {}", crate::job_stages::FAILED, trimmed)
    }
}

#[cfg(test)]
mod cancellation_tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use async_trait::async_trait;
    use futures_util::Stream;
    use medical_core::error::{AppError, AppResult};
    use medical_core::types::settings::AppConfig;
    use medical_core::types::{
        CompletionRequest, CompletionResponse, ModelInfo, StreamChunk, ToolCompletionResponse,
        ToolDef, UsageInfo,
    };
    use tokio::sync::Notify;
    use uuid::Uuid;

    use super::helpers::acquire_generation_lock;
    use super::test_helpers::build_test_state_with_provider;
    use super::{cancel_generation_inner, letter, peer_discussion, referral, soap, synopsis};

    /// Provider whose first call emits partial output and stalls until dropped
    /// (cancelled), and whose second call completes cleanly so tests can prove
    /// lock release + immediate retry success.
    struct StallThenCompleteProvider {
        calls: AtomicUsize,
        first_started: Arc<Notify>,
        retry_output: String,
    }

    #[async_trait]
    impl medical_core::traits::AiProvider for StallThenCompleteProvider {
        fn name(&self) -> &str {
            "ollama"
        }

        async fn available_models(&self) -> AppResult<Vec<ModelInfo>> {
            Ok(vec![])
        }

        async fn complete(&self, _req: CompletionRequest) -> AppResult<CompletionResponse> {
            unreachable!("streaming path only")
        }

        async fn complete_stream(
            &self,
            _req: CompletionRequest,
        ) -> AppResult<Box<dyn Stream<Item = AppResult<StreamChunk>> + Send + Unpin>> {
            let call_idx = self.calls.fetch_add(1, Ordering::SeqCst);
            let started = Arc::clone(&self.first_started);
            let retry_output = self.retry_output.clone();
            let stream = async_stream::stream! {
                if call_idx == 0 {
                    yield Ok(StreamChunk::ReasoningDelta { len: 80 });
                    yield Ok(StreamChunk::Delta {
                        text: "PARTIAL_UNPERSISTED_TEXT".into(),
                    });
                    started.notify_one();
                    tokio::time::sleep(std::time::Duration::from_secs(3600)).await;
                } else {
                    yield Ok(StreamChunk::Delta { text: retry_output });
                    yield Ok(StreamChunk::Usage(UsageInfo {
                        prompt_tokens: 16,
                        completion_tokens: 24,
                        total_tokens: 40,
                        decode_tokens_per_second: None,
                    }));
                    yield Ok(StreamChunk::Done);
                }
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

    fn loopback_config() -> AppConfig {
        let mut config = AppConfig::default();
        config.ai_provider = "ollama".to_string();
        config.ollama_host = "localhost".to_string();
        config.ai_model = "llama3".to_string();
        config
    }

    fn seed_soap_note(state: &crate::state::AppState, recording_id: &str) {
        let uuid = Uuid::parse_str(recording_id).expect("uuid");
        let conn = state.db.conn().expect("conn");
        let mut rec =
            medical_db::recordings::RecordingsRepo::get_by_id(&conn, &uuid).expect("recording");
        rec.soap_note = Some("S: Headache.\nA: Tension headache.\nP: Follow up.".to_string());
        medical_db::recordings::RecordingsRepo::update(&conn, &rec).expect("update");
    }

    #[tokio::test]
    async fn cancel_generation_aborts_all_five_generators_releases_lock_and_allows_retry() {
        for doc_type in ["soap", "referral", "letter", "synopsis", "peer_discussion"] {
            let first_started = Arc::new(Notify::new());
            let retry_output = match doc_type {
                "soap" => "S: Retry subjective.\nA: Retry assessment.\nP: Retry plan.",
                "referral" => "Dear Cardiology, retry referral letter.",
                "letter" => "Dear patient, retry follow-up letter.",
                "synopsis" => "Brief retry clinical synopsis.",
                "peer_discussion" => "Discussed with colleague; retry plan agreed.",
                _ => unreachable!(),
            };
            let provider = Arc::new(StallThenCompleteProvider {
                calls: AtomicUsize::new(0),
                first_started: Arc::clone(&first_started),
                retry_output: retry_output.to_string(),
            });
            let (state, recording_id) = build_test_state_with_provider(
                loopback_config(),
                "Patient reports synthetic headache.",
                provider,
            )
            .await;
            if matches!(doc_type, "referral" | "letter" | "synopsis") {
                seed_soap_note(&state, &recording_id);
            }
            let state = Arc::new(state);

            // Idle cancel returns false.
            assert!(
                !cancel_generation_inner(&state, &recording_id).expect("idle cancel"),
                "{doc_type}: idle cancel must return false"
            );

            // Start the first (stalling) generation under the real lock guard.
            let task_state = Arc::clone(&state);
            let task_rid = recording_id.clone();
            let first_run = tokio::spawn(async move {
                let (_lock, cancel_token) = acquire_generation_lock(&task_state, &task_rid)?;
                match doc_type {
                    "soap" => {
                        soap::generate_soap_inner_cancellable(
                            &task_state,
                            None,
                            &task_rid,
                            None,
                            None,
                            None,
                            &cancel_token,
                        )
                        .await
                    }
                    "referral" => {
                        referral::generate_referral_inner(
                            &task_state,
                            None,
                            &task_rid,
                            None,
                            None,
                            None,
                            None,
                            None,
                            &cancel_token,
                        )
                        .await
                    }
                    "letter" => {
                        letter::generate_letter_inner(
                            &task_state,
                            None,
                            &task_rid,
                            None,
                            None,
                            None,
                            None,
                            None,
                            &cancel_token,
                        )
                        .await
                    }
                    "synopsis" => {
                        synopsis::generate_synopsis_inner_cancellable(
                            &task_state,
                            None,
                            &task_rid,
                            &cancel_token,
                        )
                        .await
                    }
                    "peer_discussion" => {
                        peer_discussion::generate_peer_discussion_inner(
                            &task_state,
                            None,
                            &task_rid,
                            "Dr. Smith",
                            "Cardiology",
                            "Follow-up discussion",
                            None,
                            None,
                            None,
                            &cancel_token,
                        )
                        .await
                    }
                    _ => unreachable!(),
                }
            });

            // Wait until the stream is actively stalled after emitting partial text.
            tokio::time::timeout(std::time::Duration::from_secs(5), first_started.notified())
                .await
                .unwrap_or_else(|_| panic!("{doc_type}: stream did not start in time"));

            // While running, a second lock acquisition is rejected.
            assert!(
                acquire_generation_lock(&state, &recording_id).is_err(),
                "{doc_type}: overlapping lock must be rejected while active"
            );

            // Cancel via the public command helper.
            let cancel_start = std::time::Instant::now();
            assert!(
                cancel_generation_inner(&state, &recording_id).expect("active cancel"),
                "{doc_type}: cancel_generation must return true when cancelling an active run"
            );
            // Repeated cancel returns false while unwinding.
            assert!(
                !cancel_generation_inner(&state, &recording_id).expect("duplicate cancel"),
                "{doc_type}: second cancel must return false"
            );

            let first_err = tokio::time::timeout(std::time::Duration::from_secs(5), first_run)
                .await
                .unwrap_or_else(|_| panic!("{doc_type}: cancelled task did not finish promptly"))
                .expect("join")
                .expect_err("cancelled run must return Err");
            assert!(
                matches!(first_err, AppError::Cancelled),
                "{doc_type}: expected AppError::Cancelled, got: {first_err:?}"
            );
            assert!(
                cancel_start.elapsed() < std::time::Duration::from_secs(2),
                "{doc_type}: cancellation must abort promptly"
            );

            // Lock must be released immediately after exit.
            assert!(
                !state
                    .generation_locks
                    .lock()
                    .unwrap()
                    .contains_key(&recording_id),
                "{doc_type}: generation_locks must be released on cancel"
            );
            assert!(
                !cancel_generation_inner(&state, &recording_id).expect("post-cancel idle"),
                "{doc_type}: post-cancel idle must return false"
            );

            // Partial output must NEVER be persisted to the DB.
            {
                let uuid = Uuid::parse_str(&recording_id).expect("uuid");
                let conn = state.db.conn().expect("conn");
                let rec = medical_db::recordings::RecordingsRepo::get_by_id(&conn, &uuid)
                    .expect("recording");
                let persisted = match doc_type {
                    "soap" => rec.soap_note.as_deref(),
                    "referral" => rec.referral.as_deref(),
                    "letter" => rec.letter.as_deref(),
                    "synopsis" => rec.metadata.get("synopsis").and_then(|v| v.as_str()),
                    "peer_discussion" => rec.peer_discussion.as_deref(),
                    _ => unreachable!(),
                };
                assert!(
                    persisted.is_none(),
                    "{doc_type}: partial output must not be persisted on cancel, found: {persisted:?}"
                );
            }

            // Immediate retry acquires the lock and succeeds cleanly.
            let (_retry_lock, retry_token) = acquire_generation_lock(&state, &recording_id)
                .expect("immediate retry acquires released lock");
            let retry_outcome = match doc_type {
                "soap" => soap::generate_soap_inner_cancellable(
                    &state,
                    None,
                    &recording_id,
                    None,
                    None,
                    None,
                    &retry_token,
                )
                .await
                .expect("soap retry succeeds"),
                "referral" => referral::generate_referral_inner(
                    &state,
                    None,
                    &recording_id,
                    None,
                    None,
                    None,
                    None,
                    None,
                    &retry_token,
                )
                .await
                .expect("referral retry succeeds"),
                "letter" => letter::generate_letter_inner(
                    &state,
                    None,
                    &recording_id,
                    None,
                    None,
                    None,
                    None,
                    None,
                    &retry_token,
                )
                .await
                .expect("letter retry succeeds"),
                "synopsis" => synopsis::generate_synopsis_inner_cancellable(
                    &state,
                    None,
                    &recording_id,
                    &retry_token,
                )
                .await
                .expect("synopsis retry succeeds"),
                "peer_discussion" => peer_discussion::generate_peer_discussion_inner(
                    &state,
                    None,
                    &recording_id,
                    "Dr. Smith",
                    "Cardiology",
                    "Follow-up discussion",
                    None,
                    None,
                    None,
                    &retry_token,
                )
                .await
                .expect("peer_discussion retry succeeds"),
                _ => unreachable!(),
            };
            assert!(
                retry_outcome.is_applied(),
                "{doc_type}: retry outcome must be applied"
            );
            assert!(
                !retry_outcome.text.contains("PARTIAL_UNPERSISTED_TEXT"),
                "{doc_type}: retry output must not contain cancelled partial text"
            );
        }
    }

    #[test]
    fn format_progress_error_emits_distinct_cancelled_status() {
        assert_eq!(
            super::format_progress_error(&AppError::Cancelled),
            super::STATUS_CANCELLED
        );
        let failed = super::format_progress_error(&AppError::ai_provider("timeout"));
        assert!(
            failed.starts_with("failed: "),
            "non-cancel error must keep failed prefix, got: {failed}"
        );
    }

    /// Provider that emits a valid single-chunk completion and optionally
    /// cancels a token immediately after yielding `Done` (to deterministically
    /// hit the post-stream, pre-publish cancellation window).
    struct InstantCompleteProvider {
        output: String,
        cancel_after_done: Option<tokio_util::sync::CancellationToken>,
    }

    #[async_trait]
    impl medical_core::traits::AiProvider for InstantCompleteProvider {
        fn name(&self) -> &str {
            "ollama"
        }

        async fn available_models(&self) -> AppResult<Vec<ModelInfo>> {
            Ok(vec![])
        }

        async fn complete(&self, _req: CompletionRequest) -> AppResult<CompletionResponse> {
            unreachable!("streaming path only")
        }

        async fn complete_stream(
            &self,
            _req: CompletionRequest,
        ) -> AppResult<Box<dyn Stream<Item = AppResult<StreamChunk>> + Send + Unpin>> {
            let output = self.output.clone();
            let cancel_after_done = self.cancel_after_done.clone();
            struct CancelOnDrop(Option<tokio_util::sync::CancellationToken>);
            impl Drop for CancelOnDrop {
                fn drop(&mut self) {
                    if let Some(tok) = self.0.take() {
                        tok.cancel();
                    }
                }
            }
            let stream = async_stream::stream! {
                let _cancel_on_drop = CancelOnDrop(cancel_after_done);
                yield Ok(StreamChunk::Delta { text: output });
                yield Ok(StreamChunk::Usage(UsageInfo {
                    prompt_tokens: 10,
                    completion_tokens: 15,
                    total_tokens: 25,
                    decode_tokens_per_second: None,
                }));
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

    #[tokio::test]
    async fn commit_to_publish_disarms_cancel_and_honors_late_pre_publish_cancel_for_all_five_generators()
     {
        for doc_type in ["soap", "referral", "letter", "synopsis", "peer_discussion"] {
            let body = match doc_type {
                "soap" => "S: Headache.\nA: Tension headache.\nP: Rest.",
                "referral" => "Dear Cardiology, please evaluate.",
                "letter" => "Dear patient, follow up in two weeks.",
                "synopsis" => "Brief clinical synopsis.",
                "peer_discussion" => "Discussed management with colleague.",
                _ => unreachable!(),
            };

            // 1. Once a generator enters `run_producer_publish`, `cancel_generation`
            //    MUST return `Ok(false)` (disarmed) while overlapping locks remain
            //    rejected until publication finishes and the guard drops.
            let provider = Arc::new(InstantCompleteProvider {
                output: body.to_string(),
                cancel_after_done: None,
            });
            let (state, recording_id) = build_test_state_with_provider(
                loopback_config(),
                "Patient reports synthetic headache.",
                provider,
            )
            .await;
            if matches!(doc_type, "referral" | "letter" | "synopsis") {
                seed_soap_note(&state, &recording_id);
            }
            let state = Arc::new(state);
            let (entered, release, _complete) = state.edit_coordinator.pause_next_publication();

            let task_state = Arc::clone(&state);
            let task_rid = recording_id.clone();
            let publish_run = tokio::spawn(async move {
                let (_lock, cancel_token) = acquire_generation_lock(&task_state, &task_rid)?;
                match doc_type {
                    "soap" => {
                        soap::generate_soap_inner_cancellable(
                            &task_state,
                            None,
                            &task_rid,
                            None,
                            None,
                            None,
                            &cancel_token,
                        )
                        .await
                    }
                    "referral" => {
                        referral::generate_referral_inner(
                            &task_state,
                            None,
                            &task_rid,
                            None,
                            None,
                            None,
                            None,
                            None,
                            &cancel_token,
                        )
                        .await
                    }
                    "letter" => {
                        letter::generate_letter_inner(
                            &task_state,
                            None,
                            &task_rid,
                            None,
                            None,
                            None,
                            None,
                            None,
                            &cancel_token,
                        )
                        .await
                    }
                    "synopsis" => {
                        synopsis::generate_synopsis_inner_cancellable(
                            &task_state,
                            None,
                            &task_rid,
                            &cancel_token,
                        )
                        .await
                    }
                    "peer_discussion" => {
                        peer_discussion::generate_peer_discussion_inner(
                            &task_state,
                            None,
                            &task_rid,
                            "Dr. Smith",
                            "Cardiology",
                            "Follow-up discussion",
                            None,
                            None,
                            None,
                            &cancel_token,
                        )
                        .await
                    }
                    _ => unreachable!(),
                }
            });

            tokio::time::timeout(std::time::Duration::from_secs(5), entered)
                .await
                .unwrap_or_else(|_| panic!("{doc_type}: did not reach run_producer_publish"))
                .expect("entered channel");

            assert!(
                !cancel_generation_inner(&state, &recording_id).expect("cancel during publish"),
                "{doc_type}: cancel_generation must return Ok(false) once committed to publish"
            );
            assert!(
                acquire_generation_lock(&state, &recording_id).is_err(),
                "{doc_type}: overlapping generation must still be rejected during publish"
            );

            let _ = release.send(());
            let outcome = tokio::time::timeout(std::time::Duration::from_secs(5), publish_run)
                .await
                .unwrap_or_else(|_| panic!("{doc_type}: publish did not finish"))
                .expect("join")
                .expect("publish succeeds");
            assert!(
                outcome.is_applied(),
                "{doc_type}: committed publish must complete cleanly"
            );
            assert!(
                !state
                    .generation_locks
                    .lock()
                    .unwrap()
                    .contains_key(&recording_id),
                "{doc_type}: lock must be released after publish"
            );

            // 2. Late cancel arriving right after streaming completes (before
            //    `commit_generation_to_publish` / `enter_publication`) MUST abort
            //    with `AppError::Cancelled` and persist nothing.
            let late_cancel_token = tokio_util::sync::CancellationToken::new();
            let late_provider = Arc::new(InstantCompleteProvider {
                output: body.to_string(),
                cancel_after_done: Some(late_cancel_token.clone()),
            });
            let (state2, rid2) = build_test_state_with_provider(
                loopback_config(),
                "Patient reports synthetic headache.",
                late_provider,
            )
            .await;
            if matches!(doc_type, "referral" | "letter" | "synopsis") {
                seed_soap_note(&state2, &rid2);
            }
            let late_res = match doc_type {
                "soap" => {
                    soap::generate_soap_inner_cancellable(
                        &state2,
                        None,
                        &rid2,
                        None,
                        None,
                        None,
                        &late_cancel_token,
                    )
                    .await
                }
                "referral" => {
                    referral::generate_referral_inner(
                        &state2,
                        None,
                        &rid2,
                        None,
                        None,
                        None,
                        None,
                        None,
                        &late_cancel_token,
                    )
                    .await
                }
                "letter" => {
                    letter::generate_letter_inner(
                        &state2,
                        None,
                        &rid2,
                        None,
                        None,
                        None,
                        None,
                        None,
                        &late_cancel_token,
                    )
                    .await
                }
                "synopsis" => {
                    synopsis::generate_synopsis_inner_cancellable(
                        &state2,
                        None,
                        &rid2,
                        &late_cancel_token,
                    )
                    .await
                }
                "peer_discussion" => {
                    peer_discussion::generate_peer_discussion_inner(
                        &state2,
                        None,
                        &rid2,
                        "Dr. Smith",
                        "Cardiology",
                        "Follow-up discussion",
                        None,
                        None,
                        None,
                        &late_cancel_token,
                    )
                    .await
                }
                _ => unreachable!(),
            };
            assert!(
                matches!(late_res, Err(AppError::Cancelled)),
                "{doc_type}: late pre-publish cancel must return AppError::Cancelled, got: {late_res:?}"
            );
            let uuid2 = Uuid::parse_str(&rid2).expect("uuid");
            let conn = state2.db.conn().expect("conn");
            let rec = medical_db::recordings::RecordingsRepo::get_by_id(&conn, &uuid2)
                .expect("recording");
            let persisted = match doc_type {
                "soap" => rec.soap_note.as_deref(),
                "referral" => rec.referral.as_deref(),
                "letter" => rec.letter.as_deref(),
                "synopsis" => rec.metadata.get("synopsis").and_then(|v| v.as_str()),
                "peer_discussion" => rec.peer_discussion.as_deref(),
                _ => unreachable!(),
            };
            assert!(
                persisted.is_none(),
                "{doc_type}: late pre-publish cancel must not persist output, found: {persisted:?}"
            );
        }
    }
}
