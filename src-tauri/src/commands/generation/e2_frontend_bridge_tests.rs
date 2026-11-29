//! Combined TypeScript participant/ledger and Rust publish/Apply core journey.
//! Only the event/IPC transport is replaced with a loopback synthetic bridge.
use super::{
    e2_publish::{capture_start_snapshot, publish_or_create_draft},
    test_helpers::{MockCompletionProvider, build_test_state_with_provider},
};
use crate::edit_coordinator::{EditCoordinator, RendezvousAck, TrustedContext};
use axum::{
    Json, Router,
    extract::State,
    routing::{get, post},
};
use medical_db::{
    content_identity::{ContentField, ContentIdentityRepo},
    generated_drafts::GeneratedDraftsRepo,
};
use serde_json::{Value, json};
use std::{collections::HashMap, sync::Arc};
use tokio::sync::{Mutex, mpsc, oneshot};

#[derive(Clone)]
struct Bridge {
    context: Value,
    coordinator: Arc<EditCoordinator>,
    events: Arc<Mutex<mpsc::UnboundedReceiver<Value>>>,
    start: Arc<Mutex<Option<oneshot::Sender<()>>>>,
    proceed: Arc<Mutex<Option<oneshot::Sender<Value>>>>,
    result: Arc<Mutex<Option<oneshot::Receiver<Value>>>>,
}
async fn context(State(b): State<Bridge>) -> Json<Value> {
    Json(b.context)
}
async fn event(State(b): State<Bridge>) -> Json<Value> {
    Json(b.events.lock().await.recv().await.unwrap())
}
async fn start(State(b): State<Bridge>) -> Json<Value> {
    b.start.lock().await.take().unwrap().send(()).unwrap();
    Json(json!(true))
}
async fn proceed(State(b): State<Bridge>, Json(v): Json<Value>) -> Json<Value> {
    b.proceed.lock().await.take().unwrap().send(v).unwrap();
    Json(json!(true))
}
async fn result(State(b): State<Bridge>) -> Json<Value> {
    Json(b.result.lock().await.take().unwrap().await.unwrap())
}
async fn ack(State(b): State<Bridge>, Json(v): Json<Value>) -> Json<Value> {
    Json(json!(b.coordinator.resolve_rendezvous_ack(
        v["nonce"].as_str().unwrap().parse().unwrap(),
        RendezvousAck {
            session_id: v["sessionId"].as_str().unwrap().parse().unwrap(),
            clean: v["clean"].as_bool().unwrap(),
            has_unresolved_local_work: v["hasUnresolvedLocalWork"].as_bool().unwrap(),
        }
    )))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn r6_frontend_backend_publish_journey() {
    combined_journey("publish").await;
}
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn r6_frontend_backend_apply_journey() {
    combined_journey("apply").await;
}
async fn combined_journey(mode: &str) {
    let mut config = medical_core::types::settings::AppConfig::default();
    config.ai_provider = "ollama".into();
    config.ollama_host = "localhost".into();
    let (state, id) = build_test_state_with_provider(
        config,
        "synthetic input",
        Arc::new(MockCompletionProvider::new("ollama", "synthetic", 1)),
    )
    .await;
    let state = Arc::new(state);
    let rid = id.parse().unwrap();
    let snapshot = capture_start_snapshot(
        &state.db,
        &rid,
        ContentField::SoapNote,
        &[ContentField::Transcript],
        "ollama",
        "synthetic",
        "soap",
    )
    .unwrap();
    let identity = ContentIdentityRepo::snapshot(&state.db.conn().unwrap(), &rid).unwrap();
    let ctx = TrustedContext {
        webview_label: "main".into(),
    };
    let session = state.edit_coordinator.begin_session(&ctx).await.unwrap();
    state
        .edit_coordinator
        .ready_frontier(&ctx, session.session_id)
        .await
        .unwrap();
    let mut generations = HashMap::new();
    for f in identity.fields {
        generations.insert(f.field.as_str(), f.generation.to_string());
    }
    let (events_tx, events_rx) = mpsc::unbounded_channel();
    state
        .edit_coordinator
        .set_publication_transport(Arc::new(move |event, payload| {
            events_tx
                .send(json!({"event":event,"payload":payload}))
                .unwrap();
        }));
    let draft_id = if mode == "apply" {
        publish_or_create_draft(
            &state.db,
            &snapshot,
            "FULL GENERATED",
            "{}",
            vec![],
            vec![],
            false,
            &chrono::Utc::now().to_rfc3339(),
        );
        Some(
            GeneratedDraftsRepo::list_for_recording(&state.db.conn().unwrap(), &rid, false, None)
                .unwrap()[0]
                .draft_id,
        )
    } else {
        None
    };
    let held = state
        .edit_coordinator
        .acquire_producer_admission(rid, snapshot.incarnation, ContentField::SoapNote)
        .await;
    let (start_tx, start_rx) = oneshot::channel();
    let (proceed_tx, proceed_rx) = oneshot::channel();
    let (result_tx, result_rx) = oneshot::channel();
    let bridge = Bridge {
        context: json!({"mode": mode,"session":{"appEpoch":session.app_epoch,"sessionId":session.session_id},"identity":{"appEpoch":session.app_epoch,"sessionId":session.session_id,"recordingId":rid,"incarnation":snapshot.incarnation,"generations":generations}}),
        coordinator: state.edit_coordinator.clone(),
        events: Arc::new(Mutex::new(events_rx)),
        start: Arc::new(Mutex::new(Some(start_tx))),
        proceed: Arc::new(Mutex::new(Some(proceed_tx))),
        result: Arc::new(Mutex::new(Some(result_rx))),
    };
    let router = Router::new()
        .route("/context", get(context))
        .route("/event", get(event))
        .route("/start", post(start))
        .route("/continue", post(proceed))
        .route("/result", get(result))
        .route("/ack", post(ack))
        .with_state(bridge);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    // Explicit finite child allowlist; no provider/auth/process environment.
    let keys = [
        "PATH",
        "HOME",
        "TMPDIR",
        "LANG",
        "PYTHONDONTWRITEBYTECODE",
        "CARGO_INCREMENTAL",
        "CARGO_TARGET_DIR",
        "CARGO_HOME",
        "RUSTUP_HOME",
        "__CF_USER_TEXT_ENCODING",
        "CI",
    ];
    let mut env = HashMap::new();
    for key in keys {
        if let Ok(v) = std::env::var(key) {
            env.insert(key.to_string(), v);
        }
    }
    env.insert("STAGE17_BRIDGE_URL".into(), url);
    let cwd = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .to_path_buf();
    let artifacts = tempfile::tempdir().unwrap();
    let artifact_path = artifacts.keep();
    let child_env = env.clone();
    let child_cwd = cwd.clone();
    let child_path = artifact_path.clone();
    let frontend = tokio::task::spawn_blocking(move || {
        let probe = std::process::Command::new("/usr/bin/env")
            .env_clear()
            .envs(&child_env)
            .output()
            .unwrap();
        let actual: std::collections::HashSet<_> = String::from_utf8(probe.stdout)
            .unwrap()
            .lines()
            .map(|l| l.split('=').next().unwrap().to_string())
            .collect();
        assert_eq!(actual, child_env.keys().cloned().collect());
        let output = std::process::Command::new("npx")
            .args([
                "--no-install",
                "vitest",
                "run",
                "--config",
                "scripts/stage17/bridge.vitest.config.ts",
            ])
            .current_dir(child_cwd)
            .env_clear()
            .envs(child_env)
            .output()
            .unwrap();
        std::fs::write(child_path.join("frontend.stdout"), &output.stdout).unwrap();
        std::fs::write(child_path.join("frontend.stderr"), &output.stderr).unwrap();
        output.status.success()
    });
    tokio::time::timeout(std::time::Duration::from_secs(45), start_rx)
        .await
        .unwrap()
        .unwrap();
    let work_state = state.clone();
    let work_id = id.clone();
    let action = tokio::spawn(async move {
        if let Some(draft_id) = draft_id {
            let result = crate::commands::generated_drafts::apply_generated_draft_inner(
                None,
                &work_state,
                crate::commands::generated_drafts::ApplyDraftRequest {
                    draft_id: draft_id.to_string(),
                    expected_recording_id: work_id,
                    expected_incarnation: snapshot.incarnation.to_string(),
                    expected_field: "soap_note".into(),
                    expected_generation: "0".into(),
                    operation_id: Some(uuid::Uuid::new_v4().to_string()),
                },
            )
            .await
            .unwrap();
            serde_json::to_value(result).unwrap()
        } else {
            let reservation = work_state
                .edit_coordinator
                .reserve_retry_capacity()
                .unwrap();
            let outcome = super::helpers::run_producer_publish(
                &work_state,
                None,
                snapshot,
                "FULL GENERATED".into(),
                "{}".into(),
                vec![],
                vec![],
                reservation,
            )
            .await;
            match outcome {
                super::e2_publish::ProducerPublishOutcome::Applied { .. } => {
                    json!({"status":"applied"})
                }
                other => panic!("combined publish must apply while input was sealed: {other:?}"),
            }
        }
    });
    let accepted = tokio::time::timeout(std::time::Duration::from_secs(45), proceed_rx)
        .await
        .unwrap()
        .unwrap();
    drop(held);
    let outcome = tokio::time::timeout(std::time::Duration::from_secs(20), action)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        outcome["status"], "applied",
        "real production action must commit"
    );
    result_tx.send(outcome).unwrap();
    let frontend_ok = tokio::time::timeout(std::time::Duration::from_secs(45), frontend)
        .await
        .unwrap()
        .unwrap();
    server.abort();
    assert_eq!(
        accepted["targetAccepted"],
        false,
        "post-ACK local input must not overlap an applied commit ({mode}); RAW {}",
        artifact_path.display()
    );
    assert_eq!(
        accepted["inputAccepted"], false,
        "post-ACK effective input must remain fenced ({mode})"
    );
    assert!(
        frontend_ok,
        "combined frontend assertions failed ({mode}); RAW {}",
        artifact_path.display()
    );
    assert_eq!(
        medical_db::recordings::RecordingsRepo::get_by_id(&state.db.conn().unwrap(), &rid)
            .unwrap()
            .soap_note
            .as_deref(),
        Some("FULL GENERATED")
    );
}
