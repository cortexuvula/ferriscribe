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
            max_concurrent: None,
            max_queue_depth: None,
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
            max_concurrent: None,
            max_queue_depth: None,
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
            tls_fingerprint: None,
        })),
        Arc::new(tokio::sync::RwLock::new(ServerDefaults {
            default_ai_provider: Some("omlx".into()),
            default_ai_model: Some("Qwen4-35B-A3B-oQ4e-mtp".into()),
            default_ocr_model: Some("GLM-OCR-bf16".into()),
            default_translation_model: Some("medgemma-4b".into()),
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
    assert!(info.get("default_ocr_model").is_none());
    assert!(info.get("default_translation_model").is_none());
    assert!(info.get("ocr").is_none());
    assert!(info.get("providers").is_none());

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
    assert_eq!(body["default_ocr_model"], "GLM-OCR-bf16");
    assert_eq!(body["default_translation_model"], "medgemma-4b");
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
            tls_fingerprint: None,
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

    // The pairing service answers nothing on the STT capability path either.
    let status = client
        .get(format!("{base}/v1/stt/capabilities"))
        .send()
        .await
        .unwrap()
        .status();
    assert_eq!(status, 404);

    // And the AI capability path refuses unauthenticated probes with 401.
    let ai_resp = client
        .get(format!("{base}/v1/ai/capabilities"))
        .send()
        .await
        .unwrap();
    assert_eq!(ai_resp.status(), 401);
    assert_eq!(
        ai_resp
            .headers()
            .get("x-auth-reason")
            .and_then(|v| v.to_str().ok()),
        Some("missing-bearer")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ai_capabilities_e2e_auth_discovery_classification_and_live_defaults() {
    use axum::routing::get;
    use medical_sharing::ai_capabilities::{
        AiCapabilities, AiCapabilitiesService, AiUpstreamEndpoint, AiUpstreamEndpoints,
        OcrCapabilities,
    };
    use medical_sharing::orchestrator::{
        InfoSnapshot, ProbeState, ReadinessState, ServerDefaults,
        build_pairing_router_with_capabilities,
    };
    use medical_sharing::pairing::PairingState;
    use medical_sharing::token_store::TokenStore;
    use medical_sharing::upstream::UpstreamKind;
    use std::net::SocketAddr;
    use std::sync::atomic::{AtomicUsize, Ordering};

    // Fake loopback Ollama backend.
    let ollama_hits = Arc::new(AtomicUsize::new(0));
    let ollama_hits_srv = ollama_hits.clone();
    let ollama_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let ollama_port = ollama_listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let app = Router::new().route(
            "/v1/models",
            get(move || {
                let hits = ollama_hits_srv.clone();
                async move {
                    hits.fetch_add(1, Ordering::SeqCst);
                    axum::Json(serde_json::json!({
                        "data": [
                            { "id": "llama3:8b" },
                            { "id": "glm-ocr:latest" }
                        ]
                    }))
                }
            }),
        );
        axum::serve(ollama_listener, app).await.unwrap();
    });

    // Fake loopback LM Studio backend that fails (503) despite proxy_bound=true.
    let lmstudio_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let lmstudio_port = lmstudio_listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let app = Router::new().route(
            "/v1/models",
            get(|| async { axum::http::StatusCode::SERVICE_UNAVAILABLE }),
        );
        axum::serve(lmstudio_listener, app).await.unwrap();
    });

    // Fake loopback oMLX backend with LLM, VLM, OCR, and non-chat audio_stt.
    let omlx_hits = Arc::new(AtomicUsize::new(0));
    let omlx_hits_srv = omlx_hits.clone();
    let omlx_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let omlx_port = omlx_listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let app = Router::new().route(
            "/v1/models",
            get(move || {
                let hits = omlx_hits_srv.clone();
                async move {
                    hits.fetch_add(1, Ordering::SeqCst);
                    axum::Json(serde_json::json!({
                        "object": "list",
                        "data": [
                            { "id": "Qwen4-35B-A3B-oQ4e-mtp", "model_type": "vlm" },
                            { "id": "GLM-OCR-bf16", "model_type": "vlm" },
                            { "id": "mlx-community--parakeet-tdt-0.6b-v2", "model_type": "audio_stt" },
                            { "id": "medgemma-27b", "model_type": "llm" }
                        ]
                    }))
                }
            }),
        );
        axum::serve(omlx_listener, app).await.unwrap();
    });

    let tmp = TempDir::new().unwrap();
    let store = Arc::new(TokenStore::open(tmp.path().join("tokens.db"), &[0u8; 32]).unwrap());
    let pairing = Arc::new(PairingState::new(store.clone()));
    let code = pairing.issue_code().await;
    let token = pairing.enroll(&code, "clinic-macbook").await.unwrap();

    let mut readiness = ReadinessState::new();
    for kind in [
        UpstreamKind::Ollama,
        UpstreamKind::LmStudio,
        UpstreamKind::Omlx,
    ] {
        readiness.insert(
            kind,
            ProbeState {
                configured: true,
                proxy_bound: true,
                last_probe_ok: true,
                last_probe_at: None,
            },
        );
    }
    let readiness = Arc::new(tokio::sync::RwLock::new(readiness));
    let defaults = Arc::new(tokio::sync::RwLock::new(ServerDefaults {
        default_ai_provider: Some("omlx".into()),
        default_ai_model: Some("Qwen4-35B-A3B-oQ4e-mtp".into()),
        default_ocr_model: Some("GLM-OCR-bf16".into()),
        default_translation_model: Some("medgemma-27b".into()),
    }));

    let ai_caps = Arc::new(AiCapabilitiesService::with_cache_ttl(
        readiness,
        defaults.clone(),
        AiUpstreamEndpoints {
            ollama: AiUpstreamEndpoint {
                internal_port: Some(ollama_port),
                proxy_port: Some(11435),
            },
            lmstudio: AiUpstreamEndpoint {
                internal_port: Some(lmstudio_port),
                proxy_port: Some(1235),
            },
            omlx: AiUpstreamEndpoint {
                internal_port: Some(omlx_port),
                proxy_port: Some(8001),
            },
        },
        Duration::from_millis(120),
    ));

    let control_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let control_port = control_listener.local_addr().unwrap().port();
    let app = build_pairing_router_with_capabilities(
        pairing,
        store,
        Arc::new(tokio::sync::RwLock::new(InfoSnapshot {
            host: "office".into(),
            version: "9.9.9".into(),
            ports: Default::default(),
            tailscale: None,
            tls_fingerprint: None,
        })),
        defaults.clone(),
        ai_caps,
    );
    tokio::spawn(async move {
        axum::serve(
            control_listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        .unwrap();
    });

    let client = reqwest::Client::new();
    let base = format!("http://127.0.0.1:{control_port}");

    // 1. Auth checks: missing bearer, unknown token.
    let missing = client
        .get(format!("{base}/v1/ai/capabilities"))
        .send()
        .await
        .unwrap();
    assert_eq!(missing.status(), 401);
    assert_eq!(
        missing
            .headers()
            .get("x-auth-reason")
            .and_then(|v| v.to_str().ok()),
        Some("missing-bearer")
    );

    let bad = client
        .get(format!("{base}/v1/ai/capabilities"))
        .header("authorization", "Bearer wrong-token")
        .send()
        .await
        .unwrap();
    assert_eq!(bad.status(), 401);
    assert_eq!(
        bad.headers()
            .get("x-auth-reason")
            .and_then(|v| v.to_str().ok()),
        Some("unknown-token")
    );

    // 2. Valid bearer (case-insensitive `bearer`) returns live capabilities JSON.
    let resp = client
        .get(format!("{base}/v1/ai/capabilities"))
        .header("authorization", format!("bearer {token}"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let caps: AiCapabilities = resp.json().await.unwrap();
    assert_eq!(caps.schema_version, 1);
    assert_eq!(caps.active_provider, "omlx");
    assert_eq!(caps.default_model, "Qwen4-35B-A3B-oQ4e-mtp");
    assert_eq!(
        caps.default_translation_model.as_deref(),
        Some("medgemma-27b")
    );

    let provider_ids: Vec<&str> = caps.providers.iter().map(|p| p.id.as_str()).collect();
    assert_eq!(provider_ids, ["ollama", "lmstudio", "omlx"]);

    // LM Studio failed its loopback probe -> honest unavailable, running=false, models=[].
    assert!(!caps.providers[1].available);
    assert!(!caps.providers[1].running);
    assert!(caps.providers[1].models.is_empty());

    // oMLX models: audio_stt excluded, GLM-OCR non-clinical+ocr, Qwen4 clinical+ocr, medgemma clinical only.
    let omlx_models = &caps.providers[2].models;
    assert_eq!(omlx_models.len(), 3);
    assert_eq!(omlx_models[0].id, "GLM-OCR-bf16");
    assert!(!omlx_models[0].clinical && omlx_models[0].ocr);
    assert_eq!(omlx_models[1].id, "Qwen4-35B-A3B-oQ4e-mtp");
    assert!(omlx_models[1].clinical && omlx_models[1].ocr);
    assert_eq!(omlx_models[2].id, "medgemma-27b");
    assert!(omlx_models[2].clinical && !omlx_models[2].ocr);

    assert_eq!(
        caps.ocr,
        OcrCapabilities {
            available: true,
            provider: Some("omlx".into()),
            default_model: Some("GLM-OCR-bf16".into()),
            configured_on_server: true,
        }
    );
    assert_eq!(ollama_hits.load(Ordering::SeqCst), 1);
    assert_eq!(omlx_hits.load(Ordering::SeqCst), 1);

    // 3. Update ServerDefaults live -> reflected immediately during cache hit (zero extra loopback probes).
    *defaults.write().await = ServerDefaults {
        default_ai_provider: Some("ollama".into()),
        default_ai_model: Some("llama3:8b".into()),
        default_ocr_model: None,
        default_translation_model: None,
    };
    let live: AiCapabilities = client
        .get(format!("{base}/v1/ai/capabilities"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(live.active_provider, "ollama");
    assert_eq!(live.default_model, "llama3:8b");
    assert_eq!(live.default_translation_model, None);
    assert_eq!(
        live.ocr,
        OcrCapabilities {
            available: true,
            provider: Some("ollama".into()),
            default_model: Some("glm-ocr:latest".into()),
            configured_on_server: false,
        }
    );
    assert_eq!(
        ollama_hits.load(Ordering::SeqCst),
        1,
        "cache hit should not re-probe loopback"
    );
    assert_eq!(
        omlx_hits.load(Ordering::SeqCst),
        1,
        "cache hit should not re-probe loopback"
    );

    // 4. After TTL expiry, next request re-probes loopback.
    tokio::time::sleep(Duration::from_millis(150)).await;
    let resp = client
        .get(format!("{base}/v1/ai/capabilities"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    assert_eq!(ollama_hits.load(Ordering::SeqCst), 2);
    assert_eq!(omlx_hits.load(Ordering::SeqCst), 2);

    // 5. Public /info still leaks zero capabilities or defaults.
    let info: serde_json::Value = client
        .get(format!("{base}/info"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let info_str = info.to_string().to_lowercase();
    assert!(!info_str.contains("qwen"));
    assert!(!info_str.contains("glm-ocr"));
    assert!(!info_str.contains("llama3"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ai_capabilities_e2e_rate_limits_failed_auth_but_allows_valid_bearer() {
    use medical_sharing::orchestrator::{InfoSnapshot, ServerDefaults, build_pairing_router};
    use medical_sharing::pairing::PairingState;
    use medical_sharing::token_store::TokenStore;
    use std::net::SocketAddr;

    let tmp = TempDir::new().unwrap();
    let store = Arc::new(TokenStore::open(tmp.path().join("tokens.db"), &[0u8; 32]).unwrap());
    let pairing = Arc::new(PairingState::new(store.clone()));
    let code = pairing.issue_code().await;
    let token = pairing.enroll(&code, "room-1").await.unwrap();

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let app = build_pairing_router(
        pairing,
        store,
        Arc::new(tokio::sync::RwLock::new(InfoSnapshot {
            host: "office".into(),
            version: "9.9.9".into(),
            ports: Default::default(),
            tailscale: None,
            tls_fingerprint: None,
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
    let url = format!("http://127.0.0.1:{port}/v1/ai/capabilities");

    for i in 0..31 {
        let resp = client
            .get(&url)
            .bearer_auth("invalid-token")
            .send()
            .await
            .unwrap();
        if i < 30 {
            assert_eq!(resp.status(), 401);
            assert_eq!(
                resp.headers()
                    .get("x-auth-reason")
                    .and_then(|v| v.to_str().ok()),
                Some("unknown-token")
            );
        } else {
            assert_eq!(resp.status(), 429);
            assert_eq!(
                resp.headers()
                    .get("x-auth-reason")
                    .and_then(|v| v.to_str().ok()),
                Some("rate-limited")
            );
        }
    }

    // Valid bearer is never throttled by failed-auth exhaustion.
    let valid = client.get(&url).bearer_auth(&token).send().await.unwrap();
    assert_eq!(valid.status(), 200);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pinned_https_round_trip_across_pairing_and_auth_proxy_via_remote_endpoint() {
    use axum::serve::ListenerExt as _;
    use medical_core::types::RemoteEndpoint;
    use medical_sharing::auth_proxy::{
        ProxyConfig, bind_proxy_listener, spawn_auth_proxy_on_listener_with_tls,
    };
    use medical_sharing::orchestrator::{InfoSnapshot, ServerDefaults, build_pairing_router};
    use medical_sharing::pairing::PairingState;
    use medical_sharing::tls::{TlsIdentity, TlsListener, build_tls_acceptor};
    use medical_sharing::token_store::TokenStore;
    use std::net::SocketAddr;

    let tmp = TempDir::new().unwrap();
    let mut key = [0u8; 32];
    rand::rng().fill_bytes(&mut key);

    let tls_identity = TlsIdentity::load_or_generate(&tmp.path().join("tls")).unwrap();
    let fp = tls_identity.fingerprint().to_string();
    let acceptor = build_tls_acceptor(&tls_identity).unwrap();

    let store = Arc::new(TokenStore::open(tmp.path().join("tokens.db"), &key).unwrap());
    let pairing = Arc::new(PairingState::new(store.clone()));
    let code = pairing.issue_code().await;

    // 1. Pairing service over real TlsListener.
    let pairing_tcp = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let pairing_port = pairing_tcp.local_addr().unwrap().port();
    let pairing_tls = TlsListener::new(pairing_tcp, acceptor.clone())
        .unwrap()
        .tap_io(|_| {});
    let pairing_app = build_pairing_router(
        pairing,
        store.clone(),
        Arc::new(tokio::sync::RwLock::new(InfoSnapshot {
            host: "office-tls".into(),
            version: "9.9.9".into(),
            ports: Default::default(),
            tailscale: None,
            tls_fingerprint: Some(fp.clone()),
        })),
        Arc::new(tokio::sync::RwLock::new(ServerDefaults::default())),
    );
    tokio::spawn(async move {
        axum::serve(
            pairing_tls,
            pairing_app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        .unwrap();
    });

    // 2. Fake Ollama + TLS auth proxy.
    let ollama_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let ollama_port = ollama_listener.local_addr().unwrap().port();
    tokio::spawn(fake_ollama(ollama_listener));

    let proxy_tcp = bind_proxy_listener(0).await.unwrap();
    let proxy_port = proxy_tcp.local_addr().unwrap().port();
    let _proxy_handle = spawn_auth_proxy_on_listener_with_tls(
        proxy_tcp,
        ProxyConfig {
            listen_port: proxy_port,
            backend_url: format!("http://127.0.0.1:{ollama_port}"),
            path_prefix: "/".to_string(),
            inject_api_key: None,
            synthetic_models: None,
            stt_engine: None,
            stt_router: None,
            max_concurrent: None,
            max_queue_depth: None,
        },
        store.clone(),
        Some(acceptor),
    )
    .await
    .unwrap();

    // 3. Leaf-capturing discovery probe over HTTPS returns matching fingerprint + /info payload.
    let info_url = format!(
        "{}/info",
        medical_core::types::https_url("127.0.0.1", pairing_port)
    );
    let (captured_fp, info_resp) = medical_core::tls_pin::probe_tls_leaf_fingerprint_and_get(
        &info_url,
        Duration::from_secs(3),
        Duration::from_secs(5),
    )
    .await
    .expect("HTTPS /info probe must succeed");
    assert_eq!(captured_fp, fp);
    let info_json: serde_json::Value = info_resp.json().await.unwrap();
    assert_eq!(info_json["tls_fingerprint"].as_str(), Some(fp.as_str()));

    // 4. Enroll via pinned RemoteEndpoint over HTTPS.
    let pairing_ep = RemoteEndpoint {
        lan: Some("127.0.0.1".into()),
        tailscale: None,
        port: pairing_port,
        bearer: None,
        tls_fingerprint: Some(fp.clone()),
    };
    let pairing_base = pairing_ep.resolve_base_url().await.unwrap();
    assert!(
        pairing_base.starts_with("https://"),
        "pinned endpoint must resolve https://, got {pairing_base}"
    );
    let pairing_client = pairing_ep
        .build_http_client(Some(Duration::from_secs(5)))
        .unwrap();
    let enroll_resp: serde_json::Value = pairing_client
        .post(format!("{pairing_base}/pair/enroll"))
        .json(&serde_json::json!({ "code": code, "label": "tls-laptop" }))
        .send()
        .await
        .expect("pinned HTTPS enroll must succeed")
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let token = enroll_resp["token"].as_str().unwrap().to_string();

    // 5. Call auth proxy via pinned RemoteEndpoint with matching fingerprint -> succeeds.
    let proxy_ep = RemoteEndpoint {
        lan: Some("127.0.0.1".into()),
        tailscale: None,
        port: proxy_port,
        bearer: Some(token.clone()),
        tls_fingerprint: Some(fp.clone()),
    };
    let proxy_base = proxy_ep.resolve_base_url().await.unwrap();
    assert!(proxy_base.starts_with("https://"));
    let proxy_client = proxy_ep
        .build_http_client(Some(Duration::from_secs(5)))
        .unwrap();
    let body = proxy_client
        .post(format!("{proxy_base}/api/chat"))
        .bearer_auth(&token)
        .body("hello-tls")
        .send()
        .await
        .expect("pinned HTTPS proxy call must succeed")
        .error_for_status()
        .unwrap()
        .text()
        .await
        .unwrap();
    assert_eq!(body, "ollama:hello-tls");

    // 6. Wrong/mismatched fingerprint fails closed.
    let wrong_fp = format!("sha256:{}", "00".repeat(32));
    let wrong_ep = RemoteEndpoint {
        lan: Some("127.0.0.1".into()),
        tailscale: None,
        port: proxy_port,
        bearer: Some(token.clone()),
        tls_fingerprint: Some(wrong_fp),
    };
    let wrong_client = wrong_ep
        .build_http_client(Some(Duration::from_secs(5)))
        .unwrap();
    let err = wrong_client
        .post(format!("{proxy_base}/api/chat"))
        .bearer_auth(&token)
        .body("should-fail")
        .send()
        .await
        .expect_err("mismatched TLS pin must fail closed");
    assert!(
        err.is_connect() || err.is_request(),
        "expected TLS handshake/connect failure, got: {err}"
    );

    // 7. Legacy plaintext proxy still works when tls_fingerprint is None.
    let plain_proxy_tcp = bind_proxy_listener(0).await.unwrap();
    let plain_proxy_port = plain_proxy_tcp.local_addr().unwrap().port();
    let _plain_handle = spawn_auth_proxy_on_listener_with_tls(
        plain_proxy_tcp,
        ProxyConfig {
            listen_port: plain_proxy_port,
            backend_url: format!("http://127.0.0.1:{ollama_port}"),
            path_prefix: "/".to_string(),
            inject_api_key: None,
            synthetic_models: None,
            stt_engine: None,
            stt_router: None,
            max_concurrent: None,
            max_queue_depth: None,
        },
        store,
        None,
    )
    .await
    .unwrap();
    let legacy_ep = RemoteEndpoint {
        lan: Some("127.0.0.1".into()),
        tailscale: None,
        port: plain_proxy_port,
        bearer: Some(token.clone()),
        tls_fingerprint: None,
    };
    let legacy_base = legacy_ep.resolve_base_url().await.unwrap();
    assert!(legacy_base.starts_with("http://"));
    let legacy_client = legacy_ep
        .build_http_client(Some(Duration::from_secs(5)))
        .unwrap();
    let legacy_body = legacy_client
        .post(format!("{legacy_base}/api/chat"))
        .bearer_auth(&token)
        .body("hello-legacy")
        .send()
        .await
        .expect("legacy HTTP proxy call must still succeed")
        .error_for_status()
        .unwrap()
        .text()
        .await
        .unwrap();
    assert_eq!(legacy_body, "ollama:hello-legacy");
}

#[tokio::test]
async fn pair_enroll_validates_and_truncates_client_labels() {
    use medical_sharing::orchestrator::{InfoSnapshot, ServerDefaults, build_pairing_router};
    use medical_sharing::pairing::PairingState;
    use medical_sharing::token_store::TokenStore;

    let tmp = TempDir::new().unwrap();
    let mut key = [0u8; 32];
    rand::rng().fill_bytes(&mut key);

    let store = Arc::new(TokenStore::open(tmp.path().join("tokens.db"), &key).unwrap());
    let pairing = Arc::new(PairingState::new(store.clone()));
    let code = pairing.issue_code().await;

    let tcp = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = tcp.local_addr().unwrap().port();
    let app = build_pairing_router(
        pairing,
        store.clone(),
        Arc::new(tokio::sync::RwLock::new(InfoSnapshot {
            host: "office-test".into(),
            version: "9.9.9".into(),
            ports: Default::default(),
            tailscale: None,
            tls_fingerprint: None,
        })),
        Arc::new(tokio::sync::RwLock::new(ServerDefaults::default())),
    );
    tokio::spawn(async move {
        axum::serve(
            tcp,
            app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .await
        .unwrap();
    });

    let client = reqwest::Client::new();
    let base = format!("http://127.0.0.1:{port}");

    // 1. Whitespace-only label -> 400 Bad Request, and code remains usable.
    let bad_resp = client
        .post(format!("{base}/pair/enroll"))
        .json(&serde_json::json!({ "code": code, "label": "   \t  " }))
        .send()
        .await
        .unwrap();
    assert_eq!(bad_resp.status(), reqwest::StatusCode::BAD_REQUEST);

    // 2. Oversized multi-byte Unicode label -> 200 OK, trimmed and truncated to 80 chars.
    let long_label = format!("  Dr. Café {}  ", "é".repeat(120));
    let ok_resp = client
        .post(format!("{base}/pair/enroll"))
        .json(&serde_json::json!({ "code": code, "label": long_label }))
        .send()
        .await
        .unwrap();
    assert_eq!(ok_resp.status(), reqwest::StatusCode::OK);

    let clients: Vec<serde_json::Value> = client
        .get(format!("{base}/pair/clients"))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(clients.len(), 1);
    let stored = clients[0]["label"].as_str().unwrap();
    assert_eq!(stored.chars().count(), TokenStore::MAX_CLIENT_LABEL_CHARS);
    assert!(stored.starts_with("Dr. Café "));
    assert!(!stored.starts_with(' ') && !stored.ends_with(' '));
}
