use std::sync::Arc;
use std::time::Duration;

use axum::{Router, routing::post};
use medical_sharing::auth_proxy::{
    ProxyConfig, bind_proxy_listener, spawn_auth_proxy, spawn_auth_proxy_on_listener,
};
use medical_sharing::token_store::TokenStore;
use tempfile::TempDir;
use tokio::net::TcpListener;

async fn fake_backend(listener: TcpListener) {
    let app = Router::new().route(
        "/api/chat",
        post(|body: String| async move { format!("echo:{body}") }),
    );
    axum::serve(listener, app).await.unwrap();
}

/// Stand up the fake backend and the auth proxy in front of it, both on
/// continuously-owned listeners, and return the proxy port.
///
/// The backend binds its loopback listener once and hands it to its serve
/// task; the proxy uses the production readiness-gate seam
/// (`bind_proxy_listener(0)` + `spawn_auth_proxy_on_listener`) so its
/// wildcard port is owned from kernel assignment until serve. No ephemeral
/// port is ever released and re-bound, so a parallel test cannot steal it
/// (the old drop-then-rebind `next_free_port` fixture intermittently died
/// with EADDRINUSE under default-parallel package runs).
async fn spawn_proxy_over_fake_backend(store: Arc<TokenStore>) -> u16 {
    spawn_proxy_with_synthetic_models(store, None).await
}

/// As [`spawn_proxy_over_fake_backend`], but with a synthetic `/v1/models`
/// listing installed on the proxy (the whisper-proxy configuration).
async fn spawn_proxy_with_synthetic_models(
    store: Arc<TokenStore>,
    synthetic_models: Option<Vec<String>>,
) -> u16 {
    spawn_proxy_with_engine(store, synthetic_models, "whisper").await
}

async fn spawn_proxy_with_engine(
    store: Arc<TokenStore>,
    synthetic_models: Option<Vec<String>>,
    engine: &str,
) -> u16 {
    let backend_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let backend_port = backend_listener.local_addr().unwrap().port();
    tokio::spawn(fake_backend(backend_listener));

    let proxy_listener = bind_proxy_listener(0).await.unwrap();
    let proxy_port = proxy_listener.local_addr().unwrap().port();
    let cfg = ProxyConfig {
        listen_port: proxy_port,
        backend_url: format!("http://127.0.0.1:{backend_port}"),
        path_prefix: "/api".to_string(),
        inject_api_key: None,
        stt_engine: Some(engine.into()),
        synthetic_models,
    };
    spawn_auth_proxy_on_listener(proxy_listener, cfg, store)
        .await
        .unwrap();
    // Warmup: let the spawned serve tasks start accepting connections.
    tokio::time::sleep(Duration::from_millis(150)).await;
    proxy_port
}

#[tokio::test]
async fn missing_bearer_returns_401_with_reason_header() {
    let tmp = TempDir::new().unwrap();
    let store = Arc::new(TokenStore::open(tmp.path().join("t.db"), &[3u8; 32]).unwrap());

    let proxy_port = spawn_proxy_over_fake_backend(store.clone()).await;

    let resp = reqwest::Client::new()
        .post(format!("http://127.0.0.1:{proxy_port}/api/chat"))
        .body("hello")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 401);
    assert_eq!(
        resp.headers()
            .get("x-auth-reason")
            .and_then(|v| v.to_str().ok()),
        Some("missing-bearer"),
        "401 from missing Authorization should be tagged"
    );
}

#[tokio::test]
async fn valid_bearer_forwards_body() {
    let tmp = TempDir::new().unwrap();
    let store = Arc::new(TokenStore::open(tmp.path().join("t.db"), &[4u8; 32]).unwrap());
    let issued = store.issue("test-laptop").unwrap();

    let proxy_port = spawn_proxy_over_fake_backend(store.clone()).await;

    let resp = reqwest::Client::new()
        .post(format!("http://127.0.0.1:{proxy_port}/api/chat"))
        .bearer_auth(&issued.token)
        .body("ping")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    assert_eq!(resp.text().await.unwrap(), "echo:ping");
}

#[tokio::test]
async fn unknown_or_revoked_bearer_returns_401_with_reason_header() {
    let tmp = TempDir::new().unwrap();
    let store = Arc::new(TokenStore::open(tmp.path().join("t.db"), &[5u8; 32]).unwrap());
    let issued = store.issue("evil").unwrap();
    store.revoke(issued.id).unwrap();

    let proxy_port = spawn_proxy_over_fake_backend(store.clone()).await;

    let resp = reqwest::Client::new()
        .post(format!("http://127.0.0.1:{proxy_port}/api/chat"))
        .bearer_auth(&issued.token)
        .body("ping")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 401);
    assert_eq!(
        resp.headers()
            .get("x-auth-reason")
            .and_then(|v| v.to_str().ok()),
        Some("unknown-token"),
        "401 from revoked/unknown token should be tagged"
    );
}

/// The bind-by-number entry point `spawn_auth_proxy` (used by the
/// orchestrator watcher) must surface a busy wildcard port as a typed
/// `Err` rather than panicking. Deterministic by construction: this test
/// itself squats the port, so there is no allocation window at all — and
/// it keeps direct coverage of `spawn_auth_proxy`'s bind error path now
/// that the happy-path fixtures hand the proxy a pre-bound listener.
#[tokio::test]
async fn spawn_auth_proxy_busy_port_is_a_typed_error_not_a_panic() {
    let tmp = TempDir::new().unwrap();
    let store = Arc::new(TokenStore::open(tmp.path().join("t.db"), &[6u8; 32]).unwrap());

    // Hold the wildcard port exactly the way a parallel test's squatter
    // would — the same shape that used to collide with the old fixture.
    let squatter = TcpListener::bind(("0.0.0.0", 0)).await.unwrap();
    let busy_port = squatter.local_addr().unwrap().port();

    let cfg = ProxyConfig {
        listen_port: busy_port,
        backend_url: "http://127.0.0.1:1".to_string(),
        path_prefix: "/".to_string(),
        inject_api_key: None,
        synthetic_models: None,
        stt_engine: None,
    };
    let err = spawn_auth_proxy(cfg, store)
        .await
        .expect_err("busy port must be an Err, not a spawned proxy");
    let msg = err.to_string();
    assert!(msg.contains("bind"), "error must name the bind: {msg}");
    assert!(
        msg.contains(&busy_port.to_string()),
        "error must name the port: {msg}"
    );
}

/// whisper-server implements no `GET /v1/models`, so the strict client-side
/// Test Connection used to report `HTTP 404 Not Found: File Not Found
/// (/v1/models)` against a healthy whisper backend. With a synthetic listing
/// configured the proxy answers the discovery route itself.
#[tokio::test]
async fn synthetic_models_replace_backend_404_on_v1_models() {
    let tmp = TempDir::new().unwrap();
    let store = Arc::new(TokenStore::open(tmp.path().join("t.db"), &[7u8; 32]).unwrap());
    let issued = store.issue("paired-client").unwrap();

    let proxy_port =
        spawn_proxy_with_synthetic_models(store.clone(), Some(vec!["large-v3-turbo".to_string()]))
            .await;

    let resp = reqwest::Client::new()
        .get(format!("http://127.0.0.1:{proxy_port}/v1/models"))
        .bearer_auth(&issued.token)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = resp.json().await.unwrap();
    let data = body["data"].as_array().expect("data array");
    assert_eq!(data.len(), 1);
    assert_eq!(data[0]["id"], "large-v3-turbo");
    assert_eq!(data[0]["owned_by"], "whisper.cpp");
}

/// The synthetic route is additive: without it the backend's 404 still
/// passes through untouched (Ollama / LM Studio / oMLX proxies).
#[tokio::test]
async fn without_synthetic_models_backend_404_passes_through() {
    let tmp = TempDir::new().unwrap();
    let store = Arc::new(TokenStore::open(tmp.path().join("t.db"), &[8u8; 32]).unwrap());
    let issued = store.issue("paired-client").unwrap();

    let proxy_port = spawn_proxy_over_fake_backend(store.clone()).await;

    let resp = reqwest::Client::new()
        .get(format!("http://127.0.0.1:{proxy_port}/v1/models"))
        .bearer_auth(&issued.token)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 404);
}

/// Auth still gates the synthetic route — a paired client with no bearer must
/// see 401, not a model listing.
#[tokio::test]
async fn synthetic_models_still_require_a_bearer() {
    let tmp = TempDir::new().unwrap();
    let store = Arc::new(TokenStore::open(tmp.path().join("t.db"), &[9u8; 32]).unwrap());

    let proxy_port =
        spawn_proxy_with_synthetic_models(store.clone(), Some(vec!["base.en".to_string()])).await;

    let resp = reqwest::Client::new()
        .get(format!("http://127.0.0.1:{proxy_port}/v1/models"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 401);
}

/// The synthetic listing must not mask a dead backend: with the upstream
/// down the proxy has no 404 to substitute, so the failure stays a 502.
#[tokio::test]
async fn synthetic_models_do_not_mask_a_dead_upstream() {
    let tmp = TempDir::new().unwrap();
    let store = Arc::new(TokenStore::open(tmp.path().join("t.db"), &[10u8; 32]).unwrap());
    let issued = store.issue("paired-client").unwrap();

    // Allocate a loopback port, then drop the listener so connects are
    // refused.
    let dead_port = {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        l.local_addr().unwrap().port()
    };

    let proxy_listener = bind_proxy_listener(0).await.unwrap();
    let proxy_port = proxy_listener.local_addr().unwrap().port();
    let cfg = ProxyConfig {
        listen_port: proxy_port,
        backend_url: format!("http://127.0.0.1:{dead_port}"),
        path_prefix: "/".to_string(),
        inject_api_key: None,
        stt_engine: Some("whisper".into()),
        synthetic_models: Some(vec!["large-v3-turbo".to_string()]),
    };
    spawn_auth_proxy_on_listener(proxy_listener, cfg, store.clone())
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(150)).await;

    let resp = reqwest::Client::new()
        .get(format!("http://127.0.0.1:{proxy_port}/v1/models"))
        .bearer_auth(&issued.token)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 502, "dead upstream must still be a 502");
}

#[tokio::test]
async fn cohere_identity_survives_synthetic_and_forwarded_responses() {
    let tmp = TempDir::new().unwrap();
    let store = Arc::new(TokenStore::open(tmp.path().join("t.db"), &[7u8; 32]).unwrap());
    let token = store.issue("synthetic").unwrap();
    let port = spawn_proxy_with_engine(
        store,
        Some(vec!["cohere-transcribe-2.0-nano".into()]),
        "cohere",
    )
    .await;
    let client = reqwest::Client::new();
    for path in ["/v1/models", "/health"] {
        let response = client
            .get(format!("http://127.0.0.1:{port}{path}"))
            .bearer_auth(&token.token)
            .send()
            .await
            .unwrap();
        assert_eq!(response.headers()["x-ferriscribe-stt-engine"], "cohere");
        if path == "/v1/models" {
            let body: serde_json::Value = response.json().await.unwrap();
            assert_eq!(body["data"][0]["id"], "cohere-transcribe-2.0-nano");
            assert_eq!(body["data"][0]["owned_by"], "cohere");
        }
    }
}
