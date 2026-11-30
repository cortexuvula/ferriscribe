//! Stage15 E1b coordinator regression battery (E15-3 … E15-6), plus the
//! R3 permanent discriminants for repairs P-1/P-2/P-3 (see the R3 note
//! further down in this file).
//!
//! Every test drives the PRODUCTION cores: the real `EditCoordinator`
//! over a real migrated in-memory store, the real in-transaction editor
//! primitive and the real receipt repo. Synthetic trusted contexts stand
//! in for the injected webview identity — that is a test seam, not a
//! claim of native IPC.

use std::sync::Arc;

use medical_core::types::recording::{ProcessingStatus, Recording};
use medical_db::content_edit::{EditReceiptRepo, ReceiptOutcome};
use medical_db::content_identity::{ContentField, ContentIdentityRepo};
use medical_db::recordings::RecordingsRepo;
use uuid::Uuid;

use crate::edit_coordinator::{
    CoordinatorError, EditCoordinator, HookPoint, RegisterOutcome, RegisterRequest, SaveOutcome,
    TrustedContext,
};

// ── fixtures ────────────────────────────────────────────────────────

#[path = "edit_frontier_tests.rs"]
mod stage16;

fn test_db() -> Arc<medical_db::Database> {
    Arc::new(medical_db::Database::open_in_memory().unwrap())
}

fn seed_recording(db: &Arc<medical_db::Database>, transcript: Option<&str>) -> Uuid {
    let id = Uuid::new_v4();
    seed_recording_as(db, id, transcript);
    id
}

/// Seed a recording row at an EXPLICIT id (the purge/reinsert tests need
/// the same UUID reinserted as a fresh incarnation; renaming an existing
/// row's id would violate the FKs that reference it).
fn seed_recording_as(db: &Arc<medical_db::Database>, id: Uuid, transcript: Option<&str>) {
    let conn = db.conn().unwrap();
    let mut rec = Recording::new(
        format!("{id}.wav"),
        std::path::PathBuf::from(format!("/synthetic/{id}.wav")),
    );
    rec.id = id;
    rec.status = ProcessingStatus::Pending;
    rec.soap_note = Some("Original SOAP.".into());
    rec.transcript = transcript.map(str::to_string);
    rec.metadata = serde_json::json!({
        "transcript_segments": [
            {"speaker": "A", "text": "Labelled.", "start": 0.0, "end": 1.0},
            {"speaker": null, "text": "Unlabelled.", "start": 1.0, "end": 2.0}
        ],
        "diarization_outcome": "completed",
    });
    RecordingsRepo::insert(&conn, &rec).unwrap();
}

fn identity_gen(db: &Arc<medical_db::Database>, id: Uuid, field: ContentField) -> i64 {
    let conn = db.conn().unwrap();
    let snap = ContentIdentityRepo::snapshot(&conn, &id).unwrap();
    snap.fields
        .iter()
        .find(|f| f.field == field)
        .unwrap()
        .generation
}

fn incarnation_of(db: &Arc<medical_db::Database>, id: Uuid) -> Uuid {
    let conn = db.conn().unwrap();
    ContentIdentityRepo::snapshot(&conn, &id)
        .unwrap()
        .incarnation
}

fn ctx() -> TrustedContext {
    TrustedContext {
        webview_label: "main".into(),
    }
}

fn spoofed_ctx() -> TrustedContext {
    TrustedContext {
        webview_label: "attacker-window".into(),
    }
}

struct Env {
    db: Arc<medical_db::Database>,
    coordinator: EditCoordinator,
    session: Uuid,
    recording: Uuid,
}

fn env() -> Env {
    let db = test_db();
    let coordinator = EditCoordinator::new(Arc::clone(&db));
    let recording = seed_recording(&db, Some("Original transcript text."));
    Env {
        coordinator,
        session: Uuid::nil(),
        db,
        recording,
    }
}

async fn begin(coordinator: &EditCoordinator, context: &TrustedContext) -> Uuid {
    coordinator.begin_session(context).await.unwrap().session_id
}

fn req(
    env: &Env,
    field: ContentField,
    sequence: i64,
    expected_generation: i64,
    value: &str,
) -> RegisterRequest {
    RegisterRequest {
        operation_id: Uuid::new_v4(),
        app_epoch: env.coordinator.app_epoch(),
        session_id: env.session,
        recording_id: env.recording,
        incarnation: incarnation_of(&env.db, env.recording),
        field,
        sequence: sequence.to_string(),
        expected_generation: expected_generation.to_string(),
        value: value.to_string(),
    }
}

async fn register_apply(
    env: &Env,
    field: ContentField,
    sequence: i64,
    expected_generation: i64,
    value: &str,
) -> SaveOutcome {
    let (operation, outcome) = env
        .coordinator
        .register_operation(
            &ctx(),
            req(env, field, sequence, expected_generation, value),
        )
        .await
        .unwrap();
    assert!(matches!(outcome, RegisterOutcome::Accepted), "{outcome:?}");
    env.coordinator
        .save_operation(&ctx(), &operation.operation_id)
        .await
        .unwrap()
}

fn column_value(env: &Env, field: ContentField) -> Option<String> {
    let conn = env.db.conn().unwrap();
    let rec = RecordingsRepo::get_by_id(&conn, &env.recording).unwrap();
    match field {
        ContentField::Synopsis => rec
            .metadata
            .get("synopsis")
            .and_then(|v| v.as_str())
            .map(String::from),
        other => conn
            .query_row(
                &format!(
                    "SELECT {} FROM recordings WHERE id = ?1",
                    other.column().expect("column field")
                ),
                [env.recording.to_string()],
                |r| r.get::<_, Option<String>>(0),
            )
            .unwrap(),
    }
}

fn synopsis_removed(env: &Env) -> bool {
    let conn = env.db.conn().unwrap();
    let rec = RecordingsRepo::get_by_id(&conn, &env.recording).unwrap();
    rec.metadata.get("synopsis").is_none()
}

// ── E15-3: first actual op for ALL 7 fields ─────────────────────────

/// The DB04 candidate-family discriminant: hold A's save, register
/// newer B to the same field, then acknowledge A — B survives with an
/// exact pending status (the baseline loses B; see E15-1 probe).
#[tokio::test]
async fn e15_db04_discriminant_ack_a_after_b_register_retains_b() {
    let mut env = env();
    env.session = begin(&env.coordinator, &ctx()).await;
    let expected0 = identity_gen(&env.db, env.recording, ContentField::SoapNote);

    // A (seq 1) commits first.
    let (op_a, _) = env
        .coordinator
        .register_operation(&ctx(), req(&env, ContentField::SoapNote, 1, expected0, "A"))
        .await
        .unwrap();
    let save_a = env
        .coordinator
        .save_operation(&ctx(), &op_a.operation_id)
        .await
        .unwrap();
    assert!(matches!(save_a, SaveOutcome::Applied(_)));

    // Newer B registers (expected = post-A identity).
    let (op_b, outcome_b) = env
        .coordinator
        .register_operation(
            &ctx(),
            req(&env, ContentField::SoapNote, 2, expected0 + 1, "B"),
        )
        .await
        .unwrap();
    assert!(matches!(outcome_b, RegisterOutcome::Accepted));

    // A's exact acknowledgment arrives AFTER B registered — it must not
    // clear or resurrect anything of B's.
    env.coordinator
        .acknowledge_operation(&ctx(), &op_a)
        .await
        .unwrap();

    // B retains its exact status: still pending, value intact.
    use crate::edit_coordinator::OperationStatus;
    let status = env
        .coordinator
        .operation_status(&ctx(), &env.session, &op_b.operation_id)
        .await
        .unwrap();
    assert!(matches!(status, OperationStatus::Pending), "{status:?}");

    // B saves and wins; A's ack did not erase it.
    let save_b = env
        .coordinator
        .save_operation(&ctx(), &op_b.operation_id)
        .await
        .unwrap();
    assert!(matches!(save_b, SaveOutcome::Applied(_)));
    assert_eq!(
        column_value(&env, ContentField::SoapNote).as_deref(),
        Some("B")
    );
}

/// First actual op commits content + LWW + identity + receipt together
/// for every one of the seven fields, including same-value, clear and
/// synopsis removal semantics.
#[tokio::test]
async fn e15_3_first_op_atomic_all_seven_fields() {
    for field in ContentField::ALL {
        let mut env = env();
        env.session = begin(&env.coordinator, &ctx()).await;
        let expected0 = identity_gen(&env.db, env.recording, field);

        // Set a value.
        let out = register_apply(&env, field, 1, expected0, "Edited value.").await;
        let SaveOutcome::Applied(receipt) = out else {
            panic!("{field:?}: {out:?}")
        };
        assert_eq!(receipt.result_generation, expected0 + 1);
        assert_eq!(receipt.outcome, ReceiptOutcome::Applied);
        assert_eq!(identity_gen(&env.db, env.recording, field), expected0 + 1);
        // Durable receipt row exists with the exact envelope.
        {
            let conn = env.db.conn().unwrap();
            let stored =
                EditReceiptRepo::find_by_operation_id(&conn, &receipt.operation.operation_id)
                    .unwrap()
                    .expect("receipt row");
            assert_eq!(stored.result_generation, expected0 + 1);
        }
        // Column (or synopsis key) holds the new value.
        assert_eq!(column_value(&env, field).as_deref(), Some("Edited value."));

        // Same-value edit still advances (distinct accepted action).
        let out = register_apply(&env, field, 2, expected0 + 1, "Edited value.").await;
        assert!(matches!(out, SaveOutcome::Applied(_)));
        assert_eq!(identity_gen(&env.db, env.recording, field), expected0 + 2);

        // A→B→A advances three times even when stamps may coincide.
        let out = register_apply(&env, field, 3, expected0 + 2, "A").await;
        assert!(matches!(out, SaveOutcome::Applied(_)));
        let out = register_apply(&env, field, 4, expected0 + 3, "B").await;
        assert!(matches!(out, SaveOutcome::Applied(_)));
        let out = register_apply(&env, field, 5, expected0 + 4, "A").await;
        assert!(matches!(out, SaveOutcome::Applied(_)));
        assert_eq!(identity_gen(&env.db, env.recording, field), expected0 + 5);

        // Clear (empty value) — column becomes NULL / synopsis removed.
        let out = register_apply(&env, field, 6, expected0 + 5, "").await;
        assert!(matches!(out, SaveOutcome::Applied(_)));
        assert_eq!(identity_gen(&env.db, env.recording, field), expected0 + 6);
        if field == ContentField::Synopsis {
            assert!(synopsis_removed(&env));
        } else {
            assert_eq!(column_value(&env, field), None);
        }

        // Sibling metadata is preserved (synopsis edits never touch the
        // transcript segments; transcript edits clear them by design).
        if field != ContentField::Transcript {
            let conn = env.db.conn().unwrap();
            let rec = RecordingsRepo::get_by_id(&conn, &env.recording).unwrap();
            assert!(
                rec.metadata.get("transcript_segments").is_some(),
                "{field:?} edit must not invalidate transcript segments"
            );
        }
        // Sibling identity untouched.
        let sibling = if field == ContentField::SoapNote {
            ContentField::Referral
        } else {
            ContentField::SoapNote
        };
        assert_eq!(identity_gen(&env.db, env.recording, sibling), 0);
    }
}

/// Transcript evidence: an edited transcript clears stale segments in
/// the SAME transaction and records the fold evidence (the editor
/// primitive's exact semantics, now under the coordinator).
#[tokio::test]
async fn e15_3_transcript_evidence_and_lww_stamped_together() {
    let mut env = env();
    env.session = begin(&env.coordinator, &ctx()).await;
    let expected0 = identity_gen(&env.db, env.recording, ContentField::Transcript);

    let out = register_apply(
        &env,
        ContentField::Transcript,
        1,
        expected0,
        "Corrected words.",
    )
    .await;
    assert!(matches!(out, SaveOutcome::Applied(_)));

    let conn = env.db.conn().unwrap();
    let rec = RecordingsRepo::get_by_id(&conn, &env.recording).unwrap();
    assert!(rec.metadata.get("transcript_segments").is_none());
    assert_eq!(
        rec.metadata
            .get("diarization_fold_evidence")
            .and_then(|v| v.as_str()),
        Some("fold_possible")
    );
    // LWW revision row exists for the field.
    let revs = medical_db::ContentSyncRepo::revisions_for(&conn, &env.recording).unwrap();
    assert!(revs.iter().any(|r| r.field == "transcript"));
}

/// Activated-fault rollback: each of the four transaction legs (text
/// UPDATE, LWW revision, identity advance, receipt INSERT) fails while
/// the others COULD succeed; the save refuses, NOTHING lands, and a
/// same-process retry after clearing the fault succeeds.
#[tokio::test]
async fn e15_3_activated_faults_roll_back_and_retry_succeeds() {
    let faults: &[(&str, &str)] = &[
        (
            "text UPDATE",
            "CREATE TRIGGER fault_block BEFORE UPDATE ON recordings
             BEGIN SELECT RAISE(ABORT, 'fault-text'); END;",
        ),
        (
            "LWW revision",
            "CREATE TRIGGER fault_block BEFORE INSERT ON recording_field_revisions
             BEGIN SELECT RAISE(ABORT, 'fault-lww'); END;",
        ),
        (
            "identity advance",
            "CREATE TRIGGER fault_block BEFORE UPDATE ON recording_field_mutations
             BEGIN SELECT RAISE(ABORT, 'fault-identity'); END;",
        ),
        (
            "receipt INSERT",
            "CREATE TRIGGER fault_block BEFORE INSERT ON recording_edit_receipts
             BEGIN SELECT RAISE(ABORT, 'fault-receipt'); END;",
        ),
    ];
    for (name, trigger) in faults {
        let mut env = env();
        env.session = begin(&env.coordinator, &ctx()).await;
        let expected0 = identity_gen(&env.db, env.recording, ContentField::SoapNote);

        // The fault is ACTUAL and ACTIVATED: an ordinary write to the
        // NEXT leg succeeds while this leg fails (legs after the failed
        // one prove they never ran by surviving unchanged).
        {
            let conn = env.db.conn().unwrap();
            conn.execute_batch(trigger).unwrap();
        }

        let (op, _) = env
            .coordinator
            .register_operation(
                &ctx(),
                req(
                    &env,
                    ContentField::SoapNote,
                    1,
                    expected0,
                    "Must not survive.",
                ),
            )
            .await
            .unwrap();
        let out = env
            .coordinator
            .save_operation(&ctx(), &op.operation_id)
            .await
            .unwrap();
        let SaveOutcome::Failed { reason, retryable } = out else {
            panic!("{name}: expected Failed, got {out:?}")
        };
        assert!(retryable);
        assert!(
            reason.contains("editor primitive") || reason.contains("receipt insert"),
            "{name}: specific reason: {reason}"
        );

        // FULL rollback: text, LWW, identity, receipt all unchanged.
        assert_eq!(
            column_value(&env, ContentField::SoapNote).as_deref(),
            Some("Original SOAP.")
        );
        assert_eq!(
            identity_gen(&env.db, env.recording, ContentField::SoapNote),
            expected0
        );
        {
            let conn = env.db.conn().unwrap();
            assert_eq!(
                EditReceiptRepo::count_for_recording(&conn, &env.recording).unwrap(),
                0
            );
        }

        // Same-process retry after the fault clears.
        {
            let conn = env.db.conn().unwrap();
            conn.execute_batch("DROP TRIGGER fault_block;").unwrap();
        }
        let out = env
            .coordinator
            .save_operation(&ctx(), &op.operation_id)
            .await
            .unwrap();
        assert!(matches!(out, SaveOutcome::Applied(_)), "{name}: {out:?}");
        assert_eq!(
            column_value(&env, ContentField::SoapNote).as_deref(),
            Some("Must not survive.")
        );
        assert_eq!(
            identity_gen(&env.db, env.recording, ContentField::SoapNote),
            expected0 + 1
        );
    }
}

// ── E15-4: deterministic order ──────────────────────────────────────

/// register A1, register B2; save A after B registered — A cannot
/// replace B (fenced stale), in EITHER delivery order.
#[tokio::test]
async fn e15_4_order_fence_older_cannot_replace_newer() {
    let mut env = env();
    env.session = begin(&env.coordinator, &ctx()).await;
    let expected0 = identity_gen(&env.db, env.recording, ContentField::SoapNote);

    let (op_a, _) = env
        .coordinator
        .register_operation(&ctx(), req(&env, ContentField::SoapNote, 1, expected0, "A"))
        .await
        .unwrap();
    let (op_b, _) = env
        .coordinator
        .register_operation(&ctx(), req(&env, ContentField::SoapNote, 2, expected0, "B"))
        .await
        .unwrap();

    // Save A FIRST (delivery order 1): fenced, never commits.
    let out = env
        .coordinator
        .save_operation(&ctx(), &op_a.operation_id)
        .await
        .unwrap();
    assert!(matches!(out, SaveOutcome::Stale { .. }), "{out:?}");
    assert_eq!(
        identity_gen(&env.db, env.recording, ContentField::SoapNote),
        expected0
    );

    // B commits.
    let out = env
        .coordinator
        .save_operation(&ctx(), &op_b.operation_id)
        .await
        .unwrap();
    assert!(matches!(out, SaveOutcome::Applied(_)));
    assert_eq!(
        column_value(&env, ContentField::SoapNote).as_deref(),
        Some("B")
    );

    // A's late save still cannot erase or resurrect.
    let out = env
        .coordinator
        .save_operation(&ctx(), &op_a.operation_id)
        .await
        .unwrap();
    assert!(matches!(out, SaveOutcome::Stale { .. }));
    assert_eq!(
        column_value(&env, ContentField::SoapNote).as_deref(),
        Some("B")
    );

    // Same seq, different operation/value refuses.
    let err = env
        .coordinator
        .register_operation(
            &ctx(),
            RegisterRequest {
                operation_id: Uuid::new_v4(),
                app_epoch: env.coordinator.app_epoch(),
                session_id: env.session,
                recording_id: env.recording,
                incarnation: incarnation_of(&env.db, env.recording),
                field: ContentField::SoapNote,
                sequence: "2".into(),
                expected_generation: expected0.to_string(),
                value: "B-prime".into(),
            },
        )
        .await
        .unwrap_err();
    assert!(
        matches!(err, CoordinatorError::SequenceCollision { .. }),
        "{err}"
    );
}

/// Multiple recordings and fields retain independent work.
#[tokio::test]
async fn e15_4_independent_targets_no_deadlock() {
    let mut env = env();
    env.session = begin(&env.coordinator, &ctx()).await;
    let rec2 = seed_recording(&env.db, None);

    let e_soap = identity_gen(&env.db, env.recording, ContentField::SoapNote);
    let e_letter = identity_gen(&env.db, env.recording, ContentField::Letter);
    // The rec2 operation targets rec2's LETTER field (same field,
    // different recording = independent target).
    let e2_letter = identity_gen(&env.db, rec2, ContentField::Letter);

    let out = register_apply(&env, ContentField::SoapNote, 1, e_soap, "SOAP 1").await;
    assert!(matches!(out, SaveOutcome::Applied(_)));

    let mut r = req(&env, ContentField::Letter, 1, e_letter, "Letter 1");
    let (op_letter, _) = env
        .coordinator
        .register_operation(&ctx(), r.clone())
        .await
        .unwrap();
    r.recording_id = rec2;
    r.incarnation = incarnation_of(&env.db, rec2);
    r.expected_generation = e2_letter.to_string();
    // A distinct operation needs a distinct operation UUID — reusing the
    // first request's UUID with a different envelope is (correctly)
    // refused as DuplicateMismatch by the product.
    r.operation_id = Uuid::new_v4();
    let (op_rec2, _) = env.coordinator.register_operation(&ctx(), r).await.unwrap();

    // Interleave the saves concurrently — independent targets, no
    // global serialization, no deadlock.
    let (c1, c2) = (env.coordinator.clone(), env.coordinator.clone());
    let (ctx1, ctx2) = (ctx(), ctx());
    let (a, b) = tokio::join!(
        c1.save_operation(&ctx1, &op_letter.operation_id),
        c2.save_operation(&ctx2, &op_rec2.operation_id),
    );
    assert!(matches!(a.unwrap(), SaveOutcome::Applied(_)));
    assert!(matches!(b.unwrap(), SaveOutcome::Applied(_)));
    assert_eq!(
        column_value(&env, ContentField::Letter).as_deref(),
        Some("Letter 1")
    );
    {
        // The rec2 op wrote rec2's LETTER — its value landed, and rec2's
        // untouched SOAP column still holds the seeded value.
        let conn = env.db.conn().unwrap();
        let letter2: Option<String> = conn
            .query_row(
                &format!(
                    "SELECT {} FROM recordings WHERE id = ?1",
                    ContentField::Letter.column().expect("column field")
                ),
                [rec2.to_string()],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(letter2.as_deref(), Some("Letter 1"));
        let rec = RecordingsRepo::get_by_id(&conn, &rec2).unwrap();
        assert_eq!(rec.soap_note.as_deref(), Some("Original SOAP."));
    }
    // The first recording's letter edit did not touch its SOAP.
    assert_eq!(
        column_value(&env, ContentField::SoapNote).as_deref(),
        Some("SOAP 1")
    );
}

/// An unexpected writer (another session advancing the identity) yields
/// a safe conflict that RETAINS the unsaved value; an explicit coherent
/// refresh then succeeds as a NEW operation, and the old exact replay
/// stays a replay.
#[tokio::test]
async fn e15_4_conflict_retains_value_and_new_op_retry() {
    let mut env = env();
    env.session = begin(&env.coordinator, &ctx()).await;
    let expected0 = identity_gen(&env.db, env.recording, ContentField::PeerDiscussion);

    // Our op captured expected=0.
    let (op, _) = env
        .coordinator
        .register_operation(
            &ctx(),
            req(
                &env,
                ContentField::PeerDiscussion,
                1,
                expected0,
                "Clinician words.",
            ),
        )
        .await
        .unwrap();

    // Another writer advances the identity before our save runs.
    {
        let conn = env.db.conn().unwrap();
        medical_db::recordings::RecordingsRepo::persist_producer_update(
            &conn,
            &env.recording,
            &medical_db::recordings::ProducerPersist {
                peer_discussion: Some("Producer wrote first.".into()),
                ..Default::default()
            },
        )
        .unwrap();
    }

    let out = env
        .coordinator
        .save_operation(&ctx(), &op.operation_id)
        .await
        .unwrap();
    let SaveOutcome::Conflict { current_generation } = out else {
        panic!("{out:?}")
    };
    assert_eq!(current_generation, expected0 + 1);
    // The unsaved value is retained: the op is NOT evicted.
    use crate::edit_coordinator::OperationStatus;
    let status = env
        .coordinator
        .operation_status(&ctx(), &env.session, &op.operation_id)
        .await
        .unwrap();
    assert!(
        matches!(status, OperationStatus::Conflict { .. }),
        "{status:?}"
    );
    // The producer's text stands (no silent overwrite).
    assert_eq!(
        column_value(&env, ContentField::PeerDiscussion).as_deref(),
        Some("Producer wrote first.")
    );

    // Exact old replay is still a replay — never an implicit new write.
    let out = env
        .coordinator
        .save_operation(&ctx(), &op.operation_id)
        .await
        .unwrap();
    assert!(matches!(out, SaveOutcome::Conflict { .. }));
    assert_eq!(
        column_value(&env, ContentField::PeerDiscussion).as_deref(),
        Some("Producer wrote first.")
    );

    // Explicit coherent refresh: a NEW operation with the CURRENT
    // identity succeeds (normal sequential edits keep working).
    let out = register_apply(
        &env,
        ContentField::PeerDiscussion,
        2,
        expected0 + 1,
        "Clinician words.",
    )
    .await;
    assert!(matches!(out, SaveOutcome::Applied(_)));
    assert_eq!(
        column_value(&env, ContentField::PeerDiscussion).as_deref(),
        Some("Clinician words.")
    );
    assert_eq!(
        identity_gen(&env.db, env.recording, ContentField::PeerDiscussion),
        expected0 + 2
    );
}

// ── E15-5: cancellation ─────────────────────────────────────────────

#[tokio::test]
async fn e15_5_caller_cancellation_at_pretransaction_keeps_worker_and_value() {
    let mut env = env();
    env.session = begin(&env.coordinator, &ctx()).await;
    let expected0 = identity_gen(&env.db, env.recording, ContentField::SoapNote);
    let (op, _) = env
        .coordinator
        .register_operation(
            &ctx(),
            req(&env, ContentField::SoapNote, 1, expected0, "Durable work."),
        )
        .await
        .unwrap();

    // Deterministic park at PreTransaction (notify gating — no sleeps
    // used as race proof).
    let park = Arc::new(tokio::sync::Notify::new());
    let arrived = Arc::new(std::sync::atomic::AtomicBool::new(false));
    {
        let park = park.clone();
        let arrived = arrived.clone();
        env.coordinator.add_hook(Arc::new(move |point, _op| {
            let park = park.clone();
            let arrived = arrived.clone();
            Box::pin(async move {
                if point == HookPoint::PreTransaction
                    && !arrived.swap(true, std::sync::atomic::Ordering::SeqCst)
                {
                    park.notified().await;
                }
            })
        }));
    }

    let coordinator = env.coordinator.clone();
    let op_id = op.operation_id;
    let waiter =
        tokio::spawn(async move { coordinator.save_operation(&ctx(), &op_id).await.unwrap() });
    while !arrived.load(std::sync::atomic::Ordering::SeqCst) {
        tokio::time::sleep(std::time::Duration::from_millis(2)).await;
    }
    // Drop/abort the invoking waiter at the boundary (IPC caller
    // cancellation).
    waiter.abort();
    use crate::edit_coordinator::OperationStatus;
    let status = env
        .coordinator
        .operation_status(&ctx(), &env.session, &op.operation_id)
        .await
        .unwrap();
    assert!(matches!(status, OperationStatus::InFlight), "{status:?}");

    // Release the gate: the backend-owned worker — not the aborted
    // caller — completes the durable commit.
    park.notify_waiters();
    let mut final_status = None;
    for _ in 0..400 {
        let status = env
            .coordinator
            .operation_status(&ctx(), &env.session, &op.operation_id)
            .await
            .unwrap();
        if !matches!(status, OperationStatus::InFlight | OperationStatus::Pending) {
            final_status = Some(status);
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    assert!(
        matches!(final_status, Some(OperationStatus::Applied { .. })),
        "{final_status:?}"
    );
    assert_eq!(
        column_value(&env, ContentField::SoapNote).as_deref(),
        Some("Durable work.")
    );
    assert_eq!(
        identity_gen(&env.db, env.recording, ContentField::SoapNote),
        expected0 + 1
    );
    // The immutable value and worker handle remain in the registry.
    let out = env
        .coordinator
        .save_operation(&ctx(), &op.operation_id)
        .await
        .unwrap();
    assert!(matches!(out, SaveOutcome::Replayed(_)));
}

#[tokio::test]
async fn e15_5_postcommit_preack_cancellation_replays_exactly_once() {
    let mut env = env();
    env.session = begin(&env.coordinator, &ctx()).await;
    let expected0 = identity_gen(&env.db, env.recording, ContentField::SoapNote);
    let (op, _) = env
        .coordinator
        .register_operation(
            &ctx(),
            req(&env, ContentField::SoapNote, 1, expected0, "Once only."),
        )
        .await
        .unwrap();

    // Use a simpler deterministic mechanism: notify-based park. The hook
    // is ONE-SHOT: it must gate only the FIRST op's post-commit window —
    // a later op in the same test also crosses PostCommitPreAck, and
    // parking there would strand it forever (nothing else notifies).
    let park = Arc::new(tokio::sync::Notify::new());
    let arrived = Arc::new(std::sync::atomic::AtomicBool::new(false));
    {
        let park = park.clone();
        let arrived = arrived.clone();
        env.coordinator.add_hook(Arc::new(move |point, _op| {
            let park = park.clone();
            let arrived = arrived.clone();
            Box::pin(async move {
                if point == HookPoint::PostCommitPreAck
                    && !arrived.swap(true, std::sync::atomic::Ordering::SeqCst)
                {
                    park.notified().await;
                }
            })
        }));
    }

    let coordinator = env.coordinator.clone();
    let op_id = op.operation_id;
    let waiter =
        tokio::spawn(async move { coordinator.save_operation(&ctx(), &op_id).await.unwrap() });
    while !arrived.load(std::sync::atomic::Ordering::SeqCst) {
        tokio::time::sleep(std::time::Duration::from_millis(2)).await;
    }
    // Cancel the waiter in the post-commit/pre-ack window.
    waiter.abort();
    park.notify_waiters();

    // Wait for the terminal outcome.
    use crate::edit_coordinator::OperationStatus;
    let mut final_status = None;
    for _ in 0..400 {
        let status = env
            .coordinator
            .operation_status(&ctx(), &env.session, &op.operation_id)
            .await
            .unwrap();
        if !matches!(status, OperationStatus::InFlight | OperationStatus::Pending) {
            final_status = Some(status);
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    assert!(
        matches!(final_status, Some(OperationStatus::Applied { .. })),
        "{final_status:?}"
    );

    // Exact replay: same receipt, NO second write or identity advance.
    let out = env
        .coordinator
        .save_operation(&ctx(), &op.operation_id)
        .await
        .unwrap();
    let SaveOutcome::Replayed(receipt) = out else {
        panic!("{out:?}")
    };
    assert_eq!(receipt.result_generation, expected0 + 1);
    assert_eq!(
        identity_gen(&env.db, env.recording, ContentField::SoapNote),
        expected0 + 1
    );
    {
        let conn = env.db.conn().unwrap();
        assert_eq!(
            EditReceiptRepo::count_for_recording(&conn, &env.recording).unwrap(),
            1
        );
    }

    // Replay after a LATER commit still returns the ORIGINAL receipt.
    let out = register_apply(&env, ContentField::SoapNote, 2, expected0 + 1, "Second op.").await;
    assert!(matches!(out, SaveOutcome::Applied(_)));
    let out = env
        .coordinator
        .save_operation(&ctx(), &op.operation_id)
        .await
        .unwrap();
    assert!(matches!(out, SaveOutcome::Replayed(_)));
    assert_eq!(
        identity_gen(&env.db, env.recording, ContentField::SoapNote),
        expected0 + 2
    );
}

/// Failed save + newer registration: retry of the failed old op is
/// fenced (stale) — an old A is never put back over a newer B.
#[tokio::test]
async fn e15_5_failed_retry_never_puts_old_a_over_newer_b() {
    let mut env = env();
    env.session = begin(&env.coordinator, &ctx()).await;
    let expected0 = identity_gen(&env.db, env.recording, ContentField::SoapNote);

    // A fails via an activated receipt fault.
    {
        let conn = env.db.conn().unwrap();
        conn.execute_batch(
            "CREATE TRIGGER fault_r BEFORE INSERT ON recording_edit_receipts
             BEGIN SELECT RAISE(ABORT, 'fault'); END;",
        )
        .unwrap();
    }
    let (op_a, _) = env
        .coordinator
        .register_operation(&ctx(), req(&env, ContentField::SoapNote, 1, expected0, "A"))
        .await
        .unwrap();
    let out = env
        .coordinator
        .save_operation(&ctx(), &op_a.operation_id)
        .await
        .unwrap();
    assert!(matches!(out, SaveOutcome::Failed { .. }));

    // B registers while A is failed; fault clears.
    let (op_b, _) = env
        .coordinator
        .register_operation(&ctx(), req(&env, ContentField::SoapNote, 2, expected0, "B"))
        .await
        .unwrap();
    {
        let conn = env.db.conn().unwrap();
        conn.execute_batch("DROP TRIGGER fault_r;").unwrap();
    }

    // Retry A: fenced by B's registration — never applied over B.
    let out = env
        .coordinator
        .save_operation(&ctx(), &op_a.operation_id)
        .await
        .unwrap();
    assert!(matches!(out, SaveOutcome::Stale { .. }), "{out:?}");
    let out = env
        .coordinator
        .save_operation(&ctx(), &op_b.operation_id)
        .await
        .unwrap();
    assert!(matches!(out, SaveOutcome::Applied(_)));
    assert_eq!(
        column_value(&env, ContentField::SoapNote).as_deref(),
        Some("B")
    );
}

/// Flush: honest finite report; empty registry genuinely succeeds;
/// unresolved work stays listed and retained.
#[tokio::test]
async fn e15_5_flush_report_honest_and_non_destructive() {
    let mut env = env();
    env.session = begin(&env.coordinator, &ctx()).await;

    // Empty registry: genuine success.
    let report = env.coordinator.flush(&ctx(), Some(env.session)).await;
    assert!(report.all_settled());
    assert!(report.committed.is_empty());

    // A pending op: flush drives it to commit and reports it.
    let expected0 = identity_gen(&env.db, env.recording, ContentField::SoapNote);
    let (op, _) = env
        .coordinator
        .register_operation(
            &ctx(),
            req(&env, ContentField::SoapNote, 1, expected0, "Flushed."),
        )
        .await
        .unwrap();
    let report = env.coordinator.flush(&ctx(), Some(env.session)).await;
    assert!(report.all_settled(), "{report:?}");
    assert_eq!(report.committed.len(), 1);
    assert_eq!(
        column_value(&env, ContentField::SoapNote).as_deref(),
        Some("Flushed.")
    );

    // A conflicting op is reported conflicting, retained, and blocks
    // all_settled.
    {
        let conn = env.db.conn().unwrap();
        medical_db::recordings::RecordingsRepo::persist_producer_update(
            &conn,
            &env.recording,
            &medical_db::recordings::ProducerPersist {
                soap_note: Some("External writer.".into()),
                ..Default::default()
            },
        )
        .unwrap();
    }
    let (op2, _) = env
        .coordinator
        .register_operation(
            &ctx(),
            req(&env, ContentField::SoapNote, 2, expected0, "Doomed."),
        )
        .await
        .unwrap();
    let report = env.coordinator.flush(&ctx(), Some(env.session)).await;
    assert!(!report.all_settled());
    assert_eq!(report.conflicting.len(), 1, "{report:?}");
    use crate::edit_coordinator::OperationStatus;
    let status = env
        .coordinator
        .operation_status(&ctx(), &env.session, &op2.operation_id)
        .await
        .unwrap();
    assert!(matches!(status, OperationStatus::Conflict { .. }));
    // The committed op's handles/value remain (flush copied, not took).
    let status = env
        .coordinator
        .operation_status(&ctx(), &env.session, &op.operation_id)
        .await
        .unwrap();
    assert!(matches!(status, OperationStatus::Applied { .. }));
}

// ── E15-6: epoch / session / anti-replay ────────────────────────────

/// Spoofed webview, retired session and old epoch all refuse BEFORE
/// any DB mutation; retirement refuses unresolved work; a new session
/// does not dispose the predecessor's unresolved work.
#[tokio::test]
async fn e15_6_session_authority_and_anti_replay() {
    let mut env = env();
    env.session = begin(&env.coordinator, &ctx()).await;
    let expected0 = identity_gen(&env.db, env.recording, ContentField::SoapNote);

    // Spoofed webview refuses.
    let err = env
        .coordinator
        .register_operation(
            &spoofed_ctx(),
            req(&env, ContentField::SoapNote, 1, expected0, "x"),
        )
        .await
        .unwrap_err();
    assert!(
        matches!(err, CoordinatorError::SpoofedWebview { .. }),
        "{err}"
    );

    // Old epoch refuses before the DB.
    let mut stale = req(&env, ContentField::SoapNote, 1, expected0, "x");
    stale.app_epoch = Uuid::new_v4();
    let err = env
        .coordinator
        .register_operation(&ctx(), stale)
        .await
        .unwrap_err();
    assert!(matches!(err, CoordinatorError::OldEpoch { .. }), "{err}");

    // Register a real op, leave it PENDING: retirement must refuse.
    let (op, _) = env
        .coordinator
        .register_operation(
            &ctx(),
            req(&env, ContentField::SoapNote, 1, expected0, "Pending."),
        )
        .await
        .unwrap();
    let err = env
        .coordinator
        .retire_session(&ctx(), &env.session)
        .await
        .unwrap_err();
    assert!(matches!(err, CoordinatorError::RetireRefused(_)), "{err}");

    // A NEW session does not dispose the predecessor's work: the old
    // session's op is still there and still saveable.
    let second = begin(&env.coordinator, &ctx()).await;
    assert_ne!(second, env.session);
    let out = env
        .coordinator
        .save_operation(&ctx(), &op.operation_id)
        .await
        .unwrap();
    assert!(matches!(out, SaveOutcome::Applied(_)));

    // With everything settled, retirement succeeds and further requests
    // for the session refuse.
    env.coordinator
        .retire_session(&ctx(), &env.session)
        .await
        .unwrap();
    let err = env
        .coordinator
        .register_operation(
            &ctx(),
            req(&env, ContentField::SoapNote, 2, expected0 + 1, "y"),
        )
        .await
        .unwrap_err();
    assert!(matches!(err, CoordinatorError::SessionRetired(_)), "{err}");
}

/// After a hard purge and same-UUID reinsert, an old operation is
/// never accepted — even though the receipt cascade removed it and the
/// recording UUID is identical (the new incarnation refuses the old
/// envelope).
#[tokio::test]
async fn e15_6_reincarnation_refuses_old_operations_after_purge() {
    let mut env = env();
    env.session = begin(&env.coordinator, &ctx()).await;
    let expected0 = identity_gen(&env.db, env.recording, ContentField::SoapNote);

    let (op, _) = env
        .coordinator
        .register_operation(
            &ctx(),
            req(&env, ContentField::SoapNote, 1, expected0, "Old life."),
        )
        .await
        .unwrap();
    let out = env
        .coordinator
        .save_operation(&ctx(), &op.operation_id)
        .await
        .unwrap();
    assert!(matches!(out, SaveOutcome::Applied(_)));

    // Hard purge (FK cascade removes the receipt), then reinsert a row
    // with the SAME recording UUID — a fresh incarnation. The row is
    // inserted directly at the target id (renaming an existing row's id
    // would violate the FKs that reference it).
    let old_incarnation = incarnation_of(&env.db, env.recording);
    {
        let conn = env.db.conn().unwrap();
        conn.execute_batch("PRAGMA foreign_keys=ON;").unwrap();
        conn.execute(
            "DELETE FROM recordings WHERE id = ?1",
            [env.recording.to_string()],
        )
        .unwrap();
    }
    seed_recording_as(&env.db, env.recording, None);
    // RecordingsRepo::insert seeds fresh identity rows (new incarnation,
    // all fields at generation 0) — an explicit initialize is neither
    // needed nor allowed (it refuses an already-seeded recording).
    let new_incarnation = incarnation_of(&env.db, env.recording);
    assert_ne!(old_incarnation, new_incarnation);
    {
        let conn = env.db.conn().unwrap();
        assert_eq!(
            EditReceiptRepo::count_for_recording(&conn, &env.recording).unwrap(),
            0
        );
    }

    // The old op's envelope targets the dead incarnation: refuse — the
    // receipt is gone AND the identity mismatches, so it can neither
    // replay nor apply.
    let out = env
        .coordinator
        .save_operation(&ctx(), &op.operation_id)
        .await
        .unwrap();
    match &out {
        SaveOutcome::Refused(reason) => {
            assert!(
                reason.contains("incarnation") || reason.contains("identity"),
                "{reason}"
            );
        }
        other => panic!("expected Refused, got {other:?}"),
    }
    // And the new incarnation's text was untouched by the old op.
    assert_eq!(
        column_value(&env, ContentField::SoapNote).as_deref(),
        Some("Original SOAP.")
    );
}

// ── R3 permanent regression coverage (FERRISCRIBE-STAGE15-OWNER-R3-20261111) ──
//
// The three §8 discriminants below are the PRESERVED Codie-2213 RED
// witnesses (test-before-fix), ported byte-verbatim from the frozen
// evidence overlay `probes/app-e1b-overlay.rs` (freeze manifest
// 4408e45a…): they were RED on the rejected entry (receipts
// review-codie-2213/legs/d{1,2,3}-run-*) and are the permanent
// regression coverage for R3 repairs P-1/P-2/P-3. The E15-4 B-first
// delivery-order probe is ported alongside. The e15_9_class_* causal
// probes remain clone-only evidence overlays (mutant cycles).
// ── §8 discriminant 1: literal wire unknown-field refusal ───────────

/// SC-1 / E15-2 / runtime-contract §2: "Reject unknown field … no silent
/// normalization." `RegisterEditOperationPayload` (commands/edit_operations.rs
/// 47–59) carries `rename_all = "camelCase"` with NO `deny_unknown_fields`,
/// so serde's default silently IGNORES unknown JSON keys. This probe feeds
/// the payload struct LITERAL JSON — first a canonical control (must parse,
/// proving the probe's JSON is well-formed), then the same payload plus ONE
/// unknown wire key (must REFUSE). On the current candidate the second leg
/// is expected to FAIL: that failure is the discriminated product concern,
/// not a harness defect.
#[test]
fn e15_s8_wire_unknown_field_refused() {
    use crate::commands::edit_operations::RegisterEditOperationPayload;

    // Control leg — a canonical literal payload parses.
    let canonical = r#"{
        "operationId": "00000000-0000-0000-0000-000000000001",
        "appEpoch": "00000000-0000-0000-0000-000000000002",
        "sessionId": "00000000-0000-0000-0000-000000000003",
        "recordingId": "00000000-0000-0000-0000-000000000004",
        "incarnation": "00000000-0000-0000-0000-000000000005",
        "field": "soap_note",
        "sequence": "1",
        "expectedGeneration": "0",
        "value": "v"
    }"#;
    let control: Result<RegisterEditOperationPayload, _> = serde_json::from_str(canonical);
    assert!(
        control.is_ok(),
        "E15S8_WIRE_CONTROL_CANONICAL_PARSES (probe JSON is well-formed): {control:?}"
    );

    // Discriminant leg — the SAME payload with ONE unknown wire key.
    // Also exercises the exact bytes `acknowledge_edit_operation` accepts
    // (the ACK bridge reuses this payload type; it discards `value`, which
    // the coordinator-level exact-envelope ACK makes redundant — the
    // key-vs-receipt design point is recorded separately, not waived here).
    let hostile = r#"{
        "operationId": "00000000-0000-0000-0000-000000000001",
        "appEpoch": "00000000-0000-0000-0000-000000000002",
        "sessionId": "00000000-0000-0000-0000-000000000003",
        "recordingId": "00000000-0000-0000-0000-000000000004",
        "incarnation": "00000000-0000-0000-0000-000000000005",
        "field": "soap_note",
        "sequence": "1",
        "expectedGeneration": "0",
        "value": "v",
        "rogueClientField": "must not be silently accepted"
    }"#;
    let outcome: Result<RegisterEditOperationPayload, _> = serde_json::from_str(hostile);
    assert!(
        outcome.is_err(),
        "E15S8_WIRE_UNKNOWN_FIELD_REFUSED: the literal wire payload with an \
         unknown field was silently accepted (contract §2 requires refusal \
         with no silent normalization): {outcome:?}"
    );
}

// ── §8 discriminant 2: late pre-transaction newer-register fence ────

/// SC-2 / E15-4 / runtime-contract §3: "Newer registered backend sequence
/// fences any older NOT YET committed operation in same
/// session+recording+incarnation+target… worker arrival order/DB connection
/// queue is NOT authority." In `execute_save` the fence is checked (878–905)
/// BEFORE the awaited PreTransaction hook (911) and `spawn_blocking` (919);
/// `register_operation` takes no admission and `durable_apply` never
/// consults the highwater. Deterministic arrangement (ready/release
/// channels, no polling, no sleeps): park A's backend-owned worker at the
/// REAL PreTransaction hook (i.e. AFTER the fence check), register newer B
/// with the still-current identity while A is not committed, then release A.
///
/// Counterargument recorded for the reviewer (STATIC-AUDIT §8.2): the
/// per-target admission linearizes the DB write itself, and B has not yet
/// committed when A's transaction opens — a reading under which A's commit
/// is "already admitted". The LITERAL requirement, however, fences older
/// work at REGISTRATION time of the newer operation; this probe asserts the
/// literal requirement. If the exact candidate fails it, that is a genuine
/// product finding (preserve + STOP), not permission to patch.
#[tokio::test]
async fn e15_s8_pretx_newer_register_fences_uncommitted_a() {
    use crate::edit_coordinator::OperationStatus;
    let mut env = env();
    env.session = begin(&env.coordinator, &ctx()).await;
    let field = ContentField::SoapNote;
    let g0 = identity_gen(&env.db, env.recording, field);

    let (op_a, reg_a) = env
        .coordinator
        .register_operation(&ctx(), req(&env, field, 1, g0, "A-S8-OLDER"))
        .await
        .unwrap();
    assert!(matches!(reg_a, RegisterOutcome::Accepted), "E15S8_SETUP_A");

    // One-shot park at the REAL PreTransaction boundary for A only.
    let release = Arc::new(tokio::sync::Notify::new());
    let (arrived_tx, mut arrived_rx) = tokio::sync::mpsc::unbounded_channel::<()>();
    let op_a_id = op_a.operation_id;
    let release_for_hook = release.clone();
    env.coordinator.add_hook(Arc::new(move |point, hook_op| {
        let arrived_tx = arrived_tx.clone();
        let release = release_for_hook.clone();
        Box::pin(async move {
            if point == HookPoint::PreTransaction && hook_op == op_a_id {
                let _ = arrived_tx.send(());
                release.notified().await;
            }
        })
    }));

    let coordinator = env.coordinator.clone();
    let save_a =
        tokio::spawn(async move { coordinator.save_operation(&ctx(), &op_a_id).await.unwrap() });
    arrived_rx.recv().await.expect("E15S8_PARK_ARRIVED");

    // A is not committed and sits PAST the fence. Newer B registers against
    // the unchanged current identity.
    let (op_b, reg_b) = env
        .coordinator
        .register_operation(&ctx(), req(&env, field, 2, g0, "B-S8-NEWER"))
        .await
        .unwrap();
    assert!(matches!(reg_b, RegisterOutcome::Accepted), "E15S8_SETUP_B");
    assert!(
        matches!(
            env.coordinator
                .operation_status(&ctx(), &env.session, &op_b.operation_id)
                .await
                .unwrap(),
            OperationStatus::Pending
        ),
        "E15S8_SETUP_B_PENDING"
    );

    release.notify_waiters();
    let outcome_a = save_a.await.expect("E15S8_SAVE_A_TASK_JOINED");
    assert!(
        !matches!(outcome_a, SaveOutcome::Applied(_)),
        "E15S8_LATE_REGISTER_FENCES_UNCOMMITTED_A: older A committed AFTER \
         newer B registered while A was not yet committed (contract §3: the \
         newer REGISTERED sequence fences older NOT-YET-COMMITTED work; \
         worker arrival order is not authority): {outcome_a:?}"
    );

    // The newer work commits and is the ONLY semantic write.
    let outcome_b = env
        .coordinator
        .save_operation(&ctx(), &op_b.operation_id)
        .await
        .unwrap();
    assert!(
        matches!(outcome_b, SaveOutcome::Applied(_)),
        "E15S8_B_APPLIES: {outcome_b:?}"
    );
    assert_eq!(
        column_value(&env, field).as_deref(),
        Some("B-S8-NEWER"),
        "E15S8_FINAL_VALUE_IS_B"
    );
    assert_eq!(
        identity_gen(&env.db, env.recording, field),
        g0 + 1,
        "E15S8_SINGLE_IDENTITY_ADVANCE"
    );
}

// ── §8 discriminant 3: honest auth-scoped flush result ──────────────

/// SC-3 / E15-5 / E15-6 / runtime-contract §4: the flush report is an
/// "explicit finite report … empty genuinely acknowledged registry may
/// succeed" (E15-5: "empty-genuine success only"). `flush(Some(session))`
/// returns `FlushReport::default()` when authentication fails
/// (coordinator 1220–1227), and `all_settled()` (309–311) is TRUE for that
/// empty report — so a session WITH unresolved pending work is reported as
/// settled to a caller whose context failed authentication. The control
/// leg proves a genuinely empty registry still succeeds honestly; the
/// discriminant leg requires that a session with PENDING work is never
/// reported all_settled, whatever the caller's provenance. The
/// authentication failure here is the INPUT under test (the report's
/// honesty), never a causal RED.
#[tokio::test]
async fn e15_s8_flush_auth_failure_not_reported_settled() {
    let mut env = env();
    env.session = begin(&env.coordinator, &ctx()).await;

    // Control: a genuinely empty registry flushes to honest all_settled.
    let empty_session = begin(&env.coordinator, &ctx()).await;
    let genuine = env.coordinator.flush(&ctx(), Some(empty_session)).await;
    assert!(
        genuine.all_settled(),
        "E15S8_FLUSH_CONTROL_EMPTY_GENUINE: {genuine:?}"
    );

    // A session with UNRESOLVED pending work.
    let g0 = identity_gen(&env.db, env.recording, ContentField::SoapNote);
    let (_op, reg) = env
        .coordinator
        .register_operation(
            &ctx(),
            req(&env, ContentField::SoapNote, 1, g0, "PENDING-S8"),
        )
        .await
        .unwrap();
    assert!(
        matches!(reg, RegisterOutcome::Accepted),
        "E15S8_SETUP_PENDING"
    );

    let report = env
        .coordinator
        .flush(&spoofed_ctx(), Some(env.session))
        .await;
    assert!(
        !report.all_settled(),
        "E15S8_FLUSH_AUTH_FAILURE_MUST_NOT_REPORT_SETTLED: this session has \
         unresolved pending work, but the auth-failed flush returned a \
         default report claiming all_settled (contract §4: empty-genuine \
         success only): {report:?}"
    );
}

// ── E15-4 missing delivery order: B saved FIRST ─────────────────────

/// E15-4: "deliver saves/acks/registers in both orders". The existing
/// `e15_4_order_fence_older_cannot_replace_newer` executes the A-saved-
/// first order only; this probe executes the missing B-first order: B's
/// save is delivered first and commits, A's later save is fenced, B's
/// value/identity are retained, exactly one identity advance.
#[tokio::test]
async fn e15_4_order_b_saved_first_then_a_is_fenced() {
    let mut env = env();
    env.session = begin(&env.coordinator, &ctx()).await;
    let field = ContentField::SoapNote;
    let g0 = identity_gen(&env.db, env.recording, field);

    let (op_a, _) = env
        .coordinator
        .register_operation(&ctx(), req(&env, field, 1, g0, "A-ORDER"))
        .await
        .unwrap();
    let (op_b, _) = env
        .coordinator
        .register_operation(&ctx(), req(&env, field, 2, g0, "B-ORDER"))
        .await
        .unwrap();

    // Delivery order 2: B first — commits.
    let out_b = env
        .coordinator
        .save_operation(&ctx(), &op_b.operation_id)
        .await
        .unwrap();
    assert!(
        matches!(out_b, SaveOutcome::Applied(_)),
        "E15_4B_B_FIRST_APPLIES: {out_b:?}"
    );
    assert_eq!(column_value(&env, field).as_deref(), Some("B-ORDER"));

    // A's later save can never replace or resurrect over B.
    let out_a = env
        .coordinator
        .save_operation(&ctx(), &op_a.operation_id)
        .await
        .unwrap();
    assert!(
        matches!(out_a, SaveOutcome::Stale { .. }),
        "E15_4B_LATE_A_FENCED: {out_a:?}"
    );
    assert_eq!(
        column_value(&env, field).as_deref(),
        Some("B-ORDER"),
        "E15_4B_B_RETAINED"
    );
    assert_eq!(
        identity_gen(&env.db, env.recording, field),
        g0 + 1,
        "E15_4B_SINGLE_ADVANCE"
    );
}

// ── P-3 supplement: refused flush leaks nothing; same-process retry ──

/// R3 repair P-3 permanent regression: the auth-refused flush report is
/// a truthful finite REFUSAL — `all_settled()` false, every operation
/// bucket empty (no protected work leaked to the untrusted context),
/// and the refusal never corrupts state: the SAME session then flushes
/// normally through its authentic context, driving the pending work to
/// a durable commit (legitimate same-process retry).
#[tokio::test]
async fn e15_s8_flush_auth_refusal_leaks_nothing_and_retries() {
    let mut env = env();
    env.session = begin(&env.coordinator, &ctx()).await;
    let g0 = identity_gen(&env.db, env.recording, ContentField::SoapNote);
    let (op, reg) = env
        .coordinator
        .register_operation(
            &ctx(),
            req(
                &env,
                ContentField::SoapNote,
                1,
                g0,
                "SYNTHETIC_E18_NOTE_ID_PATH_SQL_KEY_ERROR",
            ),
        )
        .await
        .unwrap();
    assert!(
        matches!(reg, RegisterOutcome::Accepted),
        "E15P3_SETUP_PENDING"
    );

    let report = env
        .coordinator
        .flush(&spoofed_ctx(), Some(env.session))
        .await;
    assert!(
        !report.all_settled(),
        "E15P3_REFUSED_NOT_SETTLED: {report:?}"
    );
    assert_eq!(
        serde_json::to_value(report.diagnostic().unwrap()).unwrap(),
        serde_json::json!({"category":"edit_barrier_refused","count":1}),
        "E18_BARRIER_NO_RAW_FIELDS"
    );
    assert!(
        report.refused.is_some(),
        "E15P3_REFUSAL_RECORDED: {report:?}"
    );
    // No protected work is leaked to the untrusted context.
    assert!(
        report.committed.is_empty()
            && report.replayed.is_empty()
            && report.stale.is_empty()
            && report.conflicting.is_empty()
            && report.failed.is_empty()
            && report.uncertain.is_empty(),
        "E15P3_NO_LEAKED_KEYS: {report:?}"
    );
    // The refusal drove nothing: the operation is still pending.
    use crate::edit_coordinator::OperationStatus;
    let status = env
        .coordinator
        .operation_status(&ctx(), &env.session, &op.operation_id)
        .await
        .unwrap();
    assert!(
        matches!(status, OperationStatus::Pending),
        "E15P3_STILL_PENDING: {status:?}"
    );

    // Legitimate same-process retry: the authentic context flushes the
    // SAME session normally and the work commits durably.
    let report = env.coordinator.flush(&ctx(), Some(env.session)).await;
    assert!(report.all_settled(), "E15P3_RETRY_FLUSH_HONEST: {report:?}");
    assert_eq!(
        report.committed.len(),
        1,
        "E15P3_RETRY_COMMITTED: {report:?}"
    );
    assert!(
        report.refused.is_none(),
        "E15P3_RETRY_NOT_REFUSED: {report:?}"
    );
    assert_eq!(
        column_value(&env, ContentField::SoapNote).as_deref(),
        Some("SYNTHETIC_E18_NOTE_ID_PATH_SQL_KEY_ERROR"),
        "E15P3_DURABLE_VALUE"
    );
}

// ════════════════════════════════════════════════════════════════════
// Stage15 focused closure C1 (FERRISCRIBE-STAGE15-CLOSE-20261112) —
// E15-2 literal wire precision-boundary roundtrip and E15-3 explicit
// fixed-clock A→B→A equal-LWW/generation oracle. The clock seam is the
// ONE narrow production injection authorized by CLOSURE.md §E15-3
// (deep-boundary timestamp parameter in recordings_edit.rs +
// per-coordinator immutable clock delegate; default stays live
// `Utc::now` for every non-test construction).
// ════════════════════════════════════════════════════════════════════

/// The frozen persistence-layer stamp for the fixed-clock oracle. Shaped
/// exactly like `chrono::Utc::now().to_rfc3339()` output so the equal-LWW
/// assertion exercises the real stored format.
const E15_S3_FIXED_CLOCK: &str = "2026-01-01T00:00:00.000000000+00:00";

fn row_updated_at(env: &Env) -> String {
    let conn = env.db.conn().unwrap();
    conn.query_row(
        "SELECT updated_at FROM recordings WHERE id = ?1",
        [env.recording.to_string()],
        |r| r.get(0),
    )
    .unwrap()
}

/// The persistence-layer LWW revision stamp actually stored for one
/// field's arm (column fields stamp their own name; the synopsis arm
/// stamps "metadata" — the producer path's exact shape).
fn revision_stamp(env: &Env, field: ContentField) -> Option<String> {
    let conn = env.db.conn().unwrap();
    let rev_field = if field == ContentField::Synopsis {
        "metadata"
    } else {
        field.as_str()
    };
    medical_db::ContentSyncRepo::revisions_for(&conn, &env.recording)
        .unwrap()
        .into_iter()
        .find(|r| r.field == rev_field)
        .map(|r| r.updated_at)
}

fn fixed_clock_env() -> Env {
    let db = test_db();
    let coordinator = EditCoordinator::with_clock_for_tests(
        Arc::clone(&db),
        Arc::new(|| E15_S3_FIXED_CLOCK.to_string()),
    );
    let recording = seed_recording(&db, Some("Original transcript text."));
    Env {
        coordinator,
        session: Uuid::nil(),
        db,
        recording,
    }
}

/// E15-3 fixed-clock oracle (original brief line 32; closure §E15-3):
/// A→B→A on EVERY one of the seven field paths with the persistence
/// layer's clock GENUINELY FROZEN — all three commits carry IDENTICAL
/// LWW revision stamps and identical `updated_at` row stamps while the
/// Stage14 identity generations advance 0→1→2→3, receipts are exact,
/// and a post-ABA re-save of the FIRST operation is an exact durable
/// REPLAY (no second semantic write, no identity advance, no extra
/// receipt). Not rapid-real-saves, not overwritten-after-the-fact
/// timestamps, not static inspection: the stamp source itself is fixed
/// at the persistence boundary.
#[tokio::test]
async fn e15_s3_fixed_clock_aba_lww_equal() {
    for field in ContentField::ALL {
        let mut env = fixed_clock_env();
        env.session = begin(&env.coordinator, &ctx()).await;
        let g0 = identity_gen(&env.db, env.recording, field);

        // A → B → A under the frozen clock, asserting the EQUAL LWW
        // stamps and the generation advance after EVERY commit.
        let mut first_op = None;
        for (step, (seq, value)) in [(1i64, "A"), (2, "B"), (3, "A")].into_iter().enumerate() {
            let expected = g0 + step as i64;
            let (op, reg) = env
                .coordinator
                .register_operation(&ctx(), req(&env, field, seq, expected, value))
                .await
                .unwrap();
            assert!(
                matches!(reg, RegisterOutcome::Accepted),
                "{field:?}: {reg:?}"
            );
            let out = env
                .coordinator
                .save_operation(&ctx(), &op.operation_id)
                .await
                .unwrap();
            let SaveOutcome::Applied(receipt) = out else {
                panic!("{field:?}: {out:?}")
            };
            assert_eq!(receipt.result_generation, expected + 1, "{field:?}");
            // Generation advanced EXACTLY once for this commit.
            assert_eq!(identity_gen(&env.db, env.recording, field), expected + 1);
            // The persistence-layer LWW stamps are the FROZEN value —
            // equal across all three commits, observed interleaved.
            assert_eq!(
                revision_stamp(&env, field).as_deref(),
                Some(E15_S3_FIXED_CLOCK),
                "{field:?}: revision stamp must be the frozen clock after commit {}",
                step + 1
            );
            assert_eq!(
                row_updated_at(&env),
                E15_S3_FIXED_CLOCK,
                "{field:?}: updated_at must be the frozen clock after commit {}",
                step + 1
            );
            if step == 0 {
                first_op = Some(op);
            }
        }
        // Final ABA state: value back to A, generation 0→3, one receipt
        // per operation.
        assert_eq!(identity_gen(&env.db, env.recording, field), g0 + 3);
        assert_eq!(column_value(&env, field).as_deref(), Some("A"));
        {
            let conn = env.db.conn().unwrap();
            assert_eq!(
                EditReceiptRepo::count_for_recording(&conn, &env.recording).unwrap(),
                3
            );
        }

        // Replay does not double-apply under equal LWW: re-saving the
        // FIRST operation returns its ORIGINAL receipt and leaves the
        // ABA end-state untouched (identity stays g0+3, still 3 receipts,
        // value still A). A duplicate semantic write would advance the
        // identity or collide on the unique operationId receipt INSERT.
        let first_op = first_op.expect("first op retained");
        let replay = env
            .coordinator
            .save_operation(&ctx(), &first_op.operation_id)
            .await
            .unwrap();
        let SaveOutcome::Replayed(receipt) = replay else {
            panic!("{field:?}: expected Replayed, got {replay:?}")
        };
        assert_eq!(receipt.result_generation, g0 + 1, "{field:?}");
        assert_eq!(identity_gen(&env.db, env.recording, field), g0 + 3);
        assert_eq!(column_value(&env, field).as_deref(), Some("A"));
        {
            let conn = env.db.conn().unwrap();
            assert_eq!(
                EditReceiptRepo::count_for_recording(&conn, &env.recording).unwrap(),
                3,
                "{field:?}: replay must not add a receipt"
            );
        }
    }

    // Default (non-test) construction stays on the LIVE clock: a normal
    // coordinator in the same process stamps a real wall-clock value,
    // never the frozen literal — the override cannot leak.
    let mut live = env();
    live.session = begin(&live.coordinator, &ctx()).await;
    let g0 = identity_gen(&live.db, live.recording, ContentField::Referral);
    let (op, _) = live
        .coordinator
        .register_operation(
            &ctx(),
            req(&live, ContentField::Referral, 1, g0, "live-clock"),
        )
        .await
        .unwrap();
    let out = live
        .coordinator
        .save_operation(&ctx(), &op.operation_id)
        .await
        .unwrap();
    assert!(matches!(out, SaveOutcome::Applied(_)));
    assert_ne!(
        revision_stamp(&live, ContentField::Referral).as_deref(),
        Some(E15_S3_FIXED_CLOCK),
        "default construction must use the live clock, not the test override"
    );
}

/// E15-2 literal wire precision-boundary proof (original brief line 30;
/// closure §E15-2): the ACTUAL production payload type
/// (`RegisterEditOperationPayload`, deny_unknown_fields) and the ACTUAL
/// returned receipt/status wire types round-trip canonical decimal
/// STRINGS below/at/above the JS 2^53 boundary and at i64::MAX —
/// including 9007199254740993 (the first integer f64 cannot represent)
/// and 9223372036854775807 — through real deserialization, the real
/// `into_operation` validation, a real coordinator register/save/status
/// cycle, and the real `EditReceiptWire::of` serialization. Byte
/// assertions read serialized fields BY KEY (the type's own serde
/// contract), never by assumed key order; the quoted-decimal substring
/// check pins the literal bytes. Malformed/noncanonical/negative/
/// overflow decimals, a JSON-NUMBER sequence (the exact JS-precision
/// hazard), unknown wire keys and same-op envelope mismatch all refuse.
#[tokio::test]
async fn e15_s2_wire_precision_roundtrip() {
    use crate::commands::edit_operations::{
        EditReceiptWire, RegisterEditOperationPayload, SaveEditOperationResult,
    };

    fn wire_json(env: &Env, seq: &str, exp: &str) -> String {
        format!(
            r#"{{"operationId":"{}","appEpoch":"{}","sessionId":"{}","recordingId":"{}","incarnation":"{}","field":"referral","sequence":"{seq}","expectedGeneration":"{exp}","value":"wire-echo"}}"#,
            Uuid::new_v4(),
            env.coordinator.app_epoch(),
            env.session,
            env.recording,
            incarnation_of(&env.db, env.recording),
        )
    }

    fn to_request(p: &RegisterEditOperationPayload) -> crate::edit_coordinator::RegisterRequest {
        crate::edit_coordinator::RegisterRequest {
            operation_id: Uuid::parse_str(&p.operation_id).unwrap(),
            app_epoch: Uuid::parse_str(&p.app_epoch).unwrap(),
            session_id: Uuid::parse_str(&p.session_id).unwrap(),
            recording_id: Uuid::parse_str(&p.recording_id).unwrap(),
            incarnation: Uuid::parse_str(&p.incarnation).unwrap(),
            field: ContentField::from_str_exact(&p.field).unwrap(),
            sequence: p.sequence.clone(),
            expected_generation: p.expected_generation.clone(),
            value: p.value.clone(),
        }
    }

    // 1. Deserialization + real validation across the boundary set.
    for seq_str in [
        "1",
        "9007199254740992",
        "9007199254740993",
        "9223372036854775807",
    ] {
        let env = env(); // no session needed for the pure legs
        let p: RegisterEditOperationPayload =
            serde_json::from_str(&wire_json(&env, seq_str, "0")).unwrap();
        // The exact quoted-decimal STRING survives deserialization.
        assert_eq!(
            p.sequence, seq_str,
            "wire sequence string must survive verbatim"
        );
        assert_eq!(p.expected_generation, "0");
        // Real validation parses it to the exact i64 (not f64, not lossy).
        let (op, _value) = to_request(&p).into_operation().unwrap();
        assert_eq!(op.sequence, seq_str.parse::<i64>().unwrap());
        assert_eq!(op.sequence.to_string(), seq_str);
    }

    // 2. Wire refusals on the actual payload/validation path.
    let wire_env = env();
    // (a) A JSON NUMBER where a decimal string is required — the exact
    //     JS 2^53 hazard — must refuse at the serde boundary.
    let numeric = wire_json(&wire_env, "9007199254740993", "0").replace(
        "\"sequence\":\"9007199254740993\"",
        "\"sequence\":9007199254740993",
    );
    assert!(
        serde_json::from_str::<RegisterEditOperationPayload>(&numeric).is_err(),
        "E15S2_JSON_NUMBER_REFUSED: a numeric sequence must not coerce to the decimal-string wire"
    );
    // (b) Noncanonical/negative/fractional/overflow decimals parse as
    //     strings but refuse in REAL validation.
    for bad in [
        "01",
        "+1",
        "-1",
        "1.0",
        "9223372036854775808",
        "9007199254740993x",
    ] {
        let p: RegisterEditOperationPayload =
            serde_json::from_str(&wire_json(&wire_env, bad, "0")).unwrap();
        let err = to_request(&p).into_operation().unwrap_err();
        assert!(
            matches!(err, CoordinatorError::MalformedEnvelope(_)),
            "E15S2_NONCANONICAL_REFUSED ({bad:?}): {err}"
        );
    }
    // (c) Unknown wire key refuses (deny_unknown_fields — the P-1
    //     repair; twin of e15_s8_wire_unknown_field_refused).
    let hostile = wire_json(&wire_env, "1", "0").replace(
        "\"value\":\"wire-echo\"",
        "\"value\":\"wire-echo\",\"rogue\":1",
    );
    assert!(
        serde_json::from_str::<RegisterEditOperationPayload>(&hostile).is_err(),
        "E15S2_UNKNOWN_FIELD_REFUSED"
    );

    // 3. Real validation/echo through the production coordinator: the
    //    receipt and status wire types carry the exact decimals.
    let mut env = env();
    env.session = begin(&env.coordinator, &ctx()).await;
    let mut prev_op = None;
    for (seq_str, exp_str) in [
        ("9007199254740993", "0"), // above 2^53, first f64-unrepresentable integer
        ("9223372036854775807", "1"), // i64::MAX
    ] {
        let p: RegisterEditOperationPayload =
            serde_json::from_str(&wire_json(&env, seq_str, exp_str)).unwrap();
        let (op, outcome) = env
            .coordinator
            .register_operation(&ctx(), to_request(&p))
            .await
            .unwrap();
        assert!(matches!(outcome, RegisterOutcome::Accepted), "{outcome:?}");
        assert_eq!(
            op.sequence.to_string(),
            seq_str,
            "register echoes exact decimal"
        );
        let save = env
            .coordinator
            .save_operation(&ctx(), &op.operation_id)
            .await
            .unwrap();
        let SaveOutcome::Applied(receipt) = save else {
            panic!("{save:?}")
        };
        assert_eq!(receipt.operation.sequence.to_string(), seq_str);

        // The REAL production receipt wire mapping + its serialization
        // contract: every decimal is a quoted string, byte-exact.
        let expected_result_gen = (exp_str.parse::<i64>().unwrap() + 1).to_string();
        let wire = EditReceiptWire::of(&receipt);
        let v = serde_json::to_value(&wire).unwrap();
        assert!(
            v["sequence"].is_string(),
            "receipt sequence must serialize as a string, not a number: {v}"
        );
        assert_eq!(v["sequence"].as_str(), Some(seq_str));
        assert_eq!(v["expectedGeneration"].as_str(), Some(exp_str));
        assert_eq!(
            v["resultGeneration"].as_str(),
            Some(expected_result_gen.as_str())
        );
        let serialized = serde_json::to_string(&wire).unwrap();
        assert!(
            serialized.contains(&format!("\"{seq_str}\"")),
            "serialized receipt must contain the exact quoted decimal: {serialized}"
        );
        // The full tagged save result carries it too.
        let result = SaveEditOperationResult::Applied { receipt: wire };
        let rv = serde_json::to_value(&result).unwrap();
        assert_eq!(rv["status"].as_str(), Some("applied"));
        assert_eq!(rv["receipt"]["sequence"].as_str(), Some(seq_str));

        // Durable echo: the stored receipt row holds the exact i64.
        {
            let conn = env.db.conn().unwrap();
            let stored = EditReceiptRepo::find_by_operation_id(&conn, &op.operation_id)
                .unwrap()
                .expect("stored receipt");
            assert_eq!(stored.sequence.to_string(), seq_str);
        }

        // Same-op envelope mismatch refuses (exact identity binding).
        if let Some(first) = prev_op {
            let err = env
                .coordinator
                .register_operation(
                    &ctx(),
                    crate::edit_coordinator::RegisterRequest {
                        operation_id: first,
                        app_epoch: env.coordinator.app_epoch(),
                        session_id: env.session,
                        recording_id: env.recording,
                        incarnation: incarnation_of(&env.db, env.recording),
                        field: ContentField::Referral,
                        sequence: seq_str.to_string(),
                        expected_generation: exp_str.to_string(),
                        value: "DIFFERENT-VALUE".into(),
                    },
                )
                .await
                .unwrap_err();
            assert!(
                matches!(err, CoordinatorError::DuplicateMismatch(_)),
                "E15S2_DUPLICATE_MISMATCH_REFUSED: {err}"
            );
        }
        prev_op = Some(op.operation_id);
    }

    // Status read echoes the same exact decimals.
    let last = prev_op.expect("two boundary saves completed");
    use crate::edit_coordinator::OperationStatus;
    let status = env
        .coordinator
        .operation_status(&ctx(), &env.session, &last)
        .await
        .unwrap();
    let OperationStatus::Applied { receipt, .. } = status else {
        panic!("{status:?}")
    };
    assert_eq!(
        receipt.operation.sequence.to_string(),
        "9223372036854775807"
    );
    let wire = EditReceiptWire::of(&receipt);
    assert_eq!(
        serde_json::to_value(&wire).unwrap()["sequence"].as_str(),
        Some("9223372036854775807")
    );
}
