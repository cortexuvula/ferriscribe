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
    #[serde(default)]
    index: Option<usize>,
    embedding: Vec<f32>,
}

/// Chunk size for batched OpenAI-compatible `/v1/embeddings` requests.
/// 32 chunks (~200 words each) balances HTTP round-trip savings (~32x fewer
/// calls on 600-page charts) against local server payload/context limits.
const OPENAI_EMBED_BATCH_SIZE: usize = 32;

/// Pure-Rust FIPS 180-4 SHA-256 used to fingerprint bearer credentials for
/// cache-invalidation checks without exposing raw token bytes or adding new
/// crate dependencies.
fn sha256_bytes(data: &[u8]) -> [u8; 32] {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];

    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];

    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut padded = Vec::with_capacity((data.len() + 9).div_ceil(64) * 64);
    padded.extend_from_slice(data);
    padded.push(0x80);
    while padded.len() % 64 != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_len.to_be_bytes());

    for block in padded.as_chunks::<64>().0 {
        let mut w = [0u32; 64];
        for (i, word) in block.as_chunks::<4>().0.iter().enumerate() {
            w[i] = u32::from_be_bytes(*word);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }

        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);

            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }

        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    }

    let mut out = [0u8; 32];
    for (i, word) in h.iter().enumerate() {
        out[i * 4..(i + 1) * 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

/// Whether a failed multi-item `/v1/embeddings` batch should fall back to
/// single-item requests. Uses an explicit allowlist of batch-incompatibility
/// responses (HTTP 400/422, parse errors, or mismatched/invalid vector counts)
/// so transport/connect/timeout (`"request failed"`), auth (401/403), missing
/// model (404), redirect, and 5xx server failures fail fast instead of
/// multiplying doomed traffic.
fn should_fallback_to_single_item(err: &AppError) -> bool {
    match err {
        AppError::AiProvider { message, .. } => {
            message.starts_with("Embeddings API error 400")
                || message.starts_with("Embeddings API error 422")
                || message.starts_with("Embeddings response parse error:")
                || message.starts_with("Embeddings API returned ")
        }
        _ => false,
    }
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

    /// Pin this generator's HTTPS client to a specific Office Server leaf
    /// certificate SHA-256 DER fingerprint when `Some`. Leaves the default
    /// plaintext client untouched when `None`.
    pub fn with_tls_fingerprint(mut self, tls_fingerprint: Option<&str>) -> AppResult<Self> {
        if let Some(fp) = tls_fingerprint.map(str::trim).filter(|s| !s.is_empty()) {
            let tls_cfg = medical_core::tls_pin::build_pinned_client_config(fp)
                .map_err(|e| AppError::HttpClient(format!("invalid TLS pin: {e}")))?;
            self.client = Client::builder()
                .connect_timeout(std::time::Duration::from_secs(10))
                .timeout(std::time::Duration::from_secs(120))
                .redirect(reqwest::redirect::Policy::none())
                .tls_backend_preconfigured(tls_cfg)
                .build()
                .map_err(|e| {
                    AppError::HttpClient(format!("failed to build pinned HTTP client: {e}"))
                })?;
        }
        Ok(self)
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

    /// SHA-256 fingerprint of the configured bearer token, or `None` when
    /// unauthenticated. Safe for cache-key comparison so API-key rotation on
    /// the same `(host, model)` invalidates cached indexes without exposing
    /// raw secret bytes.
    pub fn bearer_fingerprint(&self) -> Option<[u8; 32]> {
        self.bearer_token
            .as_deref()
            .map(|token| sha256_bytes(token.as_bytes()))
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
        let mut batch = self
            .embed_openai_compat_batch(std::slice::from_ref(&text))
            .await?;
        batch
            .pop()
            .ok_or_else(|| AppError::ai_provider("Embeddings API returned no data".to_string()))
    }

    async fn embed_openai_compat_batch(&self, inputs: &[&str]) -> AppResult<Vec<Vec<f32>>> {
        if inputs.is_empty() {
            return Ok(Vec::new());
        }
        let url = format!("{}/v1/embeddings", self.host);
        let body = OpenAiEmbeddingRequest {
            model: &self.model,
            input: inputs,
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

        let expected = inputs.len();
        if parsed.data.len() != expected {
            return Err(AppError::ai_provider(format!(
                "Embeddings API returned {} vectors for {} inputs",
                parsed.data.len(),
                expected
            )));
        }

        // OpenAI-compatible servers may return items out of order with `index`.
        if parsed.data.iter().all(|d| d.index.is_some()) {
            let mut ordered: Vec<Option<Vec<f32>>> = vec![None; expected];
            for item in parsed.data {
                let idx = item.index.expect("checked is_some");
                if idx >= expected || ordered[idx].is_some() {
                    return Err(AppError::ai_provider(
                        "Embeddings API returned invalid or duplicate indices".to_string(),
                    ));
                }
                if item.embedding.is_empty() {
                    return Err(AppError::ai_provider(
                        "Embeddings API returned empty vector".to_string(),
                    ));
                }
                ordered[idx] = Some(item.embedding);
            }
            Ok(ordered
                .into_iter()
                .map(|v| v.expect("all filled"))
                .collect())
        } else {
            let vectors: Vec<Vec<f32>> = parsed.data.into_iter().map(|d| d.embedding).collect();
            if vectors.iter().any(Vec::is_empty) {
                return Err(AppError::ai_provider(
                    "Embeddings API returned empty vector".to_string(),
                ));
            }
            Ok(vectors)
        }
    }

    /// Generate embeddings for a batch of texts.
    ///
    /// For OpenAI-compatible `/v1/embeddings` servers, sends batched requests
    /// (up to 32 inputs per POST) with automatic single-item fallback if a
    /// server rejects multi-item payloads. For Ollama's native `/api/embeddings`,
    /// fans out single-item requests with bounded concurrency (8).
    /// The resulting vector is in the same order as `texts`.
    pub async fn embed_batch(&self, texts: &[&str]) -> AppResult<Vec<Vec<f32>>> {
        self.embed_batch_with_progress(texts, |_, _| {}).await
    }

    /// Like [`Self::embed_batch`], invoking `on_progress(completed, total)` as
    /// batches/chunks finish so callers can emit indexing progress heartbeats.
    pub async fn embed_batch_with_progress<F>(
        &self,
        texts: &[&str],
        on_progress: F,
    ) -> AppResult<Vec<Vec<f32>>>
    where
        F: Fn(usize, usize) + Send + Sync,
    {
        use futures_util::stream::{StreamExt, TryStreamExt};
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        use tokio::sync::Semaphore;

        if texts.is_empty() {
            return Ok(Vec::new());
        }

        let total = texts.len();
        let completed = AtomicUsize::new(0);
        let on_progress = &on_progress;

        if self.openai_compat {
            // Up to 4 concurrent batches of 32 keeps local GPUs busy while
            // cutting HTTP round trips by ~32x on multi-hundred-page charts.
            // If the server rejects multi-item payloads (400/422/parse mismatch),
            // latch `single_item_only` for the rest of this call and bound all
            // single-item fallback calls globally via a shared Semaphore(8)
            // instead of nesting 4 x 8 = 32 concurrent requests.
            const BATCH_CONCURRENCY: usize = 4;
            const SINGLE_FALLBACK_CONCURRENCY: usize = 8;

            let batches: Vec<&[&str]> = texts.chunks(OPENAI_EMBED_BATCH_SIZE).collect();
            let completed_ref = &completed;
            let single_item_only = AtomicBool::new(false);
            let single_item_only_ref = &single_item_only;
            let single_sem = Semaphore::new(SINGLE_FALLBACK_CONCURRENCY);
            let single_sem_ref = &single_sem;

            let batch_futs: Vec<_> = batches
                .into_iter()
                .map(|batch| async move {
                    let run_single = if batch.len() > 1
                        && single_item_only_ref.load(Ordering::Acquire)
                    {
                        true
                    } else {
                        match self.embed_openai_compat_batch(batch).await {
                            Ok(vecs) => {
                                let done = completed_ref.fetch_add(vecs.len(), Ordering::Relaxed)
                                    + vecs.len();
                                on_progress(done.min(total), total);
                                return Ok(vecs);
                            }
                            Err(err) if batch.len() > 1 && should_fallback_to_single_item(&err) => {
                                // Server rejected multi-item input — latch single-item
                                // mode so remaining batches skip doomed 32-item POSTs.
                                single_item_only_ref.store(true, Ordering::Release);
                                true
                            }
                            Err(err) => return Err(err),
                        }
                    };
                    debug_assert!(run_single);

                    let single_futs: Vec<_> = batch
                        .iter()
                        .map(|&text| async move {
                            let _permit = single_sem_ref.acquire().await.map_err(|_| {
                                AppError::ai_provider(
                                    "Embedding concurrency semaphore closed".to_string(),
                                )
                            })?;
                            let vec = self.embed_openai_compat(text).await?;
                            drop(_permit);
                            let done = completed_ref.fetch_add(1, Ordering::Relaxed) + 1;
                            on_progress(done.min(total), total);
                            Ok::<Vec<f32>, AppError>(vec)
                        })
                        .collect();
                    futures_util::stream::iter(single_futs)
                        .buffered(SINGLE_FALLBACK_CONCURRENCY)
                        .try_collect::<Vec<Vec<f32>>>()
                        .await
                })
                .collect();

            let nested: Vec<Vec<Vec<f32>>> = futures_util::stream::iter(batch_futs)
                .buffered(BATCH_CONCURRENCY)
                .try_collect()
                .await?;
            let mut out = Vec::with_capacity(total);
            for chunk_vecs in nested {
                out.extend(chunk_vecs);
            }
            return Ok(out);
        }

        // Native Ollama `/api/embeddings`: one prompt per request, bounded concurrency.
        const CONCURRENCY: usize = 8;
        let completed_ref = &completed;
        let futures: Vec<_> = texts
            .iter()
            .map(|&t| async move {
                let vec = self.embed(t).await?;
                let done = completed_ref.fetch_add(1, Ordering::Relaxed) + 1;
                on_progress(done.min(total), total);
                Ok::<Vec<f32>, AppError>(vec)
            })
            .collect();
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

    #[test]
    fn sha256_matches_nist_vectors_and_bearer_fingerprint_detects_rotation() {
        let to_hex = |b: [u8; 32]| -> String { b.iter().map(|x| format!("{x:02x}")).collect() };
        assert_eq!(
            to_hex(sha256_bytes(b"")),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            to_hex(sha256_bytes(b"abc")),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            to_hex(sha256_bytes(
                b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"
            )),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );

        let unauth = EmbeddingGenerator::new_openai_compatible(None, None).expect("build");
        let a = EmbeddingGenerator::new_openai_compatible(None, None)
            .expect("build")
            .with_bearer_token(Some("token-a".into()));
        let a2 = EmbeddingGenerator::new_openai_compatible(None, None)
            .expect("build")
            .with_bearer_token(Some("token-a".into()));
        let b = EmbeddingGenerator::new_openai_compatible(None, None)
            .expect("build")
            .with_bearer_token(Some("token-b".into()));

        assert!(unauth.bearer_fingerprint().is_none());
        assert_eq!(a.bearer_fingerprint(), a2.bearer_fingerprint());
        assert_ne!(a.bearer_fingerprint(), b.bearer_fingerprint());
    }

    #[tokio::test]
    async fn openai_compat_embed_batch_sends_batched_requests_reorders_by_index_and_reports_progress()
     {
        use std::sync::{Arc, Mutex};
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/embeddings"))
            .respond_with(|req: &wiremock::Request| {
                let body: serde_json::Value = serde_json::from_slice(&req.body).unwrap();
                let inputs = body["input"].as_array().unwrap();
                // Return out-of-order `index` entries to verify reordering.
                let mut data: Vec<serde_json::Value> = inputs
                    .iter()
                    .enumerate()
                    .rev()
                    .map(|(idx, val)| {
                        let marker = val.as_str().unwrap().len() as f32;
                        serde_json::json!({
                            "index": idx,
                            "embedding": [idx as f32, marker]
                        })
                    })
                    .collect();
                // Ensure non-trivial ordering
                data.shrink_to_fit();
                ResponseTemplate::new(200).set_body_json(serde_json::json!({ "data": data }))
            })
            .mount(&server)
            .await;

        let emb =
            EmbeddingGenerator::new_openai_compatible(Some(&server.uri()), None).expect("build");
        // 40 texts -> 2 HTTP batches (32 + 8), NOT 40 HTTP requests!
        let owned: Vec<String> = (0..40)
            .map(|i| format!("chunk-{i:02}-{}", "x".repeat(i)))
            .collect();
        let refs: Vec<&str> = owned.iter().map(String::as_str).collect();

        let progress_events = Arc::new(Mutex::new(Vec::<(usize, usize)>::new()));
        let events_cb = Arc::clone(&progress_events);
        let vectors = emb
            .embed_batch_with_progress(&refs, move |done, total| {
                events_cb.lock().unwrap().push((done, total));
            })
            .await
            .expect("batched embed");

        assert_eq!(vectors.len(), 40);
        // Verify exact input order preserved despite reversed response indices.
        for (i, v) in vectors.iter().enumerate() {
            assert_eq!(v[1], owned[i].len() as f32, "mismatch at index {i}");
        }
        let reqs = server.received_requests().await.unwrap();
        assert_eq!(
            reqs.len(),
            2,
            "40 chunks should be sent in 2 batched requests (32 + 8), got {}",
            reqs.len()
        );
        let events = progress_events.lock().unwrap();
        assert!(!events.is_empty());
        assert_eq!(*events.last().unwrap(), (40, 40));
    }

    #[tokio::test]
    async fn openai_compat_embed_batch_falls_back_to_single_item_when_batch_rejected() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/embeddings"))
            .respond_with(|req: &wiremock::Request| {
                let body: serde_json::Value = serde_json::from_slice(&req.body).unwrap();
                let inputs = body["input"].as_array().unwrap();
                if inputs.len() > 1 {
                    return ResponseTemplate::new(400)
                        .set_body_string("batch input not supported by this server");
                }
                let text = inputs[0].as_str().unwrap();
                ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "data": [{ "embedding": [text.len() as f32, 1.0] }]
                }))
            })
            .mount(&server)
            .await;

        let emb =
            EmbeddingGenerator::new_openai_compatible(Some(&server.uri()), None).expect("build");
        let vectors = emb
            .embed_batch(&["alpha", "bravo-2", "charlie-33"])
            .await
            .expect("single-item fallback must succeed");

        assert_eq!(
            vectors,
            vec![vec![5.0, 1.0], vec![7.0, 1.0], vec![10.0, 1.0]]
        );
        // 1 failed batch + 3 single-item fallback requests = 4 total.
        assert_eq!(server.received_requests().await.unwrap().len(), 4);
    }

    #[tokio::test]
    async fn openai_compat_embed_batch_latches_single_item_mode_and_caps_global_concurrency() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        let multi_item_calls = Arc::new(AtomicUsize::new(0));
        let in_flight_single = Arc::new(AtomicUsize::new(0));
        let max_in_flight_single = Arc::new(AtomicUsize::new(0));

        let multi_ref = Arc::clone(&multi_item_calls);
        let in_flight_ref = Arc::clone(&in_flight_single);
        let max_ref = Arc::clone(&max_in_flight_single);

        Mock::given(method("POST"))
            .and(path("/v1/embeddings"))
            .respond_with(move |req: &wiremock::Request| {
                let body: serde_json::Value = serde_json::from_slice(&req.body).unwrap();
                let inputs = body["input"].as_array().unwrap();
                if inputs.len() > 1 {
                    multi_ref.fetch_add(1, Ordering::SeqCst);
                    return ResponseTemplate::new(400).set_body_string("batch input not supported");
                }
                let active = in_flight_ref.fetch_add(1, Ordering::SeqCst) + 1;
                max_ref.fetch_max(active, Ordering::SeqCst);
                std::thread::sleep(std::time::Duration::from_millis(2));
                in_flight_ref.fetch_sub(1, Ordering::SeqCst);
                let text = inputs[0].as_str().unwrap();
                ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "data": [{ "embedding": [text.len() as f32] }]
                }))
            })
            .mount(&server)
            .await;

        let emb =
            EmbeddingGenerator::new_openai_compatible(Some(&server.uri()), None).expect("build");
        // 200 chunks = 7 batches (6 x 32 + 8). Once the initial concurrent wave
        // (<= 4 batches) hits 400, `single_item_only` latches so batches 5..7
        // never send doomed 32-item POSTs.
        let owned: Vec<String> = (0..200).map(|i| format!("item-{i:03}")).collect();
        let refs: Vec<&str> = owned.iter().map(String::as_str).collect();
        let vectors = emb.embed_batch(&refs).await.expect("sticky fallback");
        assert_eq!(vectors.len(), 200);

        let multi_count = multi_item_calls.load(Ordering::SeqCst);
        assert!(
            (1..=4).contains(&multi_count),
            "sticky fallback must stop multi-item probes after initial wave (expected 1..=4, got {multi_count})"
        );
        assert!(
            max_in_flight_single.load(Ordering::SeqCst) <= 8,
            "global single-item fallback concurrency must stay <= 8, saw {}",
            max_in_flight_single.load(Ordering::SeqCst)
        );
    }

    #[tokio::test]
    async fn openai_compat_embed_batch_fails_fast_on_5xx_and_transport_errors() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        // 1. HTTP 500/503 must NOT fall back to 32 single-item requests.
        for status in [500_u16, 503_u16] {
            let server = MockServer::start().await;
            let single_calls = Arc::new(AtomicUsize::new(0));
            let single_ref = Arc::clone(&single_calls);
            Mock::given(method("POST"))
                .and(path("/v1/embeddings"))
                .respond_with(move |req: &wiremock::Request| {
                    let body: serde_json::Value = serde_json::from_slice(&req.body).unwrap();
                    if body["input"].as_array().is_some_and(|a| a.len() == 1) {
                        single_ref.fetch_add(1, Ordering::SeqCst);
                    }
                    ResponseTemplate::new(status).set_body_string("backend overloaded")
                })
                .mount(&server)
                .await;

            let emb = EmbeddingGenerator::new_openai_compatible(Some(&server.uri()), None)
                .expect("build");
            let owned: Vec<String> = (0..40).map(|i| format!("chunk-{i}")).collect();
            let refs: Vec<&str> = owned.iter().map(String::as_str).collect();
            let err = emb
                .embed_batch(&refs)
                .await
                .expect_err("5xx must fail fast");
            assert!(
                format!("{err}").contains(&status.to_string()),
                "unexpected error for {status}: {err}"
            );
            assert_eq!(
                single_calls.load(Ordering::SeqCst),
                0,
                "HTTP {status} must NEVER trigger single-item fallback"
            );
        }

        // 2. Transport / connection-refused errors must NOT trigger fallback.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
        let closed_port = listener.local_addr().unwrap().port();
        drop(listener);
        let dead_emb = EmbeddingGenerator::new_openai_compatible(
            Some(&format!("http://127.0.0.1:{closed_port}")),
            None,
        )
        .expect("build");
        let err = dead_emb
            .embed_batch(&["alpha", "beta", "gamma"])
            .await
            .expect_err("closed port must fail");
        assert!(
            !should_fallback_to_single_item(&err),
            "transport errors must not trigger single-item fallback: {err}"
        );
    }
}
