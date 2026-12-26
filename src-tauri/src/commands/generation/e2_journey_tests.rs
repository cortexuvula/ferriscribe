//! Stage17 R3 producer-level journey tests (C1/C2/W1): the real command
//! flows with mock providers and an injected DB fault — mid-inference
//! clinician edits, registry-dirty frontier rendezvous, the preservation
//! failure → close refusal → retry-save → close-pass sequence, and the
//! pre-inference capacity refusal.

use std::sync::Arc;

use medical_core::error::AppResult;
use medical_core::types::settings::AppConfig;
use medical_core::types::{CompletionRequest, CompletionResponse, ModelInfo, UsageInfo};
use medical_db::recordings::{ProducerPersist, RecordingsRepo};
use uuid::Uuid;

use crate::edit_coordinator::TrustedContext;
use crate::state::AppState;

use super::soap::generate_soap_inner;
use super::test_helpers::build_test_state_with_provider;

/// A mock completion provider that performs a SIDE EFFECT inside its
/// `complete` call — the exact mid-inference window. Used to commit a
/// clinician transcript edit while the SOAP generation is "at the model".
///
/// The target DB/recording are installed AFTER the test state is built
/// (the provider must exist before `build_test_state_with_provider`
/// registers it), hence the OnceLock wiring.
#[derive(Clone, Default)]
struct EditingTargets {
    db: Arc<std::sync::OnceLock<Arc<medical_db::Database>>>,
    recording_id: Arc<std::sync::OnceLock<Uuid>>,
}

struct EditingProvider {
    targets: EditingTargets,
    content: &'static str,
}

#[async_trait::async_trait]
impl medical_core::traits::AiProvider for EditingProvider {
    fn name(&self) -> &str {
        "ollama"
    }

    async fn available_models(&self) -> AppResult<Vec<ModelInfo>> {
        Ok(Vec::new())
    }

    async fn complete(&self, _request: CompletionRequest) -> AppResult<CompletionResponse> {
        // MID-INFERENCE clinician edit: the user types into the transcript
        // while the model is producing the note.
        let db = Arc::clone(
            self.targets
                .db
                .get()
                .expect("editing target db installed before inference"),
        );
        let rid = *self
            .targets
            .recording_id
            .get()
            .expect("editing target recording installed before inference");
        tokio::task::spawn_blocking(move || {
            RecordingsRepo::persist_producer_update(
                &db.conn().unwrap(),
                &rid,
                &ProducerPersist {
                    transcript: Some("clinician mid-generation edit".into()),
                    ..Default::default()
                },
            )
        })
        .await
        .map_err(|e| medical_core::error::AppError::Other(format!("{e}")))??;
        Ok(CompletionResponse {
            content: self.content.into(),
            model: "llama3".into(),
            usage: UsageInfo {
                prompt_tokens: 128,
                completion_tokens: 200,
                total_tokens: 328,
                decode_tokens_per_second: None,
            },
            tool_calls: Vec::new(),
            finish_reason: None,
        })
    }

    async fn complete_stream(
        &self,
        request: CompletionRequest,
    ) -> AppResult<
        Box<
            dyn futures_util::Stream<Item = AppResult<medical_core::types::StreamChunk>>
                + Send
                + Unpin
                + 'static,
        >,
    > {
        // Not exercised by these journeys: serve the single completion as
        // one content chunk (the stream driver folds it to the same text).
        let response = self.complete(request).await?;
        let chunk = medical_core::types::StreamChunk::Delta {
            text: response.content,
        };
        let stream = futures_util::stream::iter(vec![Ok(chunk)]);
        Ok(Box::new(stream))
    }

    async fn complete_with_tools(
        &self,
        _request: CompletionRequest,
        _tools: Vec<medical_core::types::ToolDef>,
    ) -> AppResult<medical_core::types::ToolCompletionResponse> {
        Err(medical_core::error::AppError::ai_provider(
            "EditingProvider does not implement tool completions".to_string(),
        ))
    }
}

fn base_config() -> AppConfig {
    let mut config = AppConfig::default();
    config.ai_provider = "ollama".to_string();
    config.ollama_host = "localhost".to_string();
    config.ai_model = "llama3".to_string();
    config
}

fn recording_uuid(recording_id: &str) -> Uuid {
    Uuid::parse_str(recording_id).expect("uuid")
}

async fn loaded_transcript(state: &AppState, recording_id: &str) -> String {
    let conn = state.db.conn().expect("conn");
    RecordingsRepo::get_by_id(&conn, &recording_uuid(recording_id))
        .expect("recording")
        .transcript
        .expect("transcript")
}

/// E17-3 core journey: a clinician edit that lands DURING inference must
/// never be overwritten — the SOAP output is retained as an unapplied
/// encrypted draft and the typed outcome says `draft_retained`.
#[tokio::test]
async fn soap_retains_draft_when_transcript_edited_during_inference() {
    let targets = EditingTargets::default();
    let provider = Arc::new(EditingProvider {
        targets: targets.clone(),
        content: "Subjective:\n- Headache for 3 days.\n\nPlan:\n- Rest",
    });
    let (state, recording_id) = build_test_state_with_provider(
        base_config(),
        "Patient reports headache and fatigue.",
        provider,
    )
    .await;
    assert!(targets.db.set(Arc::clone(&state.db)).is_ok());
    assert!(
        targets
            .recording_id
            .set(recording_uuid(&recording_id))
            .is_ok()
    );

    let outcome = generate_soap_inner(&state, None, &recording_id, None, None, None)
        .await
        .expect("generation completes with a typed outcome");

    assert_eq!(
        outcome.outcome, "draft_retained",
        "typed outcome must be draft_retained"
    );
    let conn = state.db.conn().expect("conn");
    let rec = RecordingsRepo::get_by_id(&conn, &recording_uuid(&recording_id)).expect("recording");
    assert_eq!(
        rec.transcript.as_deref(),
        Some("clinician mid-generation edit"),
        "the mid-inference clinician edit is preserved"
    );
    assert!(
        rec.soap_note.is_none(),
        "the conflicting generated output must NOT overwrite any content"
    );
    let drafts = medical_db::generated_drafts::GeneratedDraftsRepo::list_for_recording(
        &conn,
        &recording_uuid(&recording_id),
        false,
        None,
    )
    .expect("drafts");
    assert_eq!(drafts.len(), 1, "one unapplied encrypted draft retained");
    assert_eq!(
        drafts[0].conflict_reason.as_str(),
        "input_modified_since_start",
        "conflict reason names the advanced input"
    );
}

/// E17-4 backend half: an unresolved registered edit operation on the
/// target field makes the producer frontier check classify the frontier
/// as dirty — the producer retains a draft WITHOUT any DB identity
/// change (pure rendezvous/registry conflict).
#[tokio::test]
async fn soap_retains_draft_when_registry_frontier_dirty() {
    let (state, recording_id) = build_test_state_with_provider(
        base_config(),
        "Patient reports headache and fatigue.",
        Arc::new(super::test_helpers::MockCompletionProvider::new(
            "ollama",
            "Subjective:\n- Headache for 3 days.\n\nPlan:\n- Rest",
            200,
        )),
    )
    .await;
    let rid = recording_uuid(&recording_id);

    // Register a PENDING (unresolved) editor operation on the SOAP target.
    let conn = state.db.conn().expect("conn");
    let snap =
        medical_db::content_identity::ContentIdentityRepo::snapshot(&conn, &rid).expect("identity");
    drop(conn);
    let ctx = TrustedContext {
        webview_label: "main".into(),
    };
    let session = state
        .edit_coordinator
        .begin_session(&ctx)
        .await
        .expect("session");
    let request = crate::edit_coordinator::RegisterRequest {
        operation_id: Uuid::new_v4(),
        app_epoch: session.app_epoch,
        session_id: session.session_id,
        recording_id: rid,
        incarnation: snap.incarnation,
        field: medical_db::content_identity::ContentField::SoapNote,
        sequence: "1".into(),
        expected_generation: "0".into(),
        value: "clinician typed a note".into(),
    };
    let registered = state
        .edit_coordinator
        .register_operation(&ctx, request)
        .await
        .expect("register");
    assert!(matches!(
        registered.1,
        crate::edit_coordinator::RegisterOutcome::Accepted
    ));

    let outcome = generate_soap_inner(&state, None, &recording_id, None, None, None)
        .await
        .expect("generation completes with a typed outcome");
    assert_eq!(outcome.outcome, "draft_retained");
    let conn = state.db.conn().expect("conn");
    let drafts = medical_db::generated_drafts::GeneratedDraftsRepo::list_for_recording(
        &conn, &rid, false, None,
    )
    .expect("drafts");
    assert_eq!(drafts.len(), 1);
    assert_eq!(
        drafts[0].conflict_reason.as_str(),
        "frontier_dirty_or_uncertain",
        "the registry-dirty rendezvous classifies the frontier, not a generation change"
    );
}

/// E17-5 core journey (same process): an injected `recording_generated_
/// drafts` INSERT fault during a conflict → typed `preservation_failed`,
/// output held in bounded process retry memory, close barrier sees it,
/// Retry Save Draft persists it once the fault clears, and the barrier
/// passes.
#[tokio::test]
async fn preservation_failure_journey_refusal_retry_close() {
    // Phase 1: conflict + injected draft-insert fault → PreservationFailed.
    let targets = EditingTargets::default();
    let provider = Arc::new(EditingProvider {
        targets: targets.clone(),
        content: "Subjective:\n- Headache for 3 days.\n\nPlan:\n- Rest",
    });
    let (state, recording_id) = build_test_state_with_provider(
        base_config(),
        "Patient reports headache and fatigue.",
        provider,
    )
    .await;
    assert!(targets.db.set(Arc::clone(&state.db)).is_ok());
    assert!(
        targets
            .recording_id
            .set(recording_uuid(&recording_id))
            .is_ok()
    );
    let rid = recording_uuid(&recording_id);

    {
        let conn = state.db.conn().expect("conn");
        conn.execute_batch(
            "CREATE TRIGGER r3_block_draft_insert BEFORE INSERT ON recording_generated_drafts \
             BEGIN SELECT RAISE(FAIL, 'injected draft insert fault'); END;",
        )
        .expect("trigger");
    }

    let outcome = generate_soap_inner(&state, None, &recording_id, None, None, None)
        .await
        .expect("typed outcome");
    assert_eq!(
        outcome.outcome, "preservation_failed",
        "draft insert fault returns the typed preservation-failed outcome"
    );
    let job_id = Uuid::parse_str(outcome.job_id.as_deref().expect("job id")).expect("uuid");

    // The output is held in process retry memory (close barrier would refuse).
    assert!(
        state.edit_coordinator.has_retry_drafts(),
        "close/quit/restart barrier must refuse while the draft is unpersisted"
    );
    let remaining = state.edit_coordinator.persist_all_retry_drafts().await;
    assert_eq!(
        remaining, 1,
        "the barrier keeps refusing while the fault persists"
    );
    {
        let conn = state.db.conn().expect("conn");
        assert!(
            medical_db::generated_drafts::GeneratedDraftsRepo::count_unapplied(&conn, &rid)
                .unwrap()
                == 0,
            "nothing persisted while the fault persisted"
        );
    }

    // Phase 2: fault clears → Retry Save Draft → durable row → barrier passes.
    {
        let conn = state.db.conn().expect("conn");
        conn.execute_batch("DROP TRIGGER r3_block_draft_insert;")
            .expect("drop trigger");
    }
    state
        .edit_coordinator
        .retry_preserve_draft(job_id)
        .await
        .expect("retry preserve");
    assert!(
        !state.edit_coordinator.has_retry_drafts(),
        "close barrier passes after the durable retry save"
    );
    let conn = state.db.conn().expect("conn");
    assert_eq!(
        medical_db::generated_drafts::GeneratedDraftsRepo::count_unapplied(&conn, &rid).unwrap(),
        1,
        "the output is durably persisted as an unapplied draft"
    );
    let rec = RecordingsRepo::get_by_id(&conn, &rid).expect("recording");
    assert_eq!(
        rec.transcript.as_deref(),
        Some("clinician mid-generation edit"),
        "clinician text untouched through the whole journey"
    );
}

/// E17-5 capacity arm: a full retry pool refuses NEW producer starts
/// BEFORE inference (not by evicting an unpersisted draft).
#[tokio::test]
async fn capacity_refusal_blocks_new_producer_before_inference() {
    let (state, recording_id) = build_test_state_with_provider(
        base_config(),
        "Patient reports headache and fatigue.",
        Arc::new(super::test_helpers::MockCompletionProvider::new(
            "ollama",
            "Subjective:\n- Headache for 3 days.\n\nPlan:\n- Rest",
            200,
        )),
    )
    .await;

    // Fill the bounded pool with unpersisted drafts (64 = MAX_RETRY_DRAFTS).
    for _ in 0..crate::edit_coordinator::MAX_RETRY_DRAFTS {
        state
            .edit_coordinator
            .store_retry_draft(
                Uuid::new_v4(),
                recording_uuid(&recording_id),
                Uuid::new_v4(),
                medical_db::content_identity::ContentField::SoapNote,
                "soap",
                "held output",
                "{}",
                0,
                "{}",
                "mock",
                "mock",
                "frontier_dirty_or_uncertain",
                "test fill",
            )
            .expect("fill");
    }

    let result = generate_soap_inner(&state, None, &recording_id, None, None, None).await;
    let err = result.expect_err("a full retry pool must refuse the new producer start");
    assert!(
        err.to_string().contains("capacity"),
        "refusal names the retry capacity: {err}"
    );
    // Nothing was evicted: the pool still holds every entry.
    assert_eq!(
        state.edit_coordinator.retry_draft_count(),
        crate::edit_coordinator::MAX_RETRY_DRAFTS
    );
    // And no inference side effects landed. (The in-memory pool is
    // size-1: never hold a conn guard across another checkout.)
    let transcript = loaded_transcript(&state, &recording_id).await;
    let conn = state.db.conn().expect("conn");
    let rec = RecordingsRepo::get_by_id(&conn, &recording_uuid(&recording_id)).expect("recording");
    assert_eq!(transcript, "Patient reports headache and fatigue.");
    assert!(rec.soap_note.is_none(), "no generation output persisted");
}

/// Control: with an empty registry and no live sessions the frontier
/// check is clean, and a normal generation APPLIES.
#[tokio::test]
async fn control_clean_generation_applies() {
    let (state, recording_id) = build_test_state_with_provider(
        base_config(),
        "Patient reports headache and fatigue.",
        Arc::new(super::test_helpers::MockCompletionProvider::new(
            "ollama",
            "Subjective:\n- Headache for 3 days.\n\nPlan:\n- Rest",
            200,
        )),
    )
    .await;
    let outcome = generate_soap_inner(&state, None, &recording_id, None, None, None)
        .await
        .expect("clean generation");
    assert_eq!(outcome.outcome, "applied");
    let conn = state.db.conn().expect("conn");
    let rec = RecordingsRepo::get_by_id(&conn, &recording_uuid(&recording_id)).expect("recording");
    assert!(rec.soap_note.is_some_and(|n| n.contains("Headache")));
}

// ── C2 (R4) reservation consume-once / exit-barrier permanent regressions ──

fn store_one(co: &crate::edit_coordinator::EditCoordinator, rid: Uuid, inc: Uuid) {
    co.store_retry_draft(
        Uuid::new_v4(),
        rid,
        inc,
        medical_db::content_identity::ContentField::SoapNote,
        "soap",
        "full synthetic generated body",
        "{}",
        0,
        "{}",
        "mock",
        "mock",
        "frontier_dirty_or_uncertain",
        "test",
    )
    .expect("store");
}

use medical_db::content_identity::ContentIdentityRepo;

/// C2a: two admitted producers reserve; one STORES (converts its slot); a
/// second's drop must release EXACTLY once — storing must never release a
/// reservation (which would consume another producer's slot).
#[tokio::test]
async fn c2_reservation_is_consume_once_two_job_no_double_release() {
    let (state, recording_id) = build_test_state_with_provider(
        base_config(),
        "Patient reports headache and fatigue.",
        Arc::new(super::test_helpers::MockCompletionProvider::new(
            "ollama",
            "Subjective:\n- Headache.\nPlan:\n- Rest",
            200,
        )),
    )
    .await;
    let rid = recording_uuid(&recording_id);
    let inc = ContentIdentityRepo::snapshot(&state.db.conn().unwrap(), &rid)
        .unwrap()
        .incarnation;
    let co = &state.edit_coordinator;
    let a = co.reserve_retry_capacity().unwrap();
    let b = co.reserve_retry_capacity().unwrap();
    store_one(co, rid, inc);
    drop(a);
    let mut extras = 0usize;
    let mut held = Vec::new();
    while let Ok(r) = co.reserve_retry_capacity() {
        held.push(r);
        extras += 1;
        if extras > crate::edit_coordinator::MAX_RETRY_DRAFTS {
            panic!("unbounded reservation acceptance");
        }
    }
    assert_eq!(
        extras,
        crate::edit_coordinator::MAX_RETRY_DRAFTS - 2,
        "one stored + B outstanding leaves only the remaining slots (no double release)"
    );
    drop(b);
    drop(held);
}

/// C2a: the last reserved slot converts into the producer's own stored draft
/// at capacity — the admitted producer owns the 64th slot, so storing it must
/// not require a 65th.
#[test]
fn c2_last_reserved_slot_converts_at_capacity() {
    let db = Arc::new(medical_db::Database::open_in_memory().unwrap());
    let rec = medical_core::types::recording::Recording::new(
        "synthetic.wav",
        std::path::PathBuf::from("synthetic.wav"),
    );
    RecordingsRepo::insert(&db.conn().unwrap(), &rec).unwrap();
    let inc = ContentIdentityRepo::snapshot(&db.conn().unwrap(), &rec.id)
        .unwrap()
        .incarnation;
    let co = crate::edit_coordinator::EditCoordinator::new(db);
    for _ in 0..(crate::edit_coordinator::MAX_RETRY_DRAFTS - 1) {
        store_one(&co, rec.id, inc);
    }
    let _reserved = co.reserve_retry_capacity().unwrap();
    let result = co.store_retry_draft(
        Uuid::new_v4(),
        rec.id,
        inc,
        medical_db::content_identity::ContentField::SoapNote,
        "soap",
        "64th slot body",
        "{}",
        0,
        "{}",
        "mock",
        "mock",
        "frontier_dirty_or_uncertain",
        "test",
    );
    assert!(
        result.is_ok(),
        "the admitted producer owns the 64th slot; conversion must not require a 65th"
    );
    assert_eq!(
        co.retry_draft_count(),
        crate::edit_coordinator::MAX_RETRY_DRAFTS
    );
    drop(_reserved);
}

/// C2b: an outstanding reservation (an unsealed producer) must hold the exit
/// barrier — an empty retry map is NOT completion while a producer is still
/// admitted.
#[tokio::test]
async fn c2_outstanding_reservation_holds_exit_barrier() {
    let (state, _recording_id) = build_test_state_with_provider(
        base_config(),
        "Patient reports headache and fatigue.",
        Arc::new(super::test_helpers::MockCompletionProvider::new(
            "ollama",
            "Subjective:\n- Headache.\nPlan:\n- Rest",
            200,
        )),
    )
    .await;
    let co = &state.edit_coordinator;
    let _inflight = co.reserve_retry_capacity().unwrap();
    let remaining = co.persist_all_retry_drafts().await;
    assert!(
        remaining > 0 || co.has_retry_drafts(),
        "an admitted unsealed producer must prevent final exit, not be certified empty"
    );
}

/// Lifecycle (R4): retrying a draft whose recording was hard-purged and
/// reinserted (same UUID, NEW incarnation) must refuse and keep the retry
/// entry — never attach old output to the replacement recording.
#[tokio::test]
async fn c2_retry_refuses_reincarnated_recording() {
    let (state, recording_id) = build_test_state_with_provider(
        base_config(),
        "Patient reports headache and fatigue.",
        Arc::new(super::test_helpers::MockCompletionProvider::new(
            "ollama",
            "Subjective:\n- Headache.\nPlan:\n- Rest",
            200,
        )),
    )
    .await;
    let rid = recording_uuid(&recording_id);
    let inc = ContentIdentityRepo::snapshot(&state.db.conn().unwrap(), &rid)
        .unwrap()
        .incarnation;
    store_one(&state.edit_coordinator, rid, inc);
    let job = state.edit_coordinator.list_retry_drafts()[0].job_id;
    {
        let c = state.db.conn().unwrap();
        RecordingsRepo::soft_delete(&c, &rid).unwrap();
        assert_eq!(
            RecordingsRepo::purge_soft_deleted(&c, &[rid]).unwrap(),
            vec![rid]
        );
        let mut rec = medical_core::types::recording::Recording::new(
            "synthetic.wav",
            std::path::PathBuf::from("synthetic.wav"),
        );
        rec.id = rid;
        RecordingsRepo::insert(&c, &rec).unwrap();
        assert_ne!(
            ContentIdentityRepo::snapshot(&c, &rid).unwrap().incarnation,
            inc
        );
    }
    let result = state.edit_coordinator.retry_preserve_draft(job).await;
    assert!(
        result.is_err(),
        "old-incarnation draft must not attach to the replacement recording"
    );
    // #9.1: a superseded-incarnation draft can never be bound to the
    // replacement recording, so retry_preserve_draft evicts it instead of
    // leaving it to permanently deadlock Quit/Close/Restart.
    assert_eq!(
        state.edit_coordinator.retry_draft_count(),
        0,
        "superseded-incarnation draft must be evicted so exit barrier cannot deadlock"
    );
    assert_eq!(
        state.edit_coordinator.persist_all_retry_drafts().await,
        0,
        "exit barrier must not deadlock on a superseded-incarnation recording"
    );
}

/// C2b (R5): a refused close/quit/restart that abandons the owned closing
/// frontier must re-admit producer starts — the `seal_producer_admission`
/// applied at prepare_exit must not disable generation for the rest of the
/// session. Executed by Codie R5 as a permanent regression.
#[tokio::test]
async fn c2_refused_exit_unseals_producer_admission() {
    let db = Arc::new(medical_db::Database::open_in_memory().unwrap());
    let co = crate::edit_coordinator::EditCoordinator::new(db);
    let ctx = TrustedContext {
        webview_label: "main".into(),
    };
    let session = co.begin_session(&ctx).await.unwrap();
    co.ready_frontier(&ctx, session.session_id).await.unwrap();
    let (attempt, owner) = co.begin_frontier().await.unwrap();
    assert!(owner);
    co.seal_producer_admission(); // exactly the prepare_exit step
    assert!(
        co.resume_frontier(attempt).await,
        "refused exit resumes the frontier (ClosingLease::drop)"
    );
    let r = co.reserve_retry_capacity();
    assert!(
        r.is_ok(),
        "after a refused/resumed exit, new producer starts must be admitted again: {:?}",
        r.err()
    );
}

/// Control: sealing during an OWNED, still-closing frontier does refuse new
/// producer starts.
#[tokio::test]
async fn c2_control_seal_refuses_during_close() {
    let db = Arc::new(medical_db::Database::open_in_memory().unwrap());
    let co = crate::edit_coordinator::EditCoordinator::new(db);
    let ctx = TrustedContext {
        webview_label: "main".into(),
    };
    let session = co.begin_session(&ctx).await.unwrap();
    co.ready_frontier(&ctx, session.session_id).await.unwrap();
    let (_attempt, _owner) = co.begin_frontier().await.unwrap();
    co.seal_producer_admission();
    assert!(
        co.reserve_retry_capacity().is_err(),
        "sealing during an owned closing frontier must refuse new producers"
    );
}

/// C2a (R5): the caller-owned pre-inference reservation is MOVED into the
/// backend publish task, so cancelling the caller (pipeline cancellation)
/// while the output is still in flight must NOT release the reservation or
/// let the exit barrier certify "nothing outstanding". Park the publish task
/// on the shared target admission, cancel the caller, and assert the barrier
/// is held until the output is durably installed. Executed by Codie R5.
#[tokio::test]
async fn c2_cancelled_caller_inflight_publication_holds_exit_barrier() {
    use medical_db::content_identity::{ContentField, ContentIdentityRepo};

    let (state, id) = build_test_state_with_provider(
        base_config(),
        "synthetic transcript",
        Arc::new(super::test_helpers::MockCompletionProvider::new(
            "ollama",
            "Subjective:\nSynthetic.\nPlan:\nSynthetic.",
            32,
        )),
    )
    .await;
    let rid = recording_uuid(&id);
    let inc = ContentIdentityRepo::snapshot(&state.db.conn().unwrap(), &rid)
        .unwrap()
        .incarnation;
    // Park the backend-owned publish task on the shared target admission.
    let held = state
        .edit_coordinator
        .acquire_producer_admission(rid, inc, ContentField::SoapNote)
        .await;
    let r = tokio::time::timeout(
        std::time::Duration::from_millis(2500),
        generate_soap_inner(&state, None, &id, None, None, None),
    )
    .await;
    assert!(
        r.is_err(),
        "caller must still await the parked publication (timeout = cancellation)"
    );
    let outstanding = state.edit_coordinator.outstanding_reservations();
    let barrier = state.edit_coordinator.persist_all_retry_drafts().await;
    drop(held);
    tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
    let soap = RecordingsRepo::get_by_id(&state.db.conn().unwrap(), &rid)
        .unwrap()
        .soap_note;
    assert!(
        soap.is_some(),
        "fixture: the parked output really was still in flight"
    );
    assert!(
        barrier > 0,
        "an output still awaiting publication after caller cancellation must hold the exit barrier (outstanding={outstanding})"
    );
}

/// C1b (R5): the authoritative backend recheck run UNDER the held shared
/// admission must detect a PENDING edit registered on the target field after
/// a (simulated) clean rendezvous — the "clean ACK → later pending edit →
/// publish" interleaving — while a clean registry rechecks clean.
#[tokio::test]
async fn c1b_producer_frontier_recheck_detects_late_pending_edit() {
    use medical_db::content_identity::{ContentField, ContentIdentityRepo};

    let db = Arc::new(medical_db::Database::open_in_memory().unwrap());
    let rec = medical_core::types::recording::Recording::new(
        "synthetic.wav",
        std::path::PathBuf::from("synthetic.wav"),
    );
    RecordingsRepo::insert(&db.conn().unwrap(), &rec).unwrap();
    let inc = ContentIdentityRepo::snapshot(&db.conn().unwrap(), &rec.id)
        .unwrap()
        .incarnation;
    let co = crate::edit_coordinator::EditCoordinator::new(Arc::clone(&db));
    let ctx = TrustedContext {
        webview_label: "main".into(),
    };
    let session = co.begin_session(&ctx).await.unwrap();

    // Clean: no pending operation on the target/inputs.
    assert!(
        co.producer_frontier_recheck(
            rec.id,
            inc,
            ContentField::SoapNote,
            &[ContentField::Transcript]
        )
        .await,
        "a clean registry must recheck clean"
    );

    // A pending edit registered AFTER a clean rendezvous.
    let request = crate::edit_coordinator::RegisterRequest {
        operation_id: Uuid::new_v4(),
        app_epoch: session.app_epoch,
        session_id: session.session_id,
        recording_id: rec.id,
        incarnation: inc,
        field: ContentField::SoapNote,
        sequence: "1".into(),
        expected_generation: "0".into(),
        value: "late clinician edit".into(),
    };
    let registered = co.register_operation(&ctx, request).await.unwrap();
    assert!(matches!(
        registered.1,
        crate::edit_coordinator::RegisterOutcome::Accepted
    ));
    assert!(
        !co.producer_frontier_recheck(
            rec.id,
            inc,
            ContentField::SoapNote,
            &[ContentField::Transcript]
        )
        .await,
        "the post-rendezvous recheck must see the late pending edit"
    );
}
