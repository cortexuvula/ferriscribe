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
