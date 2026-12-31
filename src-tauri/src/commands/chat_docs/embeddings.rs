//! Embedding endpoint resolution and PHI-safe error classification for chat
//! document chart-review mode.

use std::sync::Arc;

use medical_core::error::{AppError, AppResult, ServiceKind};
use medical_core::types::RemoteEndpoint;
use medical_core::types::settings::AppConfig;
use medical_rag::embeddings::EmbeddingGenerator;

use crate::state::AppState;

/// Resolve the configured embedding model name, falling back to the local
/// `nomic-embed-text` default when unset or set to the stale OpenAI default.
pub(crate) fn resolve_embedding_model(cfg: &AppConfig) -> &str {
    let configured = cfg.embedding_model.trim();
    if configured.is_empty() || configured == "text-embedding-3-small" {
        "nomic-embed-text"
    } else {
        configured
    }
}

/// Return `(effective_host, port, api_key_slot)` for the active AI provider
/// in `cfg`. Covers Ollama, LM Studio, and oMLX (all local-only).
fn configured_provider_endpoint(cfg: &AppConfig) -> (&str, u16, &'static str) {
    match cfg.ai_provider.as_str() {
        "lmstudio" => (
            if cfg.lmstudio_host.is_empty() {
                "localhost"
            } else {
                &cfg.lmstudio_host
            },
            cfg.lmstudio_port,
            "lmstudio_api_key",
        ),
        "omlx" => (
            if cfg.omlx_host.is_empty() {
                "localhost"
            } else {
                &cfg.omlx_host
            },
            cfg.omlx_port,
            "omlx_api_key",
        ),
        // Ollama (and any unknown provider) default.
        _ => (
            if cfg.ollama_host.is_empty() {
                "localhost"
            } else {
                &cfg.ollama_host
            },
            cfg.ollama_port,
            "ollama_api_key",
        ),
    }
}

/// Resolve the embedding generator from `AppConfig` (configured host/port for
/// Ollama, LM Studio, or oMLX) with an optional bearer token. Enforces the
/// local-only endpoint policy before building the HTTP client.
pub(crate) fn embeddings_for_config(
    cfg: &AppConfig,
    bearer: Option<String>,
) -> AppResult<EmbeddingGenerator> {
    let (host, port, _) = configured_provider_endpoint(cfg);
    medical_core::endpoint_policy::validate_local_endpoint(host, cfg.allow_public_endpoint)
        .map_err(|e| AppError::invalid_endpoint_for(e, "embedding_host"))?;
    let origin = medical_core::types::http_url(host, port);
    Ok(EmbeddingGenerator::new_openai_compatible(
        Some(&origin),
        Some(resolve_embedding_model(cfg)),
    )?
    .with_bearer_token(bearer))
}

/// Resolve the embedding generator against a paired Office Server
/// [`RemoteEndpoint`] (LAN-first, then Tailscale failover) with its bearer
/// credential. Enforces endpoint policy before probing.
pub(crate) async fn embeddings_for_paired_endpoint(
    cfg: &AppConfig,
    endpoint: &RemoteEndpoint,
) -> AppResult<EmbeddingGenerator> {
    medical_core::endpoint_policy::validate_endpoint_pair(
        endpoint.lan.as_deref(),
        endpoint.tailscale.as_deref(),
        cfg.allow_public_endpoint,
    )
    .map_err(|e| AppError::invalid_endpoint_for(e, "embedding_host"))?;
    let origin =
        endpoint
            .resolve_base_url()
            .await
            .map_err(|failure| AppError::EndpointOffline {
                service: ServiceKind::AiProvider,
                endpoint: failure.host.unwrap_or_default(),
                reason: failure.reason,
                provider_name: cfg.ai_provider.clone(),
            })?;
    EmbeddingGenerator::new_openai_compatible(Some(&origin), Some(resolve_embedding_model(cfg)))?
        .with_bearer_token(endpoint.bearer.clone())
        .with_tls_fingerprint(endpoint.tls_fingerprint.as_deref())
}

/// Resolve the embedding generator from a frozen [`BoundAiProvider`] captured
/// by `capture_active_ai_dispatch` (already carries the active provider's
/// custom host/port or paired LAN/Tailscale endpoint + shared URL cache +
/// frozen bearer credential).
pub(crate) async fn embeddings_for_bound(
    cfg: &AppConfig,
    bound: &medical_ai_providers::BoundAiProvider,
) -> AppResult<EmbeddingGenerator> {
    let origin = if bound.target_endpoint().is_some() {
        bound.resolve_origin_url().await?
    } else {
        bound.static_origin_url().to_string()
    };
    let tls_fp = bound
        .target_endpoint()
        .and_then(|ep| ep.tls_fingerprint.as_deref());
    EmbeddingGenerator::new_openai_compatible(Some(&origin), Some(resolve_embedding_model(cfg)))?
        .with_bearer_token(bound.bearer().map(str::to_owned))
        .with_tls_fingerprint(tls_fp)
}

/// Resolve the embedding generator for an active chat dispatch:
/// - Prefers the frozen `bound` provider (zero extra keychain/disk I/O, exact
///   same LAN/Tailscale URL cache and bearer as the chat completion).
/// - Falls back to `state.pairing_cache` + config/keychain resolution (offloaded
///   via `spawn_blocking`) when `bound` is `None` (e.g. non-bound mock providers).
pub(crate) async fn embeddings_for_dispatch(
    state: &AppState,
    cfg: &AppConfig,
    bound: Option<&medical_ai_providers::BoundAiProvider>,
) -> AppResult<EmbeddingGenerator> {
    if let Some(bound) = bound {
        return embeddings_for_bound(cfg, bound).await;
    }

    let paired = state.pairing_cache.load_paired_connection().await;
    let sharing_bearer = if paired.is_some() {
        state.pairing_cache.load_sharing_bearer().await
    } else {
        None
    };

    if let Some(paired) = paired {
        let keys = Arc::clone(&state.keys);
        let cfg_clone = cfg.clone();
        let paired_ep = tokio::task::spawn_blocking(move || {
            let eps = crate::commands::sharing::owned_paired_endpoints(
                &paired,
                sharing_bearer,
                &cfg_clone,
                &keys,
            );
            eps.for_provider(&cfg_clone.ai_provider).cloned()
        })
        .await
        .map_err(crate::commands::join_err)?;

        if let Some(ep) = paired_ep {
            return embeddings_for_paired_endpoint(cfg, &ep).await;
        }
    }

    let (_, _, slot) = configured_provider_endpoint(cfg);
    let keys = Arc::clone(&state.keys);
    let bearer = tokio::task::spawn_blocking(move || keys.get_key(slot).ok().flatten())
        .await
        .map_err(crate::commands::join_err)?;
    embeddings_for_config(cfg, bearer)
}

/// PHI-safe error class for embedding failure logs — never logs response
/// bodies, prompts, or document content.
pub(super) fn classify_embedding_error(err: &AppError) -> &'static str {
    match err {
        AppError::EndpointOffline { .. } => "endpoint_offline",
        AppError::InvalidEndpoint { .. } => "invalid_endpoint",
        AppError::HttpClient(_) => "http_client",
        AppError::AiProvider { message: msg, .. } => {
            if msg.contains("refused HTTP redirect") {
                "redirect_refused"
            } else if msg.contains("is not available") || msg.contains("404") {
                "model_not_found"
            } else if msg.contains("401") || msg.contains("403") {
                "auth_failed"
            } else if msg.contains("parse error") {
                "parse_error"
            } else if msg.contains("request failed") {
                "request_failed"
            } else {
                "provider_error"
            }
        }
        _ => "other",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embeddings_for_config_resolves_custom_host_port_for_all_local_providers() {
        // Ollama custom LAN host/port + bearer
        let mut ollama_cfg = AppConfig::default();
        ollama_cfg.ai_provider = "ollama".into();
        ollama_cfg.ollama_host = "192.168.1.40".into();
        ollama_cfg.ollama_port = 11435;
        ollama_cfg.embedding_model = "text-embedding-3-small".into(); // stale OpenAI default
        let emb =
            embeddings_for_config(&ollama_cfg, Some("tok-ollama".into())).expect("ollama emb");
        assert_eq!(emb.host(), "http://192.168.1.40:11435");
        assert_eq!(emb.model(), "nomic-embed-text");
        assert!(emb.has_bearer_token());

        // LM Studio custom LAN host/port + custom model
        let mut lms_cfg = AppConfig::default();
        lms_cfg.ai_provider = "lmstudio".into();
        lms_cfg.lmstudio_host = "10.0.0.12".into();
        lms_cfg.lmstudio_port = 5678;
        lms_cfg.embedding_model = "bge-m3".into();
        let emb = embeddings_for_config(&lms_cfg, Some("tok-lms".into())).expect("lmstudio emb");
        assert_eq!(emb.host(), "http://10.0.0.12:5678");
        assert_eq!(emb.model(), "bge-m3");
        assert!(emb.has_bearer_token());

        // oMLX custom Tailscale/IPv6 host/port
        let mut omlx_cfg = AppConfig::default();
        omlx_cfg.ai_provider = "omlx".into();
        omlx_cfg.omlx_host = "fd00::1".into();
        omlx_cfg.omlx_port = 8123;
        let emb = embeddings_for_config(&omlx_cfg, None).expect("omlx emb");
        assert_eq!(emb.host(), "http://[fd00::1]:8123");
        assert_eq!(emb.model(), "nomic-embed-text");
        assert!(!emb.has_bearer_token());

        // Public host rejected when allow_public_endpoint == false (local-only rule)
        let mut public_cfg = AppConfig::default();
        public_cfg.ai_provider = "ollama".into();
        public_cfg.ollama_host = "api.openai.com".into();
        public_cfg.allow_public_endpoint = false;
        let err = embeddings_for_config(&public_cfg, None).expect_err("public host must fail");
        assert!(matches!(err, AppError::InvalidEndpoint { .. }), "{err:?}");
    }

    #[tokio::test]
    async fn embeddings_for_paired_endpoint_resolves_and_sends_bearer() {
        use wiremock::matchers::{header, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/embeddings"))
            .and(header("authorization", "Bearer office-pair-token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "data": [{ "embedding": [0.25, 0.75] }]
            })))
            .expect(1)
            .mount(&server)
            .await;

        let addr = server.address();
        let endpoint = RemoteEndpoint {
            lan: Some(addr.ip().to_string()),
            tailscale: None,
            port: addr.port(),
            bearer: Some("office-pair-token".into()),
            tls_fingerprint: None,
        };
        let mut cfg = AppConfig::default();
        cfg.ai_provider = "ollama".into();

        let emb = embeddings_for_paired_endpoint(&cfg, &endpoint)
            .await
            .expect("paired endpoint resolves");
        assert_eq!(emb.host(), format!("http://{}:{}", addr.ip(), addr.port()));
        assert!(emb.has_bearer_token());
        let vec = emb
            .embed("creatinine")
            .await
            .expect("embed via paired proxy");
        assert_eq!(vec, vec![0.25, 0.75]);
        server.verify().await;
    }

    #[tokio::test]
    async fn embeddings_for_bound_resolves_custom_and_paired_for_ollama_lmstudio_and_omlx() {
        use wiremock::matchers::{header, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        for provider_id in ["ollama", "lmstudio", "omlx"] {
            // 1. Custom host/port + keychain API key
            let custom_server = MockServer::start().await;
            let custom_token = format!("custom-{provider_id}-key");
            Mock::given(method("POST"))
                .and(path("/v1/embeddings"))
                .and(header("authorization", format!("Bearer {custom_token}")))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "data": [{ "embedding": [0.4, 0.6] }]
                })))
                .expect(1)
                .mount(&custom_server)
                .await;

            let tmp = tempfile::tempdir().expect("tempdir");
            let keys = medical_security::key_storage::KeyStorage::open(&tmp.path().join("cfg"))
                .expect("keys");
            keys.store_key(&format!("{provider_id}_api_key"), &custom_token)
                .expect("store key");

            let mut cfg = AppConfig::default();
            cfg.ai_provider = provider_id.into();
            let custom_addr = custom_server.address();
            match provider_id {
                "ollama" => {
                    cfg.ollama_host = custom_addr.ip().to_string();
                    cfg.ollama_port = custom_addr.port();
                }
                "lmstudio" => {
                    cfg.lmstudio_host = custom_addr.ip().to_string();
                    cfg.lmstudio_port = custom_addr.port();
                }
                "omlx" => {
                    cfg.omlx_host = custom_addr.ip().to_string();
                    cfg.omlx_port = custom_addr.port();
                }
                _ => unreachable!(),
            }

            let handles = crate::state::init_ai_providers(&cfg, Some(&keys), None, None, None);
            let bound = match provider_id {
                "ollama" => handles.ollama.expect("ollama").bound().await,
                "lmstudio" => handles.lmstudio.expect("lmstudio").bound().await,
                "omlx" => handles.omlx.expect("omlx").bound().await,
                _ => unreachable!(),
            };
            let emb = embeddings_for_bound(&cfg, &bound)
                .await
                .expect("bound custom emb");
            assert_eq!(
                emb.embed("custom check").await.expect("embed custom"),
                vec![0.4, 0.6]
            );
            custom_server.verify().await;

            // 2. Paired Office Server RemoteEndpoint + sharing bearer (overrides custom key)
            let paired_server = MockServer::start().await;
            let pair_token = format!("paired-{provider_id}-bearer");
            Mock::given(method("POST"))
                .and(path("/v1/embeddings"))
                .and(header("authorization", format!("Bearer {pair_token}")))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "data": [{ "embedding": [0.8, 0.2] }]
                })))
                .expect(1)
                .mount(&paired_server)
                .await;

            let paired_addr = paired_server.address();
            let ep = RemoteEndpoint {
                lan: Some(paired_addr.ip().to_string()),
                tailscale: None,
                port: paired_addr.port(),
                bearer: Some(pair_token),
                tls_fingerprint: None,
            };
            let (o_ep, l_ep, x_ep) = match provider_id {
                "ollama" => (Some(ep), None, None),
                "lmstudio" => (None, Some(ep), None),
                "omlx" => (None, None, Some(ep)),
                _ => unreachable!(),
            };
            let paired_handles =
                crate::state::init_ai_providers(&cfg, Some(&keys), o_ep, l_ep, x_ep);
            let paired_bound = match provider_id {
                "ollama" => paired_handles.ollama.expect("ollama").bound().await,
                "lmstudio" => paired_handles.lmstudio.expect("lmstudio").bound().await,
                "omlx" => paired_handles.omlx.expect("omlx").bound().await,
                _ => unreachable!(),
            };
            let paired_emb = embeddings_for_bound(&cfg, &paired_bound)
                .await
                .expect("bound paired emb");
            assert_eq!(
                paired_emb
                    .embed("paired check")
                    .await
                    .expect("embed paired"),
                vec![0.8, 0.2]
            );
            paired_server.verify().await;
        }
    }
}
