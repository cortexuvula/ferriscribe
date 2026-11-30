//! Deterministic synthetic trusted-context tests of ACTUAL coordinator code.
//! No native IPC/provider/keychain; shared Stage15 in-memory fixtures only.
use super::*;
use crate::edit_coordinator::FrontierPhase;

async fn ready_env() -> Env {
    let mut e = env();
    e.session = begin(&e.coordinator, &ctx()).await;
    e.coordinator
        .ready_frontier(&ctx(), e.session)
        .await
        .unwrap();
    e
}
async fn flushed(e: &Env, attempt: Uuid) -> bool {
    let mut rx = e.coordinator.start_frontier_flush(attempt).await.unwrap();
    loop {
        if let Some(result) = *rx.borrow_and_update() {
            return result;
        }
        rx.changed().await.unwrap();
    }
}

#[tokio::test]
async fn missing_unready_spoof_stale_and_three_entrypoint_same_attempt() {
    let e = env();
    assert!(e.coordinator.begin_frontier().await.is_err());
    let session = begin(&e.coordinator, &ctx()).await;
    assert!(e.coordinator.begin_frontier().await.is_err());
    assert!(
        e.coordinator
            .ready_frontier(&spoofed_ctx(), session)
            .await
            .is_err()
    );
    e.coordinator.ready_frontier(&ctx(), session).await.unwrap();
    e.coordinator
        .check_frontier_webviews(&["main".into()])
        .await
        .unwrap();
    assert!(
        e.coordinator
            .check_frontier_webviews(&["unregistered".into()])
            .await
            .is_err()
    );
    let (close, owner) = e.coordinator.begin_frontier().await.unwrap();
    assert!(owner);
    let (menuquit, owner) = e.coordinator.begin_frontier().await.unwrap();
    assert!(!owner);
    let (restart, owner) = e.coordinator.begin_frontier().await.unwrap();
    assert!(!owner);
    assert_eq!(close, menuquit);
    assert_eq!(close, restart);
    assert_eq!(
        e.coordinator.frontier_phase(close).await,
        FrontierPhase::Waiting
    );
    assert!(e.coordinator.commit_frontier(close).await.is_err());
    assert!(
        e.coordinator
            .acknowledge_frontier(&spoofed_ctx(), close)
            .await
            .is_err()
    );
    assert!(
        e.coordinator
            .acknowledge_frontier(&ctx(), Uuid::new_v4())
            .await
            .is_err()
    );
    assert!(!e.coordinator.resume_frontier(Uuid::new_v4()).await);
    e.coordinator
        .acknowledge_frontier(&ctx(), close)
        .await
        .unwrap();
    assert_eq!(
        e.coordinator.frontier_phase(close).await,
        FrontierPhase::Sealed
    );
    assert!(flushed(&e, close).await);
    e.coordinator.commit_frontier(close).await.unwrap();
    assert!(e.coordinator.begin_session(&ctx()).await.is_err());
    assert!(e.coordinator.ready_frontier(&ctx(), session).await.is_err());
    assert!(e.coordinator.resume_frontier(close).await);
    let (retry, _) = e.coordinator.begin_frontier().await.unwrap();
    assert_ne!(close, retry);
    assert!(
        e.coordinator
            .acknowledge_frontier(&ctx(), close)
            .await
            .is_err()
    );
    assert!(!e.coordinator.resume_frontier(close).await);
    assert!(e.coordinator.resume_frontier(retry).await);
}

#[tokio::test]
async fn readiness_new_and_reload_participant_invalidate_then_retry() {
    for mode in ["readiness", "new", "reload"] {
        let e = ready_env().await;
        let (attempt, _) = e.coordinator.begin_frontier().await.unwrap();
        e.coordinator
            .acknowledge_frontier(&ctx(), attempt)
            .await
            .unwrap();
        match mode {
            "readiness" => {
                e.coordinator
                    .ready_frontier(&ctx(), e.session)
                    .await
                    .unwrap();
            }
            "new" => {
                e.coordinator.begin_session(&spoofed_ctx()).await.unwrap();
            }
            _ => {
                e.coordinator.begin_session(&ctx()).await.unwrap();
            }
        }
        assert_eq!(
            e.coordinator.frontier_phase(attempt).await,
            FrontierPhase::Invalidated
        );
        assert!(e.coordinator.commit_frontier(attempt).await.is_err());
        assert!(e.coordinator.resume_frontier(attempt).await);
        if mode == "readiness" {
            assert!(e.coordinator.begin_frontier().await.is_ok());
        } else {
            assert!(e.coordinator.begin_frontier().await.is_err());
        }
    }
}

#[tokio::test]
async fn multiple_targets_participants_and_late_input_registration_are_sealed() {
    let e = ready_env().await;
    let other = TrustedContext {
        webview_label: "other".into(),
    };
    let session_b = begin(&e.coordinator, &other).await;
    e.coordinator
        .ready_frontier(&other, session_b)
        .await
        .unwrap();
    let mut requests = Vec::new();
    for (n, field) in ContentField::ALL.iter().enumerate() {
        let mut r = req(&e, *field, 1, 0, "synthetic save before close");
        let context = if n % 2 == 0 { ctx() } else { other.clone() };
        if n % 2 != 0 {
            r.session_id = session_b;
        }
        let (op, _) = e.coordinator.register_operation(&context, r).await.unwrap();
        requests.push((context, op));
    }
    let (attempt, _) = e.coordinator.begin_frontier().await.unwrap();
    e.coordinator
        .acknowledge_frontier(&ctx(), attempt)
        .await
        .unwrap();
    assert_eq!(
        e.coordinator.frontier_phase(attempt).await,
        FrontierPhase::Waiting
    );
    assert!(
        e.coordinator
            .register_operation(&ctx(), req(&e, ContentField::SoapNote, 2, 1, "late"))
            .await
            .is_err()
    );
    e.coordinator
        .acknowledge_frontier(&other, attempt)
        .await
        .unwrap();
    assert!(e.coordinator.commit_frontier(attempt).await.is_err()); // pending != durable
    assert!(flushed(&e, attempt).await); // flushes BOTH actual authenticated contexts
    e.coordinator.commit_frontier(attempt).await.unwrap();
    for (context, op) in requests {
        assert!(matches!(
            e.coordinator
                .operation_status(&context, &op.session_id, &op.operation_id)
                .await
                .unwrap(),
            crate::edit_coordinator::OperationStatus::Applied { .. }
        ));
    }
    assert!(e.coordinator.resume_frontier(attempt).await);
    assert!(
        e.coordinator
            .register_operation(
                &ctx(),
                req(&e, ContentField::SoapNote, 2, 1, "retry after resume")
            )
            .await
            .is_ok()
    );
}

#[tokio::test]
async fn delayed_registration_cannot_insert_after_seal_and_cancelled_flush_survives() {
    let e = ready_env().await;
    let request = req(&e, ContentField::SoapNote, 1, 0, "owned worker");
    let (op, _) = e
        .coordinator
        .register_operation(&ctx(), request)
        .await
        .unwrap();
    let entered = Arc::new(tokio::sync::Semaphore::new(0));
    let release = Arc::new(tokio::sync::Semaphore::new(0));
    let (entered_hook, release_hook) = (entered.clone(), release.clone());
    let once = Arc::new(std::sync::atomic::AtomicBool::new(false));
    e.coordinator.add_hook(Arc::new(move |point, id| {
        let (entered, release, once) = (entered_hook.clone(), release_hook.clone(), once.clone());
        Box::pin(async move {
            if point == HookPoint::Admission
                && id == op.operation_id
                && !once.swap(true, std::sync::atomic::Ordering::SeqCst)
            {
                entered.add_permits(1);
                release.acquire().await.unwrap().forget();
            }
        })
    }));
    let worker = {
        let c = e.coordinator.clone();
        tokio::spawn(async move { c.save_operation(&ctx(), &op.operation_id).await })
    };
    entered.acquire().await.unwrap().forget(); // actual target admission held
    let delayed_request = req(&e, ContentField::SoapNote, 2, 1, "delayed before seal");
    let (started_tx, started_rx) = tokio::sync::oneshot::channel();
    let delayed = {
        let c = e.coordinator.clone();
        tokio::spawn(async move {
            started_tx.send(()).unwrap();
            c.register_operation(&ctx(), delayed_request).await
        })
    };
    started_rx.await.unwrap();
    let (attempt, _) = e.coordinator.begin_frontier().await.unwrap();
    e.coordinator
        .acknowledge_frontier(&ctx(), attempt)
        .await
        .unwrap();
    let receiver = e.coordinator.start_frontier_flush(attempt).await.unwrap();
    drop(receiver);
    worker.abort(); // IPC caller cancellation, not worker cancellation
    assert!(e.coordinator.commit_frontier(attempt).await.is_err());
    release.add_permits(1);
    assert!(delayed.await.unwrap().is_err()); // recheck at ACTUAL registry insertion
    // Re-saving joins existing owned worker/reconciles receipt (no second apply).
    assert!(matches!(
        e.coordinator
            .save_operation(&ctx(), &op.operation_id)
            .await
            .unwrap(),
        SaveOutcome::Applied(_) | SaveOutcome::Replayed(_)
    ));
    assert_eq!(identity_gen(&e.db, e.recording, ContentField::SoapNote), 1);
    e.coordinator.commit_frontier(attempt).await.unwrap();
    assert!(e.coordinator.resume_frontier(attempt).await);
}

#[tokio::test]
async fn conflict_refuses_exit_retains_work_and_explicit_new_retry_can_close() {
    let e = ready_env().await;
    let (op, _) = e
        .coordinator
        .register_operation(
            &ctx(),
            req(&e, ContentField::SoapNote, 1, 0, "retained original"),
        )
        .await
        .unwrap();
    {
        let conn = e.db.conn().unwrap();
        conn.execute("UPDATE recording_field_mutations SET generation = 1 WHERE recording_id = ?1 AND field = 'soap_note'", [e.recording.to_string()]).unwrap();
    }
    let (attempt, _) = e.coordinator.begin_frontier().await.unwrap();
    e.coordinator
        .acknowledge_frontier(&ctx(), attempt)
        .await
        .unwrap();
    assert!(!flushed(&e, attempt).await);
    assert!(e.coordinator.commit_frontier(attempt).await.is_err());
    assert!(matches!(
        e.coordinator
            .operation_status(&ctx(), &e.session, &op.operation_id)
            .await
            .unwrap(),
        crate::edit_coordinator::OperationStatus::Conflict { .. }
    ));
    e.coordinator.resume_frontier(attempt).await;
    // A newer sequence supersedes old unresolved work; no mutation of its envelope.
    let _ = e
        .coordinator
        .register_operation(
            &ctx(),
            req(&e, ContentField::SoapNote, 2, 1, "retained original"),
        )
        .await
        .unwrap();
    let (retry, _) = e.coordinator.begin_frontier().await.unwrap();
    e.coordinator
        .acknowledge_frontier(&ctx(), retry)
        .await
        .unwrap();
    assert!(flushed(&e, retry).await);
    e.coordinator.commit_frontier(retry).await.unwrap();
    assert_eq!(
        column_value(&e, ContentField::SoapNote).as_deref(),
        Some("retained original")
    );
}

#[tokio::test]
async fn authenticated_identity_read_all_seven_readonly_missing_trash_malformed_and_retired() {
    let e = ready_env().await;
    let before = {
        let conn = e.db.conn().unwrap();
        conn.total_changes()
    };
    let snapshot = e
        .coordinator
        .read_content_identities(&ctx(), e.session, e.recording)
        .await
        .unwrap();
    assert_eq!(snapshot.generations.len(), 7);
    assert!(snapshot.generations.values().all(|v| v == "0"));
    assert_eq!(
        snapshot.incarnation,
        incarnation_of(&e.db, e.recording).to_string()
    );
    assert_eq!(snapshot.app_epoch, e.coordinator.app_epoch().to_string());
    assert_eq!(
        {
            let conn = e.db.conn().unwrap();
            conn.total_changes()
        },
        before
    );
    assert!(
        e.coordinator
            .read_content_identities(&spoofed_ctx(), e.session, e.recording)
            .await
            .is_err()
    );
    assert!(
        e.coordinator
            .read_content_identities(&ctx(), Uuid::new_v4(), e.recording)
            .await
            .is_err()
    );
    assert!(
        e.coordinator
            .read_content_identities(&ctx(), e.session, Uuid::new_v4())
            .await
            .is_err()
    );
    {
        let conn = e.db.conn().unwrap();
        conn.execute(
            "UPDATE recordings SET deleted_at='2026-01-01' WHERE id=?1",
            [e.recording.to_string()],
        )
        .unwrap();
    }
    assert!(
        e.coordinator
            .read_content_identities(&ctx(), e.session, e.recording)
            .await
            .is_err()
    );
    {
        let conn = e.db.conn().unwrap();
        conn.execute(
            "UPDATE recordings SET deleted_at=NULL WHERE id=?1",
            [e.recording.to_string()],
        )
        .unwrap();
        conn.execute(
            "DELETE FROM recording_field_mutations WHERE recording_id=?1 AND field='chat'",
            [e.recording.to_string()],
        )
        .unwrap();
    }
    assert!(
        e.coordinator
            .read_content_identities(&ctx(), e.session, e.recording)
            .await
            .is_err()
    );
    e.coordinator
        .retire_session(&ctx(), &e.session)
        .await
        .unwrap();
    assert!(
        e.coordinator
            .read_content_identities(&ctx(), e.session, e.recording)
            .await
            .is_err()
    );
}
