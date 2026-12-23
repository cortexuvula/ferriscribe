//! Live AI & OCR capability discovery for paired office-sharing clients.
//!
//! Served behind the bearer gate on `GET :11436/v1/ai/capabilities` so paired
//! clients discover every proxied inference provider (`ollama`, `lmstudio`,
//! `omlx`), its live chat/VLM/OCR model inventory, and the server's active
//! defaults in a single round trip.
//!
//! ## PHI safety
//!
//! Loopback probes hit `127.0.0.1:<internal_port>/v1/models` only. Logs carry
//! provider IDs, model counts, and HTTP status codes — never bearer tokens,
//! prompts, transcripts, or patient content.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures_util::future::join_all;
use medical_core::types::ai::{is_chat_model_type, is_ocr_model, is_specialized_model};
use medical_core::types::settings::AiProviderId;
use serde::{Deserialize, Serialize};
use tracing::debug;

use crate::orchestrator::{ReadinessState, ServerDefaults, SharingConfig};
use crate::upstream::UpstreamKind;

/// Wire schema version for [`AiCapabilities`].
pub const AI_CAPABILITIES_SCHEMA_VERSION: u32 = 1;

/// Default TTL for cached loopback `/v1/models` probe results.
///
/// Prevents client stampedes against local inference servers while keeping
/// model inventory fresh within seconds. `ServerDefaults` and `ReadinessState`
/// are always read live on every request so host settings changes reflect
/// immediately even during a cache hit.
pub const DEFAULT_PROBE_CACHE_TTL: Duration = Duration::from_secs(3);

/// Connect timeout for loopback `/v1/models` probes.
const PROBE_CONNECT_TIMEOUT: Duration = Duration::from_secs(1);

/// Overall request timeout for loopback `/v1/models` probes.
const PROBE_TIMEOUT: Duration = Duration::from_secs(3);

/// Defensive cap on loopback `/v1/models` JSON response size (4 MiB).
const MAX_MODELS_RESPONSE_BYTES: usize = 4 * 1024 * 1024;

/// A single model offered by an office-server AI provider.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AiModelCapability {
    pub id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_type: Option<String>,
    /// True when the model can generate clinical notes (`!is_specialized_model(&id)`).
    pub clinical: bool,
    /// True when the model is OCR-capable (OCR-tagged id, `vlm` type, or the
    /// server's explicitly configured `default_ocr_model`).
    pub ocr: bool,
}

/// Availability and live model inventory for one AI provider on the office server.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AiProviderCapability {
    /// Canonical provider id (`"ollama"` | `"lmstudio"` | `"omlx"`).
    pub id: String,
    /// Human-readable label (`"Ollama"` | `"LM Studio"` | `"oMLX"`).
    pub label: String,
    /// Public auth-proxy port when bound; `None` when not bound.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proxy_port: Option<u16>,
    /// True iff the provider's proxy is bound AND its loopback `/v1/models` probe succeeded.
    pub available: bool,
    /// True iff this is the host's configured `ai_provider`.
    pub active: bool,
    /// True iff the loopback `/v1/models` probe succeeded.
    pub running: bool,
    /// Live chat/VLM/OCR models offered by this provider (empty unless `running`).
    pub models: Vec<AiModelCapability>,
}

/// Summary of OCR readiness on the office server.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OcrCapabilities {
    pub available: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_model: Option<String>,
    /// True iff the host explicitly configured `settings.ocr_model`.
    pub configured_on_server: bool,
}

/// Body of `GET :11436/v1/ai/capabilities` (bearer-gated).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AiCapabilities {
    pub schema_version: u32,
    /// Host's configured `ai_provider`, or `""` if unset.
    pub active_provider: String,
    /// Host's configured `ai_model` if currently offered by `active_provider`, else `""`.
    pub default_model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_translation_model: Option<String>,
    /// Providers in canonical order: `ollama`, `lmstudio`, `omlx`.
    pub providers: Vec<AiProviderCapability>,
    pub ocr: OcrCapabilities,
}

/// Loopback and public auth-proxy ports for one AI provider.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct AiUpstreamEndpoint {
    pub internal_port: Option<u16>,
    pub proxy_port: Option<u16>,
}

/// Loopback and public auth-proxy ports for all three canonical AI providers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AiUpstreamEndpoints {
    pub ollama: AiUpstreamEndpoint,
    pub lmstudio: AiUpstreamEndpoint,
    pub omlx: AiUpstreamEndpoint,
}

impl Default for AiUpstreamEndpoints {
    fn default() -> Self {
        Self {
            ollama: AiUpstreamEndpoint {
                internal_port: Some(AiProviderId::Ollama.default_port()),
                proxy_port: Some(11435),
            },
            lmstudio: AiUpstreamEndpoint::default(),
            omlx: AiUpstreamEndpoint::default(),
        }
    }
}

impl AiUpstreamEndpoints {
    /// Derive AI provider loopback and proxy ports from [`SharingConfig`].
    pub fn from_sharing_config(config: &SharingConfig) -> Self {
        Self {
            ollama: AiUpstreamEndpoint {
                internal_port: Some(AiProviderId::Ollama.default_port()),
                proxy_port: Some(config.ollama_proxy_port),
            },
            lmstudio: AiUpstreamEndpoint {
                internal_port: config.lmstudio_internal_port,
                proxy_port: config.lmstudio_proxy_port,
            },
            omlx: AiUpstreamEndpoint {
                internal_port: config.omlx_internal_port,
                proxy_port: config.omlx_proxy_port,
            },
        }
    }

    /// Look up endpoints for a canonical AI provider.
    pub fn for_provider(&self, provider: AiProviderId) -> AiUpstreamEndpoint {
        match provider {
            AiProviderId::Ollama => self.ollama,
            AiProviderId::LmStudio => self.lmstudio,
            AiProviderId::Omlx => self.omlx,
        }
    }
}

fn upstream_kind_for(provider: AiProviderId) -> UpstreamKind {
    match provider {
        AiProviderId::Ollama => UpstreamKind::Ollama,
        AiProviderId::LmStudio => UpstreamKind::LmStudio,
        AiProviderId::Omlx => UpstreamKind::Omlx,
    }
}

#[derive(Debug, Deserialize)]
struct LoopbackModelsResponse {
    data: Vec<LoopbackModelEntry>,
}

#[derive(Debug, Deserialize)]
struct LoopbackModelEntry {
    id: String,
    #[serde(default)]
    model_type: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct RawModelEntry {
    id: String,
    model_type: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ProbeOutcome {
    Up(Vec<RawModelEntry>),
    Down,
}

#[derive(Debug, Clone)]
struct CachedProbe {
    port: u16,
    fetched_at: Instant,
    outcome: ProbeOutcome,
}

/// Live loopback model prober and capability assembler backing
/// `GET :11436/v1/ai/capabilities`.
pub struct AiCapabilitiesService {
    readiness: Arc<tokio::sync::RwLock<ReadinessState>>,
    defaults: Arc<tokio::sync::RwLock<ServerDefaults>>,
    endpoints: AiUpstreamEndpoints,
    client: reqwest::Client,
    cache_ttl: Duration,
    /// Single-flight probe lock + short TTL cache for loopback `/v1/models`.
    cache: tokio::sync::Mutex<HashMap<AiProviderId, CachedProbe>>,
}

impl std::fmt::Debug for AiCapabilitiesService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AiCapabilitiesService")
            .field("endpoints", &self.endpoints)
            .field("cache_ttl", &self.cache_ttl)
            .finish()
    }
}

impl AiCapabilitiesService {
    /// Create a capability service with the production 3-second probe cache TTL
    /// and strict loopback HTTP timeouts (`connect: 1s`, `timeout: 3s`,
    /// `redirect::Policy::none()`).
    pub fn new(
        readiness: Arc<tokio::sync::RwLock<ReadinessState>>,
        defaults: Arc<tokio::sync::RwLock<ServerDefaults>>,
        endpoints: AiUpstreamEndpoints,
    ) -> Self {
        Self::with_cache_ttl(readiness, defaults, endpoints, DEFAULT_PROBE_CACHE_TTL)
    }

    /// Create a capability service with a custom probe cache TTL (primarily for
    /// deterministic cache expiry tests).
    pub fn with_cache_ttl(
        readiness: Arc<tokio::sync::RwLock<ReadinessState>>,
        defaults: Arc<tokio::sync::RwLock<ServerDefaults>>,
        endpoints: AiUpstreamEndpoints,
        cache_ttl: Duration,
    ) -> Self {
        let client = reqwest::Client::builder()
            .connect_timeout(PROBE_CONNECT_TIMEOUT)
            .timeout(PROBE_TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap_or_default();
        Self {
            readiness,
            defaults,
            endpoints,
            client,
            cache_ttl,
            cache: tokio::sync::Mutex::new(HashMap::new()),
        }
    }

    /// Drop any cached loopback probe entries (e.g. on sharing stop/restart).
    pub async fn clear_cache(&self) {
        self.cache.lock().await.clear();
    }

    /// Compute a fresh [`AiCapabilities`] snapshot.
    ///
    /// Probes all bound AI providers concurrently over loopback `/v1/models`
    /// (serving cached raw listings within the 3s TTL) and overlays live
    /// [`ServerDefaults`] and [`ReadinessState`].
    pub async fn snapshot(&self) -> AiCapabilities {
        let bound_map: [(AiProviderId, bool); 3] = {
            let readiness = self.readiness.read().await;
            AiProviderId::ALL.map(|provider| {
                let bound = readiness
                    .get(&upstream_kind_for(provider))
                    .is_some_and(|st| st.proxy_bound);
                (provider, bound)
            })
        };

        let outcomes = self.probe_bound_providers(&bound_map).await;
        let defaults = self.defaults.read().await.clone();
        assemble_capabilities(&bound_map, &outcomes, &self.endpoints, &defaults)
    }

    async fn probe_bound_providers(
        &self,
        bound_map: &[(AiProviderId, bool); 3],
    ) -> HashMap<AiProviderId, ProbeOutcome> {
        let mut cache = self.cache.lock().await;
        let mut outcomes = HashMap::with_capacity(3);
        let mut to_probe: Vec<(AiProviderId, u16)> = Vec::new();

        for &(provider, proxy_bound) in bound_map {
            if !proxy_bound {
                cache.remove(&provider);
                outcomes.insert(provider, ProbeOutcome::Down);
                continue;
            }
            let ep = self.endpoints.for_provider(provider);
            let Some(internal_port) = ep.internal_port else {
                cache.remove(&provider);
                outcomes.insert(provider, ProbeOutcome::Down);
                continue;
            };
            if let Some(cached) = cache.get(&provider)
                && cached.port == internal_port
                && cached.fetched_at.elapsed() < self.cache_ttl
            {
                outcomes.insert(provider, cached.outcome.clone());
                continue;
            }
            to_probe.push((provider, internal_port));
        }

        if !to_probe.is_empty() {
            let probed = join_all(to_probe.into_iter().map(|(provider, port)| {
                let client = self.client.clone();
                async move {
                    let outcome = probe_loopback_models(&client, provider, port).await;
                    (provider, port, outcome)
                }
            }))
            .await;

            let now = Instant::now();
            for (provider, port, outcome) in probed {
                cache.insert(
                    provider,
                    CachedProbe {
                        port,
                        fetched_at: now,
                        outcome: outcome.clone(),
                    },
                );
                outcomes.insert(provider, outcome);
            }
        }

        outcomes
    }
}

async fn probe_loopback_models(
    client: &reqwest::Client,
    provider: AiProviderId,
    internal_port: u16,
) -> ProbeOutcome {
    let url = format!("http://127.0.0.1:{internal_port}/v1/models");
    let resp = match client.get(&url).send().await {
        Ok(r) => r,
        Err(_) => {
            debug!(
                provider = provider.as_str(),
                port = internal_port,
                "ai_capabilities: loopback /v1/models probe failed"
            );
            return ProbeOutcome::Down;
        }
    };

    let status = resp.status();
    if !status.is_success() {
        debug!(
            provider = provider.as_str(),
            port = internal_port,
            status = status.as_u16(),
            "ai_capabilities: loopback /v1/models returned non-success"
        );
        return ProbeOutcome::Down;
    }

    if resp
        .content_length()
        .is_some_and(|len| len > MAX_MODELS_RESPONSE_BYTES as u64)
    {
        debug!(
            provider = provider.as_str(),
            port = internal_port,
            "ai_capabilities: loopback /v1/models exceeded size limit"
        );
        return ProbeOutcome::Down;
    }

    let bytes = match resp.bytes().await {
        Ok(b) if b.len() <= MAX_MODELS_RESPONSE_BYTES => b,
        _ => {
            debug!(
                provider = provider.as_str(),
                port = internal_port,
                "ai_capabilities: failed to read loopback /v1/models body"
            );
            return ProbeOutcome::Down;
        }
    };

    let parsed: LoopbackModelsResponse = match serde_json::from_slice(&bytes) {
        Ok(p) => p,
        Err(_) => {
            debug!(
                provider = provider.as_str(),
                port = internal_port,
                "ai_capabilities: invalid JSON from loopback /v1/models"
            );
            return ProbeOutcome::Down;
        }
    };

    let entries = parse_loopback_models(parsed);
    debug!(
        provider = provider.as_str(),
        model_count = entries.len(),
        "ai_capabilities: loopback /v1/models succeeded"
    );
    ProbeOutcome::Up(entries)
}

fn parse_loopback_models(resp: LoopbackModelsResponse) -> Vec<RawModelEntry> {
    let mut seen = HashSet::new();
    let mut entries: Vec<RawModelEntry> = resp
        .data
        .into_iter()
        .filter(|m| !m.id.trim().is_empty())
        .filter(|m| is_chat_model_type(m.model_type.as_deref()))
        .filter(|m| seen.insert(m.id.clone()))
        .map(|m| RawModelEntry {
            id: m.id,
            model_type: m.model_type,
        })
        .collect();
    entries.sort_by(|a, b| a.id.cmp(&b.id));
    entries
}

fn is_vlm_model_type(model_type: Option<&str>) -> bool {
    model_type.is_some_and(|t| t.trim().eq_ignore_ascii_case("vlm"))
}

fn assemble_capabilities(
    bound_map: &[(AiProviderId, bool); 3],
    outcomes: &HashMap<AiProviderId, ProbeOutcome>,
    endpoints: &AiUpstreamEndpoints,
    defaults: &ServerDefaults,
) -> AiCapabilities {
    let active_provider_id = defaults
        .default_ai_provider
        .as_deref()
        .map(str::trim)
        .and_then(AiProviderId::from_wire);
    let active_provider = active_provider_id
        .map(|p| p.as_str().to_string())
        .unwrap_or_default();

    let configured_ocr_model = defaults
        .default_ocr_model
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let providers: Vec<AiProviderCapability> = AiProviderId::ALL
        .iter()
        .map(|&provider| {
            let proxy_bound = bound_map
                .iter()
                .find(|(p, _)| *p == provider)
                .is_some_and(|(_, bound)| *bound);
            let ep = endpoints.for_provider(provider);
            let proxy_port = if proxy_bound { ep.proxy_port } else { None };
            let active = active_provider_id == Some(provider);

            let (running, available, models) = match (proxy_bound, outcomes.get(&provider)) {
                (true, Some(ProbeOutcome::Up(raw_models))) => {
                    let classified: Vec<AiModelCapability> = raw_models
                        .iter()
                        .map(|raw| {
                            let clinical = !is_specialized_model(&raw.id);
                            let ocr = is_ocr_model(&raw.id)
                                || is_vlm_model_type(raw.model_type.as_deref())
                                || configured_ocr_model == Some(raw.id.as_str());
                            AiModelCapability {
                                id: raw.id.clone(),
                                name: raw.id.clone(),
                                model_type: raw.model_type.clone(),
                                clinical,
                                ocr,
                            }
                        })
                        .collect();
                    let is_available = proxy_port.is_some();
                    (true, is_available, classified)
                }
                _ => (false, false, Vec::new()),
            };

            AiProviderCapability {
                id: provider.as_str().to_string(),
                label: provider.display_name().to_string(),
                proxy_port,
                available,
                active,
                running,
                models,
            }
        })
        .collect();

    let active_models = active_provider_id.and_then(|active_id| {
        providers
            .iter()
            .find(|p| p.id == active_id.as_str() && p.available)
            .map(|p| p.models.as_slice())
    });

    let default_model = defaults
        .default_ai_model
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .filter(|m| {
            active_models
                .is_some_and(|models| models.iter().any(|entry| entry.id == *m && entry.clinical))
        })
        .unwrap_or("")
        .to_string();

    let default_translation_model = defaults
        .default_translation_model
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .filter(|m| {
            active_models
                .is_some_and(|models| models.iter().any(|entry| entry.id == *m && entry.clinical))
        })
        .map(str::to_string);

    let ocr = compute_ocr_capabilities(&providers, configured_ocr_model);

    AiCapabilities {
        schema_version: AI_CAPABILITIES_SCHEMA_VERSION,
        active_provider,
        default_model,
        default_translation_model,
        providers,
        ocr,
    }
}

fn compute_ocr_capabilities(
    providers: &[AiProviderCapability],
    configured_ocr_model: Option<&str>,
) -> OcrCapabilities {
    let configured_on_server = configured_ocr_model.is_some();

    // Prefer the host's active provider first, then any other available
    // provider in canonical order.
    let ordered_available: Vec<&AiProviderCapability> = providers
        .iter()
        .filter(|p| p.available && p.active)
        .chain(providers.iter().filter(|p| p.available && !p.active))
        .collect();

    // 1. Host's explicitly configured default_ocr_model if offered.
    let configured_match = configured_ocr_model.and_then(|cfg_model| {
        ordered_available.iter().find_map(|p| {
            p.models
                .iter()
                .any(|m| m.id == cfg_model)
                .then(|| (p.id.clone(), cfg_model.to_string()))
        })
    });

    // 2. Otherwise, best OCR-tagged model (is_ocr_model) on active/available
    //    provider, falling back to any other OCR-capable (e.g. vlm) model.
    let best_match = configured_match.or_else(|| {
        ordered_available.iter().find_map(|p| {
            p.models
                .iter()
                .find(|m| is_ocr_model(&m.id))
                .or_else(|| p.models.iter().find(|m| m.ocr))
                .map(|m| (p.id.clone(), m.id.clone()))
        })
    });

    match best_match {
        Some((provider, model)) => OcrCapabilities {
            available: true,
            provider: Some(provider),
            default_model: Some(model),
            configured_on_server,
        },
        None => OcrCapabilities {
            available: false,
            provider: None,
            default_model: None,
            configured_on_server,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::orchestrator::ProbeState;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

    fn readiness_with(bound: &[UpstreamKind]) -> Arc<tokio::sync::RwLock<ReadinessState>> {
        let mut map = HashMap::new();
        for kind in [
            UpstreamKind::Ollama,
            UpstreamKind::LmStudio,
            UpstreamKind::Omlx,
        ] {
            let is_bound = bound.contains(&kind);
            map.insert(
                kind,
                ProbeState {
                    configured: true,
                    proxy_bound: is_bound,
                    last_probe_ok: is_bound,
                    last_probe_at: None,
                },
            );
        }
        Arc::new(tokio::sync::RwLock::new(map))
    }

    #[tokio::test]
    async fn live_loopback_discovery_classifies_clinical_vlm_and_ocr_models() {
        let omlx_srv = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "object": "list",
                "data": [
                    { "id": "Qwen4-35B-A3B-oQ4e-mtp", "model_type": "vlm" },
                    { "id": "GLM-OCR-bf16", "model_type": "vlm" },
                    { "id": "mlx-community--parakeet-tdt-0.6b-v2", "model_type": "audio_stt" },
                    { "id": "bge-reranker-v2-m3", "model_type": "reranker" },
                    { "id": "medgemma-27b", "model_type": "llm" }
                ]
            })))
            .mount(&omlx_srv)
            .await;

        let ollama_srv = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "data": [
                    { "id": "llama3:8b" },
                    { "id": "nomic-embed-text:latest" }
                ]
            })))
            .mount(&ollama_srv)
            .await;

        let omlx_port = omlx_srv.address().port();
        let ollama_port = ollama_srv.address().port();

        let defaults = Arc::new(tokio::sync::RwLock::new(ServerDefaults {
            default_ai_provider: Some("omlx".into()),
            default_ai_model: Some("Qwen4-35B-A3B-oQ4e-mtp".into()),
            default_ocr_model: Some("GLM-OCR-bf16".into()),
            default_translation_model: Some("medgemma-27b".into()),
        }));

        let svc = AiCapabilitiesService::new(
            readiness_with(&[UpstreamKind::Ollama, UpstreamKind::Omlx]),
            defaults,
            AiUpstreamEndpoints {
                ollama: AiUpstreamEndpoint {
                    internal_port: Some(ollama_port),
                    proxy_port: Some(11435),
                },
                lmstudio: AiUpstreamEndpoint {
                    internal_port: Some(1234),
                    proxy_port: Some(1235),
                },
                omlx: AiUpstreamEndpoint {
                    internal_port: Some(omlx_port),
                    proxy_port: Some(8001),
                },
            },
        );

        let caps = svc.snapshot().await;
        assert_eq!(caps.schema_version, 1);
        assert_eq!(caps.active_provider, "omlx");
        assert_eq!(caps.default_model, "Qwen4-35B-A3B-oQ4e-mtp");
        assert_eq!(
            caps.default_translation_model.as_deref(),
            Some("medgemma-27b")
        );

        // Canonical provider order: ollama, lmstudio, omlx.
        let ids: Vec<&str> = caps.providers.iter().map(|p| p.id.as_str()).collect();
        assert_eq!(ids, ["ollama", "lmstudio", "omlx"]);
        let labels: Vec<&str> = caps.providers.iter().map(|p| p.label.as_str()).collect();
        assert_eq!(labels, ["Ollama", "LM Studio", "oMLX"]);

        // Ollama: bound + running; untyped models kept, embed flagged non-clinical.
        let ollama = &caps.providers[0];
        assert!(ollama.available && ollama.running && !ollama.active);
        assert_eq!(ollama.proxy_port, Some(11435));
        assert_eq!(ollama.models.len(), 2);
        assert_eq!(ollama.models[0].id, "llama3:8b");
        assert!(ollama.models[0].clinical);
        assert!(!ollama.models[0].ocr);
        assert_eq!(ollama.models[1].id, "nomic-embed-text:latest");
        assert!(!ollama.models[1].clinical);
        assert!(!ollama.models[1].ocr);

        // LM Studio: unbound -> never probed, proxy_port None.
        let lmstudio = &caps.providers[1];
        assert!(!lmstudio.available && !lmstudio.running && !lmstudio.active);
        assert_eq!(lmstudio.proxy_port, None);
        assert!(lmstudio.models.is_empty());

        // oMLX: bound + active + running; audio_stt & reranker filtered out.
        let omlx = &caps.providers[2];
        assert!(omlx.available && omlx.running && omlx.active);
        assert_eq!(omlx.proxy_port, Some(8001));
        let omlx_ids: Vec<&str> = omlx.models.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(
            omlx_ids,
            ["GLM-OCR-bf16", "Qwen4-35B-A3B-oQ4e-mtp", "medgemma-27b"]
        );

        // GLM-OCR-bf16: specialized -> clinical=false, ocr=true.
        assert!(!omlx.models[0].clinical);
        assert!(omlx.models[0].ocr);
        assert_eq!(omlx.models[0].model_type.as_deref(), Some("vlm"));

        // Qwen4-35B-A3B-oQ4e-mtp: VLM clinical model -> clinical=true, ocr=true.
        assert!(omlx.models[1].clinical);
        assert!(omlx.models[1].ocr);
        assert_eq!(omlx.models[1].model_type.as_deref(), Some("vlm"));

        // medgemma-27b: plain LLM -> clinical=true, ocr=false.
        assert!(omlx.models[2].clinical);
        assert!(!omlx.models[2].ocr);
        assert_eq!(omlx.models[2].model_type.as_deref(), Some("llm"));

        // OCR summary picks configured default_ocr_model on active provider.
        assert_eq!(
            caps.ocr,
            OcrCapabilities {
                available: true,
                provider: Some("omlx".into()),
                default_model: Some("GLM-OCR-bf16".into()),
                configured_on_server: true,
            }
        );
    }

    #[tokio::test]
    async fn failed_loopback_probe_reports_unavailable_and_never_leaks_stale_models() {
        let failing_srv = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(ResponseTemplate::new(503))
            .mount(&failing_srv)
            .await;

        let redirect_srv = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(
                ResponseTemplate::new(302).insert_header("location", "http://127.0.0.1:9999/"),
            )
            .mount(&redirect_srv)
            .await;

        let defaults = Arc::new(tokio::sync::RwLock::new(ServerDefaults {
            default_ai_provider: Some("omlx".into()),
            default_ai_model: Some("Qwen4-35B".into()),
            default_ocr_model: Some("GLM-OCR-bf16".into()),
            default_translation_model: Some("gemma-translate".into()),
        }));

        let svc = AiCapabilitiesService::new(
            readiness_with(&[UpstreamKind::Ollama, UpstreamKind::Omlx]),
            defaults,
            AiUpstreamEndpoints {
                ollama: AiUpstreamEndpoint {
                    internal_port: Some(redirect_srv.address().port()),
                    proxy_port: Some(11435),
                },
                lmstudio: AiUpstreamEndpoint::default(),
                omlx: AiUpstreamEndpoint {
                    internal_port: Some(failing_srv.address().port()),
                    proxy_port: Some(8001),
                },
            },
        );

        let caps = svc.snapshot().await;
        // Redirects are refused by Policy::none() -> non-2xx -> Down.
        assert!(!caps.providers[0].available);
        assert!(!caps.providers[0].running);
        assert!(caps.providers[0].models.is_empty());
        assert_eq!(caps.providers[0].proxy_port, Some(11435));

        // 503 upstream -> honest unavailable/not running/empty models.
        assert!(!caps.providers[2].available);
        assert!(!caps.providers[2].running);
        assert!(caps.providers[2].models.is_empty());
        assert_eq!(caps.providers[2].proxy_port, Some(8001));

        // Never leak unoffered default_model / translation_model / ocr default_model.
        assert_eq!(caps.default_model, "");
        assert_eq!(caps.default_translation_model, None);
        assert_eq!(
            caps.ocr,
            OcrCapabilities {
                available: false,
                provider: None,
                default_model: None,
                configured_on_server: true,
            }
        );
    }

    #[tokio::test]
    async fn specialized_models_are_never_advertised_as_default_or_translation_model() {
        let srv = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "data": [
                    { "id": "GLM-OCR-bf16", "model_type": "vlm" },
                    { "id": "nomic-embed-text:latest" },
                    { "id": "qwen3:4b", "model_type": "llm" }
                ]
            })))
            .mount(&srv)
            .await;

        let defaults = Arc::new(tokio::sync::RwLock::new(ServerDefaults {
            default_ai_provider: Some("omlx".into()),
            default_ai_model: Some("GLM-OCR-bf16".into()),
            default_ocr_model: Some("GLM-OCR-bf16".into()),
            default_translation_model: Some("nomic-embed-text:latest".into()),
        }));

        let svc = AiCapabilitiesService::new(
            readiness_with(&[UpstreamKind::Omlx]),
            defaults,
            AiUpstreamEndpoints {
                ollama: AiUpstreamEndpoint::default(),
                lmstudio: AiUpstreamEndpoint::default(),
                omlx: AiUpstreamEndpoint {
                    internal_port: Some(srv.address().port()),
                    proxy_port: Some(8001),
                },
            },
        );

        let caps = svc.snapshot().await;
        assert_eq!(
            caps.default_model, "",
            "specialized OCR model must not be advertised as default_model"
        );
        assert_eq!(
            caps.default_translation_model, None,
            "specialized embedding model must not be advertised as default_translation_model"
        );
        // OCR model is still legitimately advertised for OCR!
        assert_eq!(caps.ocr.default_model.as_deref(), Some("GLM-OCR-bf16"));
    }

    #[tokio::test]
    async fn cache_hit_suppresses_stampede_and_expiry_reprobes_while_defaults_update_live() {
        struct CountingResponder {
            hits: Arc<AtomicUsize>,
        }
        impl Respond for CountingResponder {
            fn respond(&self, _req: &Request) -> ResponseTemplate {
                let n = self.hits.fetch_add(1, Ordering::SeqCst) + 1;
                if n == 1 {
                    ResponseTemplate::new(200).set_body_json(serde_json::json!({
                        "data": [
                            { "id": "llama3:8b" },
                            { "id": "glm-ocr:latest" }
                        ]
                    }))
                } else {
                    ResponseTemplate::new(200).set_body_json(serde_json::json!({
                        "data": [
                            { "id": "llama3:8b" },
                            { "id": "qwen3:14b" }
                        ]
                    }))
                }
            }
        }

        let hits = Arc::new(AtomicUsize::new(0));
        let srv = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(CountingResponder { hits: hits.clone() })
            .mount(&srv)
            .await;

        let defaults = Arc::new(tokio::sync::RwLock::new(ServerDefaults {
            default_ai_provider: Some("ollama".into()),
            default_ai_model: Some("llama3:8b".into()),
            default_ocr_model: None,
            default_translation_model: None,
        }));

        let svc = AiCapabilitiesService::with_cache_ttl(
            readiness_with(&[UpstreamKind::Ollama]),
            defaults.clone(),
            AiUpstreamEndpoints {
                ollama: AiUpstreamEndpoint {
                    internal_port: Some(srv.address().port()),
                    proxy_port: Some(11435),
                },
                lmstudio: AiUpstreamEndpoint::default(),
                omlx: AiUpstreamEndpoint::default(),
            },
            Duration::from_millis(80),
        );

        // First call: probes loopback (hit 1).
        let first = svc.snapshot().await;
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        assert_eq!(first.default_model, "llama3:8b");
        assert!(!first.ocr.configured_on_server);
        assert_eq!(first.ocr.default_model.as_deref(), Some("glm-ocr:latest"));

        // Update ServerDefaults BEFORE TTL expires: reflected live without re-probing!
        *defaults.write().await = ServerDefaults {
            default_ai_provider: Some("ollama".into()),
            default_ai_model: Some("llama3:8b".into()),
            default_ocr_model: Some("llama3:8b".into()),
            default_translation_model: Some("llama3:8b".into()),
        };

        let cached = svc.snapshot().await;
        assert_eq!(
            hits.load(Ordering::SeqCst),
            1,
            "second call within TTL must hit cache"
        );
        assert!(cached.ocr.configured_on_server);
        assert_eq!(cached.ocr.default_model.as_deref(), Some("llama3:8b"));
        assert_eq!(
            cached.default_translation_model.as_deref(),
            Some("llama3:8b")
        );
        // llama3:8b is now marked ocr=true because it matches server's default_ocr_model.
        let llama = cached.providers[0]
            .models
            .iter()
            .find(|m| m.id == "llama3:8b")
            .unwrap();
        assert!(llama.ocr);

        // Wait past TTL -> next call re-probes loopback (hit 2).
        tokio::time::sleep(Duration::from_millis(100)).await;
        let refreshed = svc.snapshot().await;
        assert_eq!(
            hits.load(Ordering::SeqCst),
            2,
            "call after TTL expiry must re-probe loopback"
        );
        let ids: Vec<&str> = refreshed.providers[0]
            .models
            .iter()
            .map(|m| m.id.as_str())
            .collect();
        assert_eq!(ids, ["llama3:8b", "qwen3:14b"]);
    }

    #[tokio::test]
    async fn ocr_prefers_explicit_ocr_model_over_generic_vlm_when_unconfigured() {
        let srv = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "data": [
                    { "id": "Alpha-VLM-7B", "model_type": "vlm" },
                    { "id": "Zeta-OCR-bf16", "model_type": "vlm" }
                ]
            })))
            .mount(&srv)
            .await;

        let defaults = Arc::new(tokio::sync::RwLock::new(ServerDefaults {
            default_ai_provider: Some("omlx".into()),
            default_ai_model: Some("Alpha-VLM-7B".into()),
            default_ocr_model: None,
            default_translation_model: None,
        }));

        let svc = AiCapabilitiesService::new(
            readiness_with(&[UpstreamKind::Omlx]),
            defaults,
            AiUpstreamEndpoints {
                ollama: AiUpstreamEndpoint::default(),
                lmstudio: AiUpstreamEndpoint::default(),
                omlx: AiUpstreamEndpoint {
                    internal_port: Some(srv.address().port()),
                    proxy_port: Some(8001),
                },
            },
        );

        let caps = svc.snapshot().await;
        assert_eq!(
            caps.ocr,
            OcrCapabilities {
                available: true,
                provider: Some("omlx".into()),
                default_model: Some("Zeta-OCR-bf16".into()),
                configured_on_server: false,
            }
        );
    }

    #[test]
    fn wire_json_uses_snake_case_and_omits_none_optionals() {
        let caps = AiCapabilities {
            schema_version: 1,
            active_provider: "ollama".into(),
            default_model: "llama3:8b".into(),
            default_translation_model: None,
            providers: vec![AiProviderCapability {
                id: "ollama".into(),
                label: "Ollama".into(),
                proxy_port: Some(11435),
                available: true,
                active: true,
                running: true,
                models: vec![AiModelCapability {
                    id: "llama3:8b".into(),
                    name: "llama3:8b".into(),
                    model_type: None,
                    clinical: true,
                    ocr: false,
                }],
            }],
            ocr: OcrCapabilities {
                available: false,
                provider: None,
                default_model: None,
                configured_on_server: false,
            },
        };
        let val = serde_json::to_value(&caps).unwrap();
        assert_eq!(val["schema_version"], 1);
        assert!(val.get("default_translation_model").is_none());
        assert!(val["providers"][0]["models"][0].get("model_type").is_none());
        assert!(val["ocr"].get("provider").is_none());
        assert!(val["ocr"].get("default_model").is_none());

        let round_trip: AiCapabilities = serde_json::from_value(val).unwrap();
        assert_eq!(round_trip, caps);
    }
}
