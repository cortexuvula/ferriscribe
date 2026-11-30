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
use std::{
    collections::HashMap,
    path::Path,
    process::{ExitStatus, Stdio},
    sync::Arc,
    time::Duration,
};
use tokio::{
    process::Child,
    sync::{Mutex, mpsc, oneshot},
};

// Cold Vite/Svelte transforms compete with parallel Rust tests and coverage on
// hosted Linux runners. Allow two minutes per bridge phase, never an unbounded
// wait; an exited child is reported immediately rather than waiting this out.
const FRONTEND_TIMEOUT: Duration = Duration::from_secs(120);

fn frontend_diagnostics(artifacts: &Path, status: std::io::Result<Option<ExitStatus>>) -> String {
    let stderr = std::fs::read_to_string(artifacts.join("frontend.stderr"))
        .unwrap_or_else(|error| format!("<cannot read stderr: {error}>"));
    let status = match status {
        Ok(Some(status)) => status.to_string(),
        Ok(None) => "not started or still running".into(),
        Err(error) => format!("unavailable: {error}"),
    };
    format!(
        "vitest exit status: {status}; stderr:\n{stderr}\nRAW {}",
        artifacts.display()
    )
}

async fn await_bridge_phase<T, E: std::fmt::Debug>(
    phase: &str,
    signal: impl std::future::Future<Output = Result<T, E>>,
    child: &mut Child,
    artifacts: &Path,
    timeout: Duration,
) -> T {
    let failure = tokio::select! {
        // If the last signal and child exit become ready together, consume the
        // signal first. The final wait still requires a successful child exit.
        biased;
        result = signal => match result {
            Ok(value) => return value,
            Err(error) => format!("bridge {phase} failed: {error:?}"),
        },
        status = child.wait() => panic!(
            "vitest exited before bridge {phase}; {}",
            frontend_diagnostics(artifacts, status.map(Some))
        ),
        _ = tokio::time::sleep(timeout) => {
            format!("bridge {phase} timed out after {timeout:?}")
        },
    };
    // Reap on failure, then report the final status and already-flushed stderr.
    // File-backed output also preserves diagnostics while a child is hung.
    let cleanup = child.kill().await;
    panic!(
        "{failure}; child cleanup: {cleanup:?}; {}",
        frontend_diagnostics(artifacts, child.try_wait())
    );
}

#[tokio::test]
async fn child_failure_reports_status_and_stderr() {
    for (script, phase, timeout) in [
        (
            "printf 'synthetic early failure' >&2; exit 17",
            "early exit",
            FRONTEND_TIMEOUT,
        ),
        (
            "printf 'synthetic hung child' >&2; exec sleep 30",
            "timeout",
            Duration::from_millis(10),
        ),
    ] {
        let artifacts = tempfile::tempdir().unwrap();
        let path = artifacts.path().to_path_buf();
        let mut child = tokio::process::Command::new("/bin/sh")
            .args(["-c", script])
            .stderr(Stdio::from(
                std::fs::File::create(path.join("frontend.stderr")).unwrap(),
            ))
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        // Synchronize on actual output, not a timing guess about shell startup.
        tokio::time::timeout(Duration::from_secs(5), async {
            while std::fs::read_to_string(path.join("frontend.stderr"))
                .unwrap()
                .is_empty()
            {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        let failure = tokio::spawn(async move {
            await_bridge_phase(
                phase,
                std::future::pending::<Result<(), std::io::Error>>(),
                &mut child,
                &path,
                timeout,
            )
            .await;
        })
        .await
        .unwrap_err()
        .into_panic();
        let message = failure
            .downcast_ref::<String>()
            .expect("string diagnostic panic");
        assert!(message.contains("vitest exit status:"), "{message}");
        assert!(
            !message.contains("not started or still running"),
            "{message}"
        );
        assert!(message.contains("stderr:\nsynthetic"), "{message}");
        if phase == "early exit" {
            assert!(
                message.contains("exited before bridge early exit"),
                "{message}"
            );
            assert!(message.contains("exit status: 17"), "{message}");
        } else {
            assert!(message.contains("timed out after 10ms"), "{message}");
            assert!(message.contains("child cleanup: Ok(())"), "{message}");
        }
    }
}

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
    let probe = std::process::Command::new("/usr/bin/env")
        .env_clear()
        .envs(&env)
        .output()
        .expect("run frontend environment allowlist probe");
    assert!(
        probe.status.success(),
        "frontend env probe exited {}; stderr: {}",
        probe.status,
        String::from_utf8_lossy(&probe.stderr)
    );
    let actual: std::collections::HashSet<_> = String::from_utf8(probe.stdout)
        .unwrap()
        .lines()
        .map(|l| l.split('=').next().unwrap().to_string())
        .collect();
    let expected = env.keys().cloned().collect();
    assert_eq!(
        actual, expected,
        "frontend environment keys differ: actual={actual:?}, expected={expected:?}"
    );
    let mut frontend = tokio::process::Command::new(cwd.join("node_modules/.bin/vitest"))
        .args(["run", "--config", "scripts/stage17/bridge.vitest.config.ts"])
        .current_dir(&cwd)
        .env_clear()
        .envs(env)
        .stdout(Stdio::from(
            std::fs::File::create(artifact_path.join("frontend.stdout")).unwrap(),
        ))
        .stderr(Stdio::from(
            std::fs::File::create(artifact_path.join("frontend.stderr")).unwrap(),
        ))
        .kill_on_drop(true)
        .spawn()
        .unwrap_or_else(|error| {
            panic!(
                "cannot spawn node_modules/.bin/vitest (run npm ci): {error}; {}",
                frontend_diagnostics(&artifact_path, Ok(None))
            )
        });
    await_bridge_phase(
        "start",
        start_rx,
        &mut frontend,
        &artifact_path,
        FRONTEND_TIMEOUT,
    )
    .await;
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
    let accepted = await_bridge_phase(
        "continue",
        proceed_rx,
        &mut frontend,
        &artifact_path,
        FRONTEND_TIMEOUT,
    )
    .await;
    drop(held);
    let outcome = await_bridge_phase(
        "Rust action",
        action,
        &mut frontend,
        &artifact_path,
        FRONTEND_TIMEOUT,
    )
    .await;
    assert_eq!(
        outcome["status"], "applied",
        "real production action must commit"
    );
    result_tx.send(outcome).unwrap();
    let frontend_status = match tokio::time::timeout(FRONTEND_TIMEOUT, frontend.wait()).await {
        Ok(status) => status.unwrap_or_else(|error| {
            panic!(
                "cannot wait for vitest: {error}; {}",
                frontend_diagnostics(&artifact_path, frontend.try_wait())
            )
        }),
        Err(_) => {
            let cleanup = frontend.kill().await;
            panic!(
                "vitest exit timed out after {FRONTEND_TIMEOUT:?}; child cleanup: {cleanup:?}; {}",
                frontend_diagnostics(&artifact_path, frontend.try_wait())
            );
        }
    };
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
        frontend_status.success(),
        "combined frontend assertions failed ({mode}); {}",
        frontend_diagnostics(&artifact_path, Ok(Some(frontend_status)))
    );
    assert_eq!(
        medical_db::recordings::RecordingsRepo::get_by_id(&state.db.conn().unwrap(), &rid)
            .unwrap()
            .soap_note
            .as_deref(),
        Some("FULL GENERATED")
    );
}
