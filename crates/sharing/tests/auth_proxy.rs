use std::sync::Arc;
use std::time::Duration;

use axum::{Router, routing::post};
use futures_util::StreamExt as _;
use medical_core::types::settings::LocalSttEngine;
use medical_sharing::auth_proxy::{
    InFlight, ProxyConfig, SttCapabilities, SttEngineCapability, SttRoute, SttRouteError,
    SttRouter, bind_proxy_listener, spawn_auth_proxy, spawn_auth_proxy_on_listener,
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
        stt_router: None,
        max_concurrent: None,
        max_queue_depth: None,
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
        stt_router: None,
        max_concurrent: None,
        max_queue_depth: None,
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
        stt_router: None,
        max_concurrent: None,
        max_queue_depth: None,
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

// ── Dual-engine STT routing ───────────────────────────────────────────────────

/// Stand-in for the orchestrator's engine router: the decisions without the
/// engine processes, so the proxy's auth / routing / header contract runs
/// over real TCP deterministically.
#[derive(Debug)]
struct FakeRouter {
    primary: String,
    secondary: Option<String>,
    failure: Option<SttRouteError>,
    capabilities: SttCapabilities,
    in_flight: std::sync::Mutex<Option<InFlight>>,
    /// Engine asked for on each routed transcription, in arrival order.
    requested: std::sync::Mutex<Vec<Option<LocalSttEngine>>>,
}

fn capability(id: &str, available: bool, active: bool, running: bool) -> SttEngineCapability {
    let cohere = id == "cohere";
    SttEngineCapability {
        id: id.into(),
        label: if cohere {
            "Cohere Transcribe 2.0"
        } else {
            "Whisper"
        }
        .into(),
        model: if cohere {
            "cohere-transcribe-2.0"
        } else {
            "large-v3-turbo"
        }
        .into(),
        available,
        active,
        running,
    }
}

#[async_trait::async_trait]
impl SttRouter for FakeRouter {
    async fn route(&self, requested: Option<LocalSttEngine>) -> Result<SttRoute, SttRouteError> {
        self.requested.lock().unwrap().push(requested);
        if let Some(failure) = self.failure {
            return Err(failure);
        }
        let to_secondary = requested == Some(LocalSttEngine::Cohere);
        Ok(SttRoute {
            engine: if to_secondary { "cohere" } else { "whisper" },
            backend_url: if to_secondary {
                self.secondary.clone().expect("secondary backend")
            } else {
                self.primary.clone()
            },
            in_flight: self.in_flight.lock().unwrap().take(),
        })
    }

    fn capabilities(&self) -> SttCapabilities {
        self.capabilities.clone()
    }

    fn model_listing(&self) -> Vec<(String, String)> {
        self.capabilities
            .engines
            .iter()
            .filter(|engine| engine.available)
            .map(|engine| {
                (
                    engine.model.clone(),
                    if engine.id == "cohere" {
                        "cohere"
                    } else {
                        "whisper.cpp"
                    }
                    .to_string(),
                )
            })
            .collect()
    }
}

/// A loopback engine stand-in answering every request with `<tag>:<body>`.
async fn spawn_tagged_backend(tag: &'static str) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let app =
            Router::new().fallback(move |body: String| async move { format!("{tag}:{body}") });
        axum::serve(listener, app).await.unwrap();
    });
    format!("http://127.0.0.1:{port}")
}

struct DualHost {
    /// The token store's directory — keeps the SQLCipher file alive.
    _tmp: TempDir,
    proxy: u16,
    token: String,
    router: Arc<FakeRouter>,
}

/// A whisper-primary proxy whose router reports `capabilities`, in front of
/// two tagged backends (the second exists only when a secondary is configured).
async fn dual_host(capabilities: SttCapabilities, with_secondary: bool) -> DualHost {
    dual_host_failing(capabilities, with_secondary, None).await
}

/// As [`dual_host`], but the router answers every secondary request with
/// `failure` — an uninstalled engine, or one that will not start.
async fn dual_host_failing(
    capabilities: SttCapabilities,
    with_secondary: bool,
    failure: Option<SttRouteError>,
) -> DualHost {
    let tmp = TempDir::new().unwrap();
    let store = Arc::new(TokenStore::open(tmp.path().join("t.db"), &[11u8; 32]).unwrap());
    let token = store.issue("paired-client").unwrap().token;
    let primary = spawn_tagged_backend("primary").await;
    let secondary = if with_secondary {
        Some(spawn_tagged_backend("secondary").await)
    } else {
        None
    };
    let router = Arc::new(FakeRouter {
        primary,
        secondary,
        failure,
        capabilities,
        in_flight: std::sync::Mutex::new(None),
        requested: std::sync::Mutex::new(Vec::new()),
    });
    let proxy_listener = bind_proxy_listener(0).await.unwrap();
    let proxy = proxy_listener.local_addr().unwrap().port();
    let cfg = ProxyConfig {
        listen_port: proxy,
        backend_url: router.primary.clone(),
        path_prefix: "/".to_string(),
        inject_api_key: None,
        stt_engine: Some("whisper".into()),
        synthetic_models: Some(vec!["large-v3-turbo".to_string()]),
        stt_router: Some(router.clone()),
        max_concurrent: None,
        max_queue_depth: None,
    };
    spawn_auth_proxy_on_listener(proxy_listener, cfg, store)
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(150)).await;
    DualHost {
        _tmp: tmp,
        proxy,
        token,
        router,
    }
}

fn dual_capabilities() -> SttCapabilities {
    SttCapabilities {
        active_engine: "whisper".into(),
        engines: vec![
            capability("whisper", true, true, true),
            capability("cohere", true, false, false),
        ],
    }
}

/// SC-2: the capability endpoint is served ONLY through the :8081 bearer
/// gate. A missing bearer is a 401, a guessed one drains the shared 30/min
/// failed-auth budget into 429s, and a valid bearer is never throttled.
#[tokio::test]
async fn capabilities_need_a_valid_bearer_and_drain_the_failed_auth_budget() {
    let host = dual_host(dual_capabilities(), true).await;
    let client = reqwest::Client::new();
    let url = format!("http://127.0.0.1:{}/v1/stt/capabilities", host.proxy);

    let resp = client.get(&url).send().await.unwrap();
    assert_eq!(resp.status(), 401);
    assert_eq!(
        resp.headers()
            .get("x-auth-reason")
            .and_then(|v| v.to_str().ok()),
        Some("missing-bearer")
    );
    assert!(
        !resp.text().await.unwrap().contains("engines"),
        "an unauthenticated caller must not learn which engines exist"
    );

    let mut saw_401 = false;
    let mut saw_429 = false;
    for _ in 0..35 {
        let resp = client
            .get(&url)
            .bearer_auth("guessed-token")
            .send()
            .await
            .unwrap();
        let reason = resp
            .headers()
            .get("x-auth-reason")
            .and_then(|v| v.to_str().ok());
        match resp.status().as_u16() {
            401 => {
                assert_eq!(reason, Some("unknown-token"));
                saw_401 = true;
            }
            429 => {
                assert_eq!(reason, Some("rate-limited"));
                saw_429 = true;
            }
            other => panic!("unexpected status {other}"),
        }
    }
    assert!(
        saw_401 && saw_429,
        "guesses get 401s, then 429s past the budget"
    );

    let resp = client
        .get(&url)
        .bearer_auth(&host.token)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200, "a valid bearer is never throttled");
}

/// SC-2: the exact capability document for each host shape.
#[tokio::test]
async fn capabilities_json_matches_whisper_only_cohere_only_and_dual_hosts() {
    let whisper_only = SttCapabilities {
        active_engine: "whisper".into(),
        engines: vec![
            capability("whisper", true, true, true),
            capability("cohere", false, false, false),
        ],
    };
    let cohere_only = SttCapabilities {
        active_engine: "cohere".into(),
        engines: vec![
            capability("whisper", false, false, false),
            capability("cohere", true, true, true),
        ],
    };
    for caps in [whisper_only, cohere_only, dual_capabilities()] {
        let expected = serde_json::to_value(&caps).unwrap();
        let host = dual_host(caps, false).await;
        let resp = reqwest::Client::new()
            .get(format!(
                "http://127.0.0.1:{}/v1/stt/capabilities",
                host.proxy
            ))
            .bearer_auth(&host.token)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        let body: serde_json::Value = resp.json().await.unwrap();
        assert_eq!(body, expected);
    }
}

/// SC-3 / SC-8: the engine header picks the backend, the response header
/// names the engine that ACTUALLY served, and a headerless v0.88.x request
/// lands on the host's primary engine exactly as before.
#[tokio::test]
async fn engine_header_routes_transcriptions_and_names_the_serving_engine() {
    let host = dual_host(dual_capabilities(), true).await;
    let client = reqwest::Client::new();
    let url = format!("http://127.0.0.1:{}/v1/audio/transcriptions", host.proxy);
    let post = |engine: Option<&'static str>| {
        let client = client.clone();
        let url = url.clone();
        let token = host.token.clone();
        async move {
            let mut req = client.post(&url).bearer_auth(&token).body("audio");
            if let Some(engine) = engine {
                req = req.header("x-ferriscribe-stt-engine", engine);
            }
            let resp = req.send().await.unwrap();
            (
                resp.headers()["x-ferriscribe-stt-engine"]
                    .to_str()
                    .unwrap()
                    .to_string(),
                resp.text().await.unwrap(),
            )
        }
    };

    // Headerless: the pre-dual-engine wire shape → primary, no questions.
    assert_eq!(post(None).await, ("whisper".into(), "primary:audio".into()));
    assert_eq!(
        post(Some("whisper")).await,
        ("whisper".into(), "primary:audio".into())
    );
    assert_eq!(
        post(Some("cohere")).await,
        ("cohere".into(), "secondary:audio".into())
    );
    assert_eq!(
        *host.router.requested.lock().unwrap(),
        vec![
            None,
            Some(LocalSttEngine::Whisper),
            Some(LocalSttEngine::Cohere)
        ],
        "the router sees a parsed closed enum, never a raw string"
    );
}

/// R3: the engine header is a closed enum. Anything else is a 400 that never
/// reaches the router or an engine — no string is passed through to a spawn.
#[tokio::test]
async fn engine_header_is_a_strict_closed_enum() {
    let host = dual_host(dual_capabilities(), true).await;
    let client = reqwest::Client::new();
    let url = format!("http://127.0.0.1:{}/v1/audio/transcriptions", host.proxy);
    for bad in ["tensorrt", "WHISPER", "whisper;", "../../bin/sh", ""] {
        let resp = client
            .post(&url)
            .bearer_auth(&host.token)
            .header("x-ferriscribe-stt-engine", bad)
            .body("audio")
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 400, "{bad:?} must be rejected");
        assert_eq!(
            resp.headers()
                .get("x-proxy-reason")
                .and_then(|v| v.to_str().ok()),
            Some("invalid-engine")
        );
    }
    // A duplicated header is ambiguous, so it is not a selection either.
    let resp = client
        .post(&url)
        .bearer_auth(&host.token)
        .header("x-ferriscribe-stt-engine", "whisper")
        .header("x-ferriscribe-stt-engine", "cohere")
        .body("audio")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 400);
    assert!(
        host.router.requested.lock().unwrap().is_empty(),
        "rejected headers must never be routed"
    );
}

/// Asking for an engine the host does not have is the client's mistake to
/// fix (400); an installed engine that fails to start is the office's
/// (502 + the existing backend-unreachable contract).
#[tokio::test]
async fn unavailable_engine_is_a_400_and_a_failed_start_is_a_502() {
    for (failure, status, reason) in [
        (SttRouteError::Unavailable, 400, "engine-unavailable"),
        (SttRouteError::StartFailed, 502, "backend-unreachable"),
    ] {
        let host = dual_host_failing(dual_capabilities(), true, Some(failure)).await;
        let resp = reqwest::Client::new()
            .post(format!(
                "http://127.0.0.1:{}/v1/audio/transcriptions",
                host.proxy
            ))
            .bearer_auth(&host.token)
            .header("x-ferriscribe-stt-engine", "cohere")
            .body("audio")
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), status);
        assert_eq!(
            resp.headers()
                .get("x-proxy-reason")
                .and_then(|v| v.to_str().ok()),
            Some(reason)
        );
    }
}

/// SC-2: the discovery listing names every INSTALLED engine, so a legacy
/// client reading only `/v1/models` still sees both.
#[tokio::test]
async fn models_listing_is_enriched_with_the_installed_engines() {
    let host = dual_host(dual_capabilities(), true).await;
    let resp = reqwest::Client::new()
        .get(format!("http://127.0.0.1:{}/v1/models", host.proxy))
        .bearer_auth(&host.token)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    assert_eq!(
        resp.headers()["x-ferriscribe-stt-engine"],
        "whisper",
        "the listing still names the host's ACTIVE engine"
    );
    let body: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(
        body,
        serde_json::json!({ "object": "list", "data": [
            { "id": "large-v3-turbo", "object": "model", "owned_by": "whisper.cpp" },
            { "id": "cohere-transcribe-2.0", "object": "model", "owned_by": "cohere" },
        ]})
    );
}

/// A loopback engine stand-in that answers every request with a body held
/// open until `gate` fires — a transcription that is still streaming.
async fn spawn_gated_backend(gate: Arc<tokio::sync::Notify>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let app = Router::new().fallback(move || {
            let gate = gate.clone();
            async move {
                let first = futures_util::stream::once(async {
                    Ok::<_, std::io::Error>(axum::body::Bytes::from_static(b"first"))
                });
                let last = futures_util::stream::once(async move {
                    gate.notified().await;
                    Ok::<_, std::io::Error>(axum::body::Bytes::from_static(b"last"))
                });
                axum::response::Response::builder()
                    .body(axum::body::Body::from_stream(first.chain(last)))
                    .unwrap()
            }
        });
        axum::serve(listener, app).await.unwrap();
    });
    format!("http://127.0.0.1:{port}")
}

/// The in-flight slot lives exactly as long as the response: idle eviction
/// can count a request that is still streaming, and never one that is done.
#[tokio::test]
async fn in_flight_slot_is_held_while_streaming_and_released_when_done() {
    let tmp = TempDir::new().unwrap();
    let store = Arc::new(TokenStore::open(tmp.path().join("t.db"), &[12u8; 32]).unwrap());
    let token = store.issue("paired-client").unwrap().token;
    let gate = Arc::new(tokio::sync::Notify::new());
    let released = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let release = released.clone();
    let router = Arc::new(FakeRouter {
        primary: spawn_gated_backend(gate.clone()).await,
        secondary: None,
        failure: None,
        capabilities: dual_capabilities(),
        in_flight: std::sync::Mutex::new(Some(InFlight::new(move || {
            release.store(true, std::sync::atomic::Ordering::SeqCst);
        }))),
        requested: std::sync::Mutex::new(Vec::new()),
    });
    let listener = bind_proxy_listener(0).await.unwrap();
    let port = listener.local_addr().unwrap().port();
    spawn_auth_proxy_on_listener(
        listener,
        ProxyConfig {
            listen_port: port,
            backend_url: router.primary.clone(),
            path_prefix: "/".to_string(),
            inject_api_key: None,
            stt_engine: Some("whisper".into()),
            synthetic_models: None,
            stt_router: Some(router),
            max_concurrent: None,
            max_queue_depth: None,
        },
        store,
    )
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(150)).await;

    let resp = reqwest::Client::new()
        .post(format!("http://127.0.0.1:{port}/v1/audio/transcriptions"))
        .bearer_auth(&token)
        .body("audio")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let held = || !released.load(std::sync::atomic::Ordering::SeqCst);
    assert!(
        held(),
        "the slot is held while the response is still streaming"
    );
    gate.notify_one();
    let body = resp.text().await.unwrap();
    assert_eq!(body, "firstlast");
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while held() {
        assert!(
            std::time::Instant::now() < deadline,
            "the slot must be released once the response is done"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// The routing header is FerriScribe-internal: the engine server never
/// needs it, so it is not forwarded upstream.
#[tokio::test]
async fn engine_routing_header_is_not_forwarded_to_the_engine() {
    let tmp = TempDir::new().unwrap();
    let store = Arc::new(TokenStore::open(tmp.path().join("t.db"), &[12u8; 32]).unwrap());
    let token = store.issue("paired-client").unwrap().token;
    let backend = wiremock::MockServer::start().await;
    use wiremock::{Mock, ResponseTemplate};
    wiremock::Mock::given(wiremock::matchers::method("POST"))
        .and(wiremock::matchers::path("/v1/audio/transcriptions"))
        .and(wiremock::matchers::header_exists(
            "x-ferriscribe-stt-engine",
        ))
        .respond_with(ResponseTemplate::new(500))
        .mount(&backend)
        .await;
    Mock::given(wiremock::matchers::method("POST"))
        .and(wiremock::matchers::path("/v1/audio/transcriptions"))
        .respond_with(ResponseTemplate::new(200).set_body_string("ok"))
        .mount(&backend)
        .await;
    let router = Arc::new(FakeRouter {
        primary: backend.uri(),
        secondary: None,
        failure: None,
        capabilities: dual_capabilities(),
        in_flight: std::sync::Mutex::new(None),
        requested: std::sync::Mutex::new(Vec::new()),
    });
    let listener = bind_proxy_listener(0).await.unwrap();
    let port = listener.local_addr().unwrap().port();
    spawn_auth_proxy_on_listener(
        listener,
        ProxyConfig {
            listen_port: port,
            backend_url: backend.uri(),
            path_prefix: "/".to_string(),
            inject_api_key: None,
            stt_engine: Some("whisper".into()),
            synthetic_models: Some(vec!["large-v3-turbo".to_string()]),
            stt_router: Some(router),
            max_concurrent: None,
            max_queue_depth: None,
        },
        store,
    )
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(150)).await;

    let resp = reqwest::Client::new()
        .post(format!("http://127.0.0.1:{port}/v1/audio/transcriptions"))
        .bearer_auth(&token)
        .header("x-ferriscribe-stt-engine", "whisper")
        .body("audio")
        .send()
        .await
        .unwrap();
    assert_eq!(
        resp.status(),
        200,
        "200 proves the engine never saw the header"
    );
    assert_eq!(resp.text().await.unwrap(), "ok");
}

/// SC-3: two rooms transcribing at once on different engines each get their
/// own engine's answer — the engine is chosen per request, never per
/// connection, and nobody's choice disturbs anybody else's.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_requests_keep_their_engines_apart() {
    let host = dual_host(dual_capabilities(), true).await;
    let client = reqwest::Client::new();
    let url = format!("http://127.0.0.1:{}/v1/audio/transcriptions", host.proxy);
    let mut in_flight = Vec::new();
    for round in 0..16 {
        let engine = if round % 2 == 0 { "whisper" } else { "cohere" };
        let client = client.clone();
        let url = url.clone();
        let token = host.token.clone();
        in_flight.push(tokio::spawn(async move {
            let response = client
                .post(&url)
                .bearer_auth(&token)
                .header("x-ferriscribe-stt-engine", engine)
                .body("audio")
                .send()
                .await
                .unwrap();
            (
                response.headers()["x-ferriscribe-stt-engine"]
                    .to_str()
                    .unwrap()
                    .to_string(),
                response.text().await.unwrap(),
            )
        }));
    }
    for (round, request) in in_flight.into_iter().enumerate() {
        let (served, body) = request.await.unwrap();
        let (engine, tag) = if round % 2 == 0 {
            ("whisper", "primary")
        } else {
            ("cohere", "secondary")
        };
        assert_eq!(served, engine, "the response names the engine that served");
        assert!(body.starts_with(tag), "round {round}: {body}");
    }
}
