use super::*;
use axum::{
    Json, Router,
    extract::State,
    routing::{get, post},
};
use serde_json::{Value, json};
use tokio::sync::{Mutex, mpsc, oneshot};
#[derive(Clone)]
struct Bridge {
    context: Value,
    coordinator: Arc<edit_coordinator::EditCoordinator>,
    session: Uuid,
    events: Arc<Mutex<mpsc::UnboundedReceiver<Value>>>,
    start: Arc<Mutex<Option<oneshot::Sender<()>>>>,
    result: Arc<Mutex<Option<oneshot::Receiver<Value>>>>,
}
async fn context(State(b): State<Bridge>) -> Json<Value> {
    Json(b.context)
}
async fn ready(State(b): State<Bridge>) -> Json<Value> {
    b.coordinator
        .ready_frontier(
            &edit_coordinator::TrustedContext {
                webview_label: "main".into(),
            },
            b.session,
        )
        .await
        .unwrap();
    Json(json!(true))
}
async fn event(State(b): State<Bridge>) -> Json<Value> {
    Json(b.events.lock().await.recv().await.unwrap())
}
async fn start(State(b): State<Bridge>) -> Json<Value> {
    b.start.lock().await.take().unwrap().send(()).unwrap();
    Json(json!(true))
}
async fn result(State(b): State<Bridge>) -> Json<Value> {
    Json(b.result.lock().await.take().unwrap().await.unwrap())
}
async fn ack(State(b): State<Bridge>, Json(v): Json<Value>) -> Json<Value> {
    Json(json!(b.coordinator.resolve_rendezvous_ack(
        v["nonce"].as_str().unwrap().parse().unwrap(),
        edit_coordinator::RendezvousAck {
            session_id: v["sessionId"].as_str().unwrap().parse().unwrap(),
            clean: v["clean"].as_bool().unwrap(),
            has_unresolved_local_work: v["hasUnresolvedLocalWork"].as_bool().unwrap(),
        }
    )))
}
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a2993_3_real_unready_frontend_to_actual_publisher_retains_body() {
    let config = medical_core::types::settings::AppConfig {
        ai_provider: "ollama".into(),
        ollama_host: "localhost".into(),
        vocabulary_enabled: false,
        ..Default::default()
    };
    let (mut state, id) = commands::generation::test_helpers::build_test_state_with_provider(
        config.clone(),
        "synthetic input",
        Arc::new(
            commands::generation::test_helpers::MockCompletionProvider::new(
                "ollama",
                "FULL bridge synthetic generated body",
                1,
            ),
        ),
    )
    .await;
    let rid = id.parse().unwrap();
    let durable = tempfile::tempdir().unwrap();
    let db_path = durable.path().join("synthetic-encrypted.db");
    let recording = RecordingsRepo::get_by_id(&state.db.conn().unwrap(), &rid).unwrap();
    state.db = Arc::new(medical_db::Database::open(&db_path, Some([0xB3; 32])).unwrap());
    medical_db::settings::SettingsRepo::save_config(&state.db.conn().unwrap(), &config).unwrap();
    RecordingsRepo::insert(&state.db.conn().unwrap(), &recording).unwrap();
    state.edit_coordinator = Arc::new(edit_coordinator::EditCoordinator::new(state.db.clone()));
    RecordingsRepo::persist_producer_update(
        &state.db.conn().unwrap(),
        &rid,
        &ProducerPersist {
            soap_note: Some("existing clinician SOAP".into()),
            ..Default::default()
        },
    )
    .unwrap();
    let identity = ContentIdentityRepo::snapshot(&state.db.conn().unwrap(), &rid).unwrap();
    let ctx = edit_coordinator::TrustedContext {
        webview_label: "main".into(),
    };
    let session = state.edit_coordinator.begin_session(&ctx).await.unwrap();
    let generations: std::collections::HashMap<_, _> = identity
        .fields
        .iter()
        .map(|f| (f.field.as_str(), f.generation.to_string()))
        .collect();
    let (events_tx, events_rx) = mpsc::unbounded_channel();
    state
        .edit_coordinator
        .set_publication_transport(Arc::new(move |event, payload| {
            events_tx
                .send(json!({"event":event,"payload":payload}))
                .unwrap();
        }));
    let (start_tx, start_rx) = oneshot::channel();
    let (result_tx, result_rx) = oneshot::channel();
    let bridge = Bridge {
        context: json!({"session":{"appEpoch":session.app_epoch,"sessionId":session.session_id},"identity":{"appEpoch":session.app_epoch,"sessionId":session.session_id,"recordingId":rid,"incarnation":identity.incarnation,"generations":generations}}),
        coordinator: state.edit_coordinator.clone(),
        session: session.session_id,
        events: Arc::new(Mutex::new(events_rx)),
        start: Arc::new(Mutex::new(Some(start_tx))),
        result: Arc::new(Mutex::new(Some(result_rx))),
    };
    let router = Router::new()
        .route("/context", get(context))
        .route("/ready", post(ready))
        .route("/event", get(event))
        .route("/start", post(start))
        .route("/result", get(result))
        .route("/ack", post(ack))
        .with_state(bridge);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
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
    let mut env = std::collections::HashMap::new();
    for key in keys {
        if let Ok(v) = std::env::var(key) {
            env.insert(key.to_string(), v);
        }
    }
    env.insert("STAGE17_BRIDGE_URL".into(), url);
    let artifacts = tempfile::tempdir().unwrap().keep();
    println!("A2993-3 frontend RAW {}", artifacts.display());
    let child_path = artifacts.clone();
    let frontend = tokio::task::spawn_blocking(move || {
        let probe = std::process::Command::new("/usr/bin/env")
            .env_clear()
            .envs(&env)
            .output()
            .unwrap();
        let actual: std::collections::HashSet<String> = String::from_utf8(probe.stdout)
            .unwrap()
            .lines()
            .map(|l| l.split('=').next().unwrap().to_string())
            .collect();
        assert_eq!(actual, env.keys().cloned().collect());
        std::fs::write(
            child_path.join("e0-keynames.json"),
            serde_json::to_vec(&actual).unwrap(),
        )
        .unwrap();
        let output = std::process::Command::new("npx")
            .args([
                "--no-install",
                "vitest",
                "run",
                "--config",
                "scripts/stage17/a2993-bridge.vitest.config.ts",
            ])
            .current_dir(
                std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                    .parent()
                    .unwrap(),
            )
            .env_clear()
            .envs(&env)
            .output()
            .unwrap();
        std::fs::write(child_path.join("frontend.stdout"), &output.stdout).unwrap();
        std::fs::write(child_path.join("frontend.stderr"), &output.stderr).unwrap();
        std::fs::write(
            child_path.join("exit.json"),
            serde_json::to_vec(&output.status.code()).unwrap(),
        )
        .unwrap();
        output.status.success()
    });
    tokio::time::timeout(std::time::Duration::from_secs(40), start_rx)
        .await
        .unwrap()
        .unwrap();
    let before = database_rows(&state.db.conn().unwrap());
    let started = std::time::Instant::now();
    let outcome = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        commands::generation::soap::generate_soap_inner(&state, None, &id, None, None, None),
    )
    .await
    .unwrap()
    .unwrap();
    let elapsed = started.elapsed().as_millis();
    assert_eq!(outcome.outcome, "draft_retained");
    let conn = state.db.conn().unwrap();
    let drafts = GeneratedDraftsRepo::list_for_recording(&conn, &rid, false, None).unwrap();
    assert_eq!(drafts.len(), 1);
    assert_eq!(drafts[0].body, "FULL bridge synthetic generated body");
    assert_eq!(
        drafts[0].conflict_reason.as_str(),
        "frontier_dirty_or_uncertain"
    );
    let rec = RecordingsRepo::get_by_id(&conn, &rid).unwrap();
    assert_eq!(rec.soap_note.as_deref(), Some("existing clinician SOAP"));
    assert_eq!(
        ContentIdentityRepo::snapshot(&conn, &rid).unwrap(),
        identity
    );
    let after = database_rows(&conn);
    for (table, rows) in &before {
        if table != "recording_generated_drafts" {
            assert_eq!(
                &after.iter().find(|(t, _)| t == table).unwrap().1,
                rows,
                "{table}: not overwritten"
            );
        }
    }
    let unpersisted = state.edit_coordinator.has_retry_drafts();
    result_tx.send(json!({"outcome":outcome.outcome,"body":drafts[0].body,"reason":drafts[0].conflict_reason.as_str(),"clinician":rec.soap_note,"unpersisted":unpersisted,"elapsedMs":elapsed})).unwrap();
    drop(conn);
    let reopened = rusqlite::Connection::open(&db_path).unwrap();
    medical_db::encryption::apply_pragma_key(&reopened, &[0xB3; 32]).unwrap();
    let durable_drafts =
        GeneratedDraftsRepo::list_for_recording(&reopened, &rid, false, None).unwrap();
    assert_eq!(durable_drafts.len(), 1);
    assert_eq!(
        durable_drafts[0].body,
        "FULL bridge synthetic generated body"
    );
    assert!(
        tokio::time::timeout(std::time::Duration::from_secs(40), frontend)
            .await
            .unwrap()
            .unwrap(),
        "frontend failure: {}",
        artifacts.display()
    );
    server.abort();
    println!("A2993-3: bounded silent participant retained full DB body after {elapsed}ms");
}
