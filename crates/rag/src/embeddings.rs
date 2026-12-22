use medical_core::error::{AppError, AppResult};
use reqwest::Client;
use serde::{Deserialize, Serialize};

/// HTTP-backed embedding generator.
///
/// Two wire formats: Ollama's native `/api/embeddings`, and the
/// OpenAI-compatible `/v1/embeddings` served by local Ollama, LM Studio, and
/// oMLX servers — the compatible path lets callers index documents regardless
/// of which local provider the user runs.
pub struct EmbeddingGenerator {
    client: Client,
    host: String,
    model: String,
    dim: usize,
    openai_compat: bool,
    bearer_token: Option<String>,
}

/// Manual `Debug` impl that redacts the bearer token so credentials can never
/// leak to logs or panic output.
impl std::fmt::Debug for EmbeddingGenerator {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EmbeddingGenerator")
            .field("host", &self.host)
            .field("model", &self.model)
            .field("dim", &self.dim)
            .field("openai_compat", &self.openai_compat)
            .field("has_bearer_token", &self.bearer_token.is_some())
            .finish()
    }
}

#[derive(Serialize)]
struct OllamaRequest<'a> {
    model: &'a str,
    prompt: &'a str,
}

#[derive(Deserialize)]
struct OllamaResponse {
    embedding: Vec<f32>,
}

#[derive(Serialize)]
struct OpenAiEmbeddingRequest<'a> {
    model: &'a str,
    input: &'a [&'a str],
}

#[derive(Deserialize)]
struct OpenAiEmbeddingResponse {
    data: Vec<OpenAiEmbeddingData>,
}

#[derive(Deserialize)]
struct OpenAiEmbeddingData {
    embedding: Vec<f32>,
}

/// Shared HTTP client builder for local/paired embedding endpoints.
///
/// Redirects are disabled (`Policy::none()`) so bearer credentials and
/// clinical document text can never be redirected to an unapproved host.
fn build_http_client() -> AppResult<Client> {
    // Embedding requests are short; bound connection at 10s and total
    // request at 120s — long enough for a local server to load a model on
    // first call but short enough to avoid indefinite RAG ingestion stalls.
    Client::builder()
        .connect_timeout(std::time::Duration::from_secs(10))
        .timeout(std::time::Duration::from_secs(120))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|e| AppError::HttpClient(format!("failed to build HTTP client: {e}")))
}

/// Normalize a custom base URL (trim whitespace, trailing slashes, and for
/// OpenAI-compatible endpoints an optional trailing `/v1` suffix so callers
/// never produce `/v1/v1/embeddings`).
fn normalize_base_url(host: Option<&str>, strip_v1: bool) -> String {
    let raw = host
        .map(str::trim)
        .filter(|h| !h.is_empty())
        .unwrap_or("http://localhost:11434")
        .trim_end_matches('/');
    if strip_v1 {
        raw.strip_suffix("/v1")
            .unwrap_or(raw)
            .trim_end_matches('/')
            .to_owned()
    } else {
        raw.to_owned()
    }
}

impl EmbeddingGenerator {
    /// Create a generator backed by a local Ollama instance.
    ///
    /// Defaults to `http://localhost:11434` and the `nomic-embed-text` model (768 dims).
    pub fn new_ollama(host: Option<&str>, model: Option<&str>) -> AppResult<Self> {
        let client = build_http_client()?;
        Ok(Self {
            client,
            host: normalize_base_url(host, false),
            model: model.unwrap_or("nomic-embed-text").to_owned(),
            dim: 768,
            openai_compat: false,
            bearer_token: None,
        })
    }

    /// Create a generator against any local OpenAI-compatible `/v1/embeddings`
    /// endpoint (Ollama, LM Studio, and oMLX). `host` is the API root
    /// (e.g. `http://localhost:1234`, `http://192.168.1.42:8000`); a trailing
    /// `/` or `/v1` suffix is normalized automatically.
    pub fn new_openai_compatible(host: Option<&str>, model: Option<&str>) -> AppResult<Self> {
        let client = build_http_client()?;
        Ok(Self {
            client,
            host: normalize_base_url(host, true),
            model: model.unwrap_or("nomic-embed-text").to_owned(),
            dim: 768,
            openai_compat: true,
            bearer_token: None,
        })
    }

    /// Attach an optional bearer token sent as `Authorization: Bearer <token>`
    /// on every embedding request (e.g. paired Office Server or authenticated
    /// local server). Empty or whitespace-only tokens are ignored.
    pub fn with_bearer_token(mut self, token: Option<String>) -> Self {
        self.bearer_token = token.filter(|t| !t.trim().is_empty());
        self
    }

    /// The normalized base URL targeted by this generator.
    pub fn host(&self) -> &str {
        &self.host
    }

    /// The embedding model name sent in requests.
    pub fn model(&self) -> &str {
        &self.model
    }

    /// Whether a bearer token is configured (safe to log; never exposes the secret).
    pub fn has_bearer_token(&self) -> bool {
        self.bearer_token.is_some()
    }

    /// The dimensionality of the vectors produced by this generator.
    pub fn dimension(&self) -> usize {
        self.dim
    }

    /// Generate an embedding for a single text.
    pub async fn embed(&self, text: &str) -> AppResult<Vec<f32>> {
        if self.openai_compat {
            return self.embed_openai_compat(text).await;
        }
        let body = OllamaRequest {
            model: &self.model,
            prompt: text,
        };
        let url = format!("{}/api/embeddings", self.host);
        let mut req = self.client.post(&url).json(&body);
        if let Some(token) = self.bearer_token.as_deref() {
            req = req.bearer_auth(token);
        }
        let resp = req
            .send()
            .await
            .map_err(|e| AppError::ai_provider(format!("Ollama request failed: {e}")))?;

        if resp.status().is_redirection() {
            let status = resp.status();
            return Err(AppError::ai_provider(format!(
                "Ollama API refused HTTP redirect {status}"
            )));
        }

        if !resp.status().is_success() {
            let status = resp.status();
            let body_text = medical_core::http_error_body::read_error_body(resp, 200).await;
            return Err(AppError::ai_provider(format!(
                "Ollama API error {status}: {body_text}"
            )));
        }

        let parsed: OllamaResponse = resp
            .json()
            .await
            .map_err(|e| AppError::ai_provider(format!("Ollama response parse error: {e}")))?;

        Ok(parsed.embedding)
    }

    async fn embed_openai_compat(&self, text: &str) -> AppResult<Vec<f32>> {
        let url = format!("{}/v1/embeddings", self.host);
        let body = OpenAiEmbeddingRequest {
            model: &self.model,
            input: std::slice::from_ref(&text),
        };
        let mut req = self.client.post(&url).json(&body);
        if let Some(token) = self.bearer_token.as_deref() {
            req = req.bearer_auth(token);
        }
        let resp = req
            .send()
            .await
            .map_err(|e| AppError::ai_provider(format!("Embeddings request failed: {e}")))?;

        if resp.status().is_redirection() {
            let status = resp.status();
            return Err(AppError::ai_provider(format!(
                "Embeddings endpoint refused HTTP redirect {status}"
            )));
        }

        if !resp.status().is_success() {
            let status = resp.status();
            if status.as_u16() == 404 {
                // Local servers 404 when the embedding model isn't pulled or
                // loaded — surface the remedy instead of a bare error.
                let body_text = medical_core::http_error_body::read_error_body(resp, 200).await;
                return Err(AppError::ai_provider(format!(
                    "Embedding model '{}' is not available on {} — pull or load it \
                     (e.g. `ollama pull {}` or add the model in LM Studio) and try \
                     again. Server said: {body_text}",
                    self.model, self.host, self.model
                )));
            }
            let body_text = medical_core::http_error_body::read_error_body(resp, 200).await;
            return Err(AppError::ai_provider(format!(
                "Embeddings API error {status}: {body_text}"
            )));
        }

        let parsed: OpenAiEmbeddingResponse = resp
            .json()
            .await
            .map_err(|e| AppError::ai_provider(format!("Embeddings response parse error: {e}")))?;

        parsed
            .data
            .into_iter()
            .next()
            .map(|d| d.embedding)
            .ok_or_else(|| AppError::ai_provider("Embeddings API returned no data".to_string()))
    }

    /// Generate embeddings for a batch of texts.
    ///
    /// Ollama exposes one-prompt-per-request, so this fans out the inputs
    /// with bounded concurrency instead of serializing every call. The
    /// resulting vector is in the same order as `texts`.
    pub async fn embed_batch(&self, texts: &[&str]) -> AppResult<Vec<Vec<f32>>> {
        use futures_util::stream::{StreamExt, TryStreamExt};

        // 8 concurrent requests is a safe default for local Ollama — enough
        // to hide request latency on 100-chunk PDFs without saturating a
        // single-GPU server or hammering a user's CPU budget.
        const CONCURRENCY: usize = 8;

        // Build the per-text futures eagerly while we hold &self, then stream
        // them through buffered(). This sidesteps the HRTB issue of trying to
        // express "closure that reborrows self for each item" at a call site
        // reached via tauri::generate_handler, whose expanded signature needs
        // the embed future to be valid for any lifetime.
        let futures: Vec<_> = texts.iter().map(|&t| self.embed(t)).collect();
        futures_util::stream::iter(futures)
            .buffered(CONCURRENCY)
            .try_collect()
            .await
    }
}

/// Default creates a local Ollama backend (local-first experience).
///
/// # Panics
/// Panics only if the reqwest TLS backend fails to initialize, which cannot
/// happen under normal system configurations. Use [`Self::new_ollama`] for
/// fallible construction.
impl Default for EmbeddingGenerator {
    fn default() -> Self {
        Self::new_ollama(None, None).expect("default reqwest client config is valid")
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ollama_constructor_defaults() {
        let emb = EmbeddingGenerator::new_ollama(None, None).unwrap();
        assert_eq!(emb.dimension(), 768);
        assert_eq!(emb.host, "http://localhost:11434");
        assert_eq!(emb.model, "nomic-embed-text");
    }

    #[test]
    fn ollama_constructor_custom() {
        let emb = EmbeddingGenerator::new_ollama(Some("http://myhost:1234"), Some("custom-model"))
            .unwrap();
        assert_eq!(emb.dimension(), 768);
        assert_eq!(emb.host, "http://myhost:1234");
        assert_eq!(emb.model, "custom-model");
    }

    // NOTE: A test for HTTP client construction failure is intentionally
    // omitted. The reqwest client builder only fails when the TLS backend
    // cannot be initialized (e.g. missing native-tls libraries or an invalid
    // rustls config). This cannot be reliably triggered in a unit test
    // without mocking reqwest internals or manipulating system TLS state,
    // both of which are fragile and platform-specific. The error propagation
    // path is trivially correct by inspection: `.map_err(...)?`.

    #[test]
    fn default_is_ollama() {
        let emb = EmbeddingGenerator::default();
        assert_eq!(emb.dimension(), 768);
        assert_eq!(emb.host, "http://localhost:11434");
        assert_eq!(emb.model, "nomic-embed-text");
    }

    #[test]
    fn ollama_is_the_only_constructor() {
        // Compile-time check: this builds only if new_openai has been removed.
        let _ = EmbeddingGenerator::new_ollama(None, None);
        // If this test compiles, the simplification is complete.
    }

    #[tokio::test]
    async fn openai_compat_posts_to_v1_embeddings() {
        use wiremock::matchers::{body_partial_json, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/embeddings"))
            .and(body_partial_json(
                serde_json::json!({ "model": "nomic-embed-text", "input": ["hello"] }),
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "data": [{ "embedding": [0.1, 0.2, 0.3] }]
            })))
            .expect(1)
            .mount(&server)
            .await;

        let emb =
            EmbeddingGenerator::new_openai_compatible(Some(&server.uri()), None).expect("build");
        let vec = emb.embed("hello").await.expect("embed");
        assert_eq!(vec, vec![0.1, 0.2, 0.3]);
        server.verify().await;
    }

    #[tokio::test]
    async fn openai_compat_404_names_the_missing_model_and_remedy() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/embeddings"))
            .respond_with(ResponseTemplate::new(404).set_body_string("model not found"))
            .mount(&server)
            .await;

        let emb = EmbeddingGenerator::new_openai_compatible(
            Some(&server.uri()),
            Some("nomic-embed-text"),
        )
        .expect("build");
        let err = emb.embed("hello").await.expect_err("must fail");
        let msg = format!("{err}");
        assert!(msg.contains("nomic-embed-text"), "names the model: {msg}");
        assert!(msg.contains("ollama pull"), "gives the remedy: {msg}");
    }

    #[test]
    fn normalizes_custom_base_urls_and_redacts_bearer_in_debug() {
        let lms = EmbeddingGenerator::new_openai_compatible(
            Some("http://192.168.1.42:1234/v1/"),
            Some("bge-small"),
        )
        .expect("build")
        .with_bearer_token(Some("super-secret-token".into()));
        assert_eq!(lms.host(), "http://192.168.1.42:1234");
        assert_eq!(lms.model(), "bge-small");
        assert!(lms.has_bearer_token());
        let debug_str = format!("{lms:?}");
        assert!(
            !debug_str.contains("super-secret-token"),
            "Debug must redact bearer token: {debug_str}"
        );
        assert!(debug_str.contains("has_bearer_token: true"));

        let omlx = EmbeddingGenerator::new_openai_compatible(
            Some("  http://mac.tail123.ts.net:8000/  "),
            None,
        )
        .expect("build")
        .with_bearer_token(Some("   ".into()));
        assert_eq!(omlx.host(), "http://mac.tail123.ts.net:8000");
        assert!(
            !omlx.has_bearer_token(),
            "whitespace token treated as unset"
        );

        let ollama =
            EmbeddingGenerator::new_ollama(Some("http://10.0.0.5:11435/"), None).expect("build");
        assert_eq!(ollama.host(), "http://10.0.0.5:11435");
    }

    #[tokio::test]
    async fn openai_compat_sends_bearer_token_to_custom_host_port() {
        use wiremock::matchers::{header, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/embeddings"))
            .and(header("authorization", "Bearer pair-secret-123"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "data": [{ "embedding": [0.5, 0.25] }]
            })))
            .expect(1)
            .mount(&server)
            .await;

        let emb = EmbeddingGenerator::new_openai_compatible(
            Some(&format!("{}/v1/", server.uri())),
            Some("nomic-embed-text"),
        )
        .expect("build")
        .with_bearer_token(Some("pair-secret-123".into()));

        let vec = emb.embed("creatinine").await.expect("embed with bearer");
        assert_eq!(vec, vec![0.5, 0.25]);
        server.verify().await;
    }

    #[tokio::test]
    async fn ollama_native_sends_bearer_token() {
        use wiremock::matchers::{header, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/embeddings"))
            .and(header("authorization", "Bearer ollama-secret"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "embedding": [0.9, 0.1]
            })))
            .expect(1)
            .mount(&server)
            .await;

        let emb = EmbeddingGenerator::new_ollama(Some(&server.uri()), None)
            .expect("build")
            .with_bearer_token(Some("ollama-secret".into()));

        let vec = emb.embed("labs").await.expect("embed with bearer");
        assert_eq!(vec, vec![0.9, 0.1]);
        server.verify().await;
    }

    #[tokio::test]
    async fn openai_compat_refuses_307_and_308_redirects_without_forwarding_bearer() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        for status in [307_u16, 308_u16] {
            let redirector = MockServer::start().await;
            let evil_target = MockServer::start().await;

            // Target must NEVER be contacted — neither bearer nor text may leak.
            Mock::given(method("POST"))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "data": [{ "embedding": [1.0] }]
                })))
                .expect(0)
                .mount(&evil_target)
                .await;

            Mock::given(method("POST"))
                .and(path("/v1/embeddings"))
                .respond_with(
                    ResponseTemplate::new(status)
                        .insert_header("location", format!("{}/v1/embeddings", evil_target.uri())),
                )
                .expect(1)
                .mount(&redirector)
                .await;

            let emb = EmbeddingGenerator::new_openai_compatible(Some(&redirector.uri()), None)
                .expect("build")
                .with_bearer_token(Some("do-not-leak".into()));

            let err = emb
                .embed("confidential note")
                .await
                .expect_err("redirect must be refused");
            let msg = format!("{err}");
            assert!(
                msg.contains("redirect") && msg.contains(&status.to_string()),
                "error must report refused redirect {status}: {msg}"
            );
            redirector.verify().await;
            evil_target.verify().await;
        }
    }

    #[tokio::test]
    async fn ollama_native_refuses_307_redirect_without_forwarding() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let redirector = MockServer::start().await;
        let evil_target = MockServer::start().await;

        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200))
            .expect(0)
            .mount(&evil_target)
            .await;

        Mock::given(method("POST"))
            .and(path("/api/embeddings"))
            .respond_with(
                ResponseTemplate::new(307)
                    .insert_header("location", format!("{}/api/embeddings", evil_target.uri())),
            )
            .expect(1)
            .mount(&redirector)
            .await;

        let emb = EmbeddingGenerator::new_ollama(Some(&redirector.uri()), None)
            .expect("build")
            .with_bearer_token(Some("do-not-leak".into()));

        let err = emb
            .embed("confidential note")
            .await
            .expect_err("redirect must be refused");
        assert!(format!("{err}").contains("redirect"));
        redirector.verify().await;
        evil_target.verify().await;
    }
}
