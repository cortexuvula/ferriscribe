//! End-to-end smoke test for the sharing orchestrator's HTTP layer.
//!
//! Spins up the orchestrator pointing at fake Ollama / whisper backends,
//! pairs a "client", uses the issued bearer to call through both auth
//! proxies, and verifies the bodies forward correctly.
//!
//! mDNS, whisper.cpp child process, and persistent-service install are
//! NOT exercised — they have their own targeted coverage.

use std::sync::Arc;
use std::time::Duration;

use axum::{Router, routing::post};
use rand::RngCore;
use tempfile::TempDir;
use tokio::net::TcpListener;

async fn fake_ollama(listener: TcpListener) {
    let app = Router::new().route(
        "/api/chat",
        post(|body: String| async move { format!("ollama:{body}") }),
    );
    axum::serve(listener, app).await.unwrap();
}

async fn fake_whisper(listener: TcpListener, expected_api_key: String) {
    let app = Router::new().route(
        "/v1/audio/transcriptions",
        post(move |headers: axum::http::HeaderMap, body: String| {
            let auth = headers
                .get(axum::http::header::AUTHORIZATION)
                .and_then(|v| v.to_str().ok())
                .map(|s| s.to_string());
            async move {
                if auth.as_deref() == Some(&format!("Bearer {expected_api_key}")) {
                    format!("whisper:{body}")
                } else {
                    String::from("auth-mismatch")
                }
            }
        }),
    );
    axum::serve(listener, app).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pair_and_proxy_round_trip() {
    use medical_sharing::auth_proxy::{
        ProxyConfig, bind_proxy_listener, spawn_auth_proxy_on_listener,
    };
    use medical_sharing::pairing::PairingState;
    use medical_sharing::token_store::TokenStore;

    let tmp = TempDir::new().unwrap();
    let mut key = [0u8; 32];
    rand::rng().fill_bytes(&mut key);

    // 1. Set up token store + pairing state.
    let store = Arc::new(TokenStore::open(tmp.path().join("tokens.db"), &key).unwrap());
    let pairing = Arc::new(PairingState::new(store.clone()));

    // 2. Issue a code, simulate enroll-side trade for a token.
    let code = pairing.issue_code().await;
    let token = pairing
        .enroll(&code, "test-laptop")
        .await
        .expect("enroll succeeds");
    assert!(!token.is_empty(), "enroll returned a token");

    // 3. Stand up fake Ollama + Whisper backends on owned listeners: each
    //    binds once and hands the listener to its serve task, so the port
    //    is never released for a parallel test to steal.
    let ollama_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let ollama_port = ollama_listener.local_addr().unwrap().port();
    tokio::spawn(fake_ollama(ollama_listener));

    let whisper_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let whisper_port = whisper_listener.local_addr().unwrap().port();
    let whisper_api_key = "internal-shared-key".to_string();
    tokio::spawn(fake_whisper(whisper_listener, whisper_api_key.clone()));

    // 4. Stand up the auth proxies in front of them on pre-bound wildcard
    //    listeners — the production readiness-gate seam, so each proxy
    //    port is owned from kernel assignment until serve with no
    //    re-bind window.
    let ollama_proxy_listener = bind_proxy_listener(0).await.expect("ollama proxy listener");
    let ollama_proxy_port = ollama_proxy_listener.local_addr().unwrap().port();
    let _h1 = spawn_auth_proxy_on_listener(
        ollama_proxy_listener,
        ProxyConfig {
            listen_port: ollama_proxy_port,
            backend_url: format!("http://127.0.0.1:{ollama_port}"),
            path_prefix: "/".to_string(),
            inject_api_key: None,
            synthetic_models: None,
            stt_engine: None,
            stt_router: None,
        },
        store.clone(),
    )
    .await
    .expect("ollama proxy spawns on owned listener");

    let whisper_proxy_listener = bind_proxy_listener(0)
        .await
        .expect("whisper proxy listener");
    let whisper_proxy_port = whisper_proxy_listener.local_addr().unwrap().port();
    let _h2 = spawn_auth_proxy_on_listener(
        whisper_proxy_listener,
        ProxyConfig {
            listen_port: whisper_proxy_port,
            backend_url: format!("http://127.0.0.1:{whisper_port}"),
            path_prefix: "/".to_string(),
            inject_api_key: Some(whisper_api_key.clone()),
            // Production shape: the whisper proxy always carries a synthetic
            // listing, because whisper-server has no GET /v1/models.
            stt_engine: Some("whisper".into()),
            synthetic_models: Some(vec!["large-v3-turbo".to_string()]),
            stt_router: None,
        },
        store.clone(),
    )
    .await
    .expect("whisper proxy spawns on owned listener");

    tokio::time::sleep(Duration::from_millis(100)).await;

    // 5. Hit Ollama through the proxy with the bearer.
    let client = reqwest::Client::new();
    let resp = client
        .post(format!("http://127.0.0.1:{ollama_proxy_port}/api/chat"))
        .bearer_auth(&token)
        .body("hello")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    assert_eq!(resp.text().await.unwrap(), "ollama:hello");

    // 6. Hit Whisper through the proxy. The proxy strips our bearer and
    //    injects the shared `whisper_api_key`; the fake whisper backend
    //    asserts it sees that key.
    let resp = client
        .post(format!(
            "http://127.0.0.1:{whisper_proxy_port}/v1/audio/transcriptions"
        ))
        .bearer_auth(&token)
        .body("audio-bytes")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    assert_eq!(resp.text().await.unwrap(), "whisper:audio-bytes");

    // 6b. The strict client-side discovery probe: the fake whisper backend
    //     has no /v1/models, so it 404s and the proxy substitutes the
    //     listing — 200 with the served model, not the 404 the paired
    //     client's Test Connection used to report.
    let resp = client
        .get(format!("http://127.0.0.1:{whisper_proxy_port}/v1/models"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200, "discovery must not 404 on whisper");
    assert!(
        resp.headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|ct| ct.starts_with("application/json")),
        "synthetic listing must be served as JSON"
    );
    let body: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(body["data"][0]["id"], "large-v3-turbo");

    // 7. Revoke the client; subsequent calls should 401.
    let row = store.validate(&token).unwrap().expect("still valid");
    store.revoke(row.id).unwrap();

    let resp = client
        .post(format!("http://127.0.0.1:{ollama_proxy_port}/api/chat"))
        .bearer_auth(&token)
        .body("after-revoke")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 401, "revoked bearer must be rejected");
}

/// End-to-end over real TCP: `/pair/enroll` hands a freshly paired client
/// the office server's own clinical LLM next to the bearer, so the client
/// adopts it instead of the alphabetically-first model id — which, on a
/// server hosting an OCR model (oMLX lists `GLM-OCR-bf16` first), is the
/// OCR model.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn enroll_response_carries_the_servers_default_ai() {
    use medical_sharing::orchestrator::{InfoSnapshot, ServerDefaults, build_pairing_router};
    use medical_sharing::pairing::PairingState;
    use medical_sharing::token_store::TokenStore;
    use std::net::SocketAddr;

    let tmp = TempDir::new().unwrap();
    let store = Arc::new(TokenStore::open(tmp.path().join("tokens.db"), &[0u8; 32]).unwrap());
    let pairing = Arc::new(PairingState::new(store.clone()));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let app = build_pairing_router(
        pairing.clone(),
        store,
        Arc::new(tokio::sync::RwLock::new(InfoSnapshot {
            host: "office".into(),
            version: "9.9.9".into(),
            ports: Default::default(),
            tailscale: None,
        })),
        Arc::new(tokio::sync::RwLock::new(ServerDefaults {
            default_ai_provider: Some("omlx".into()),
            default_ai_model: Some("Qwen4-35B-A3B-oQ4e-mtp".into()),
        })),
    );
    tokio::spawn(async move {
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        .unwrap();
    });

    let client = reqwest::Client::new();
    let base = format!("http://127.0.0.1:{port}");

    // The advertised model rides only the code-protected enroll response —
    // never the public, unauthenticated /info snapshot.
    let info: serde_json::Value = client
        .get(format!("{base}/info"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(info.get("default_ai_model").is_none());

    let code = pairing.issue_code().await;
    let resp = client
        .post(format!("{base}/pair/enroll"))
        .json(&serde_json::json!({ "code": code, "label": "room-6" }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = resp.json().await.unwrap();
    assert!(body["token"].as_str().is_some_and(|t| !t.is_empty()));
    assert_eq!(body["default_ai_provider"], "omlx");
    assert_eq!(body["default_ai_model"], "Qwen4-35B-A3B-oQ4e-mtp");
}

/// SC-2: which STT engines a host has is paired-client metadata. It rides
/// only the bearer-gated proxy; the public, unauthenticated `/info` snapshot
/// stays the ports-and-version document it has always been.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn public_info_snapshot_carries_no_engine_information() {
    use medical_sharing::orchestrator::{InfoSnapshot, ServerDefaults, build_pairing_router};
    use medical_sharing::pairing::PairingState;
    use medical_sharing::token_store::TokenStore;
    use std::net::SocketAddr;

    let tmp = TempDir::new().unwrap();
    let store = Arc::new(TokenStore::open(tmp.path().join("tokens.db"), &[0u8; 32]).unwrap());
    let pairing = Arc::new(PairingState::new(store.clone()));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let app = build_pairing_router(
        pairing,
        store,
        Arc::new(tokio::sync::RwLock::new(InfoSnapshot {
            host: "office".into(),
            version: "9.9.9".into(),
            ports: medical_sharing::mdns::ServerPorts {
                ollama: Some(11435),
                whisper: Some(8081),
                lmstudio: Some(1235),
                omlx: None,
                pairing: Some(11436),
                vocab: Some(11437),
            },
            tailscale: None,
        })),
        Arc::new(tokio::sync::RwLock::new(ServerDefaults::default())),
    );
    tokio::spawn(async move {
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        .unwrap();
    });

    let client = reqwest::Client::new();
    let base = format!("http://127.0.0.1:{port}");
    let info: serde_json::Value = client
        .get(format!("{base}/info"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    fn keys(value: &serde_json::Value) -> Vec<&str> {
        let mut keys: Vec<&str> = value
            .as_object()
            .expect("object")
            .keys()
            .map(String::as_str)
            .collect();
        keys.sort_unstable();
        keys
    }
    assert_eq!(keys(&info), ["host", "ports", "version"]);
    assert_eq!(
        keys(&info["ports"]),
        ["lmstudio", "ollama", "omlx", "pairing", "vocab", "whisper"]
    );
    assert!(
        !info.to_string().to_lowercase().contains("engine"),
        "installed engines must never be public: {info}"
    );

    // The pairing service answers nothing on the capability path either.
    let status = client
        .get(format!("{base}/v1/stt/capabilities"))
        .send()
        .await
        .unwrap()
        .status();
    assert_eq!(status, 404);
}
