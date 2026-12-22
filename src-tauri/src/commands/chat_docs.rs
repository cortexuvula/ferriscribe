//! Conversation-scoped document index for chat "chart review" mode.
//!
//! When the user drops more document text than fits in the model's context
//! (e.g. a 300–600 page chart review), stuffing whole documents is
//! impossible. Instead the conversation's documents are indexed ONCE
//! (chunk → embed → store) into a per-conversation in-memory SQLite
//! database, and every question retrieves the most relevant excerpts via
//! the rag crate's hybrid search (vector + BM25 + RRF) which are stuffed
//! into the system prompt as cited excerpts.
//!
//! Lifecycle matches the once-off semantics agreed for chat documents:
//! nothing is persisted, nothing is synced — the index lives in
//! [`AppState::chat_doc_index`] until the conversation is cleared
//! (`chat_clear_documents`), the document set changes (hash-keyed rebuild),
//! or the app exits. All PHI stays in memory.

use std::collections::hash_map::DefaultHasher;
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::hash::{Hash, Hasher};
use std::sync::Arc;

use medical_core::error::{AppError, AppResult, ServiceKind};
use medical_core::types::RemoteEndpoint;
use medical_core::types::rag::{DocumentChunk, RagChunkMetadata, RagResult};
use medical_core::types::settings::AppConfig;
use medical_db::Database;
use medical_rag::bm25::Bm25Search;
use medical_rag::embeddings::EmbeddingGenerator;
use medical_rag::fusion::reciprocal_rank_fusion;
use medical_rag::ingestion::chunk_text;
use medical_rag::vector_store::VectorStore;
use uuid::Uuid;

use crate::state::AppState;

use super::chat::ChatDocumentInput;

/// Total document chars at or below which the full-documents (stuffing)
/// mode is used; above it, retrieval. 96k chars = the frontend's
/// CHAT_DOC_BUDGET_TOKENS (24_000) × its 4-chars/token estimate — keep the
/// two in lockstep or the UI promises chart-review mode while the backend
/// still stuffs (or vice versa).
pub(crate) const STUFFING_CHAR_LIMIT: usize = 96_000;

/// Hard ceiling for retrieval mode. Still finite so a runaway client can't
/// OOM the indexer; ~600 dense pages of OCR text is well under it.
pub(crate) const MAX_RETRIEVAL_CHAR_LIMIT: usize = 5_000_000;

const _: () = assert!(STUFFING_CHAR_LIMIT < MAX_RETRIEVAL_CHAR_LIMIT);

/// Chunk shape — the rag crate's proven defaults (200 words, 50 overlap).
const CHUNK_WORDS: usize = 200;
const CHUNK_OVERLAP: usize = 50;

/// Excerpts cited per question, post-fusion.
const TOP_K: usize = 12;

/// Outcome of a chart-review retrieval call: cited `(document_name, content)`
/// excerpts plus whether retrieval ran in BM25/FTS5-only fallback mode
/// (because semantic embeddings were unavailable at build or query time).
#[derive(Debug, Clone)]
pub(crate) struct RetrievalResult {
    pub excerpts: Vec<(String, String)>,
    pub bm25_only: bool,
}

/// A built conversation index. Cheap to query and cheaply cloneable (`Arc`),
/// expensive to build (one embedding HTTP call per chunk), so it is cached in
/// AppState keyed by the document-set hash. Wrapping the inner state in `Arc`
/// allows `chat_stream` to lock `state.chat_doc_index` ONLY for lookup/swap
/// and release it during both embedding build and query retrieval (P2-25).
#[derive(Clone)]
pub(crate) struct ChatDocIndex(Arc<ChatDocIndexInner>);

struct ChatDocIndexInner {
    key: u64,
    vector: VectorStore,
    bm25: Bm25Search,
    /// document_id → source document name, for citations.
    names: HashMap<Uuid, String>,
    /// The generator used at build time — queries MUST use the same model,
    /// so it travels with the index.
    embeddings: EmbeddingGenerator,
    /// True when embedding generation failed or was unavailable during index
    /// build, so retrieval degrades cleanly to BM25/FTS5 keyword search.
    bm25_only: bool,
}

/// Deterministic key for a document set: same set → same key; any change
/// (including re-OCR of one page) rebuilds.
pub(crate) fn doc_set_key(documents: &[ChatDocumentInput]) -> u64 {
    let mut hasher = DefaultHasher::new();
    for d in documents {
        d.name.hash(&mut hasher);
        d.content.hash(&mut hasher);
    }
    hasher.finish()
}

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
    Ok(EmbeddingGenerator::new_openai_compatible(
        Some(&origin),
        Some(resolve_embedding_model(cfg)),
    )?
    .with_bearer_token(endpoint.bearer.clone()))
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
    Ok(EmbeddingGenerator::new_openai_compatible(
        Some(&origin),
        Some(resolve_embedding_model(cfg)),
    )?
    .with_bearer_token(bound.bearer().map(str::to_owned)))
}

/// Resolve the embedding generator for an active chat dispatch:
/// - Prefers the frozen `bound` provider (zero extra keychain/disk I/O, exact
///   same LAN/Tailscale URL cache and bearer as the chat completion).
/// - Falls back to pairing/config/keychain resolution (offloaded via
///   `spawn_blocking`) when `bound` is `None` (e.g. non-bound mock providers).
pub(crate) async fn embeddings_for_dispatch(
    state: &AppState,
    cfg: &AppConfig,
    bound: Option<&medical_ai_providers::BoundAiProvider>,
) -> AppResult<EmbeddingGenerator> {
    if let Some(bound) = bound {
        return embeddings_for_bound(cfg, bound).await;
    }

    let paired = crate::state::load_paired_connection_offload().await;
    let sharing_bearer = if paired.is_some() {
        crate::state::load_sharing_bearer_offload().await
    } else {
        None
    };

    if let Some(paired) = paired {
        let keys = Arc::clone(&state.keys);
        let cfg_clone = cfg.clone();
        let paired_ep = tokio::task::spawn_blocking(move || {
            let eps =
                super::sharing::owned_paired_endpoints(&paired, sharing_bearer, &cfg_clone, &keys);
            eps.for_provider(&cfg_clone.ai_provider).cloned()
        })
        .await
        .map_err(super::join_err)?;

        if let Some(ep) = paired_ep {
            return embeddings_for_paired_endpoint(cfg, &ep).await;
        }
    }

    let (_, _, slot) = configured_provider_endpoint(cfg);
    let keys = Arc::clone(&state.keys);
    let bearer = tokio::task::spawn_blocking(move || keys.get_key(slot).ok().flatten())
        .await
        .map_err(super::join_err)?;
    embeddings_for_config(cfg, bearer)
}

/// PHI-safe error class for embedding failure logs — never logs response
/// bodies, prompts, or document content.
fn classify_embedding_error(err: &AppError) -> &'static str {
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

/// Common English stopwords filtered out only when falling back from an exact
/// multi-term FTS5 AND query to per-term BM25 RRF fusion.
fn is_bm25_stopword(word: &str) -> bool {
    matches!(
        word,
        "a" | "an"
            | "the"
            | "and"
            | "or"
            | "for"
            | "to"
            | "of"
            | "in"
            | "on"
            | "at"
            | "by"
            | "as"
            | "is"
            | "are"
            | "was"
            | "were"
            | "be"
            | "been"
            | "being"
            | "it"
            | "its"
            | "this"
            | "that"
            | "these"
            | "those"
            | "with"
            | "from"
            | "into"
            | "about"
            | "what"
            | "when"
            | "where"
            | "which"
            | "who"
            | "whom"
            | "why"
            | "how"
            | "have"
            | "has"
            | "had"
            | "do"
            | "does"
            | "did"
            | "can"
            | "could"
            | "would"
            | "should"
            | "will"
            | "not"
            | "but"
            | "if"
            | "then"
            | "than"
            | "there"
            | "their"
            | "they"
            | "them"
            | "his"
            | "her"
            | "he"
            | "she"
            | "we"
            | "our"
            | "you"
            | "your"
            | "any"
            | "all"
            | "some"
            | "more"
            | "most"
            | "also"
            | "before"
            | "after"
            | "please"
            | "tell"
            | "show"
            | "give"
    )
}

/// Extract bounded distinctive query tokens for per-term BM25 fallback when an
/// implicit-AND natural-language FTS5 query matches no single chunk.
///
/// Prioritizes the trailing latest user question lines (non-`[user]` /
/// `[assistant]` lines) FIRST so Turn 2+ questions are never dropped when
/// prior-turn context would otherwise exhaust `MAX_TERMS`, then backfills any
/// remaining budget from prior-turn `[user]` / `[assistant]` anchor lines.
fn extract_bm25_fallback_terms(query: &str) -> Vec<String> {
    const MAX_TERMS: usize = 16;
    let mut seen = HashSet::new();
    let mut terms = Vec::new();

    let mut push_tokens = |text: &str| {
        for raw in text.split(|c: char| !c.is_alphanumeric() && c != '-') {
            let trimmed = raw.trim_matches('-');
            if trimmed.len() < 2 {
                continue;
            }
            let lower = trimmed.to_ascii_lowercase();
            if is_bm25_stopword(&lower) {
                continue;
            }
            if seen.insert(lower.clone()) {
                terms.push(lower);
                if terms.len() >= MAX_TERMS {
                    return true;
                }
            }
        }
        false
    };

    let mut prior_lines: Vec<&str> = Vec::new();
    let mut current_lines: Vec<&str> = Vec::new();
    for line in query.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed
            .strip_prefix("[user]")
            .or_else(|| trimmed.strip_prefix("[assistant]"))
        {
            prior_lines.push(rest);
        } else {
            current_lines.push(trimmed);
        }
    }

    // Pass 1: latest user question lines first.
    for line in current_lines {
        if push_tokens(line) {
            return terms;
        }
    }

    // Pass 2: backfill remaining budget from prior-turn context (newest-first
    // so the most recent assistant answer's entity anchors come before older
    // turns).
    for line in prior_lines.into_iter().rev() {
        if push_tokens(line) {
            return terms;
        }
    }

    terms
}

/// Run FTS5 BM25 search with a natural-language term-fusion fallback.
///
/// `VectorsRepo::search_fts` wraps every whitespace token as an implicit AND,
/// which works great for single terms and exact multi-word phrases, but returns
/// 0 rows for natural-language questions like `"What was the patient's HbA1c?"`
/// (where `"what"` is absent from the chart). When the exact AND query returns
/// empty, we query individual distinctive tokens and combine them via RRF so
/// chunks matching the most clinical keywords rank highest.
fn search_bm25_with_term_fallback(
    bm25: &Bm25Search,
    query: &str,
    limit: usize,
) -> Result<Vec<RagResult>, medical_rag::RagError> {
    let direct = bm25.search(query, limit)?;
    if !direct.is_empty() {
        return Ok(direct);
    }

    let terms = extract_bm25_fallback_terms(query);
    if terms.is_empty() {
        return Ok(Vec::new());
    }

    let mut hit_lists = Vec::new();
    for term in &terms {
        let hits = bm25.search(term, limit)?;
        if !hits.is_empty() {
            hit_lists.push(hits);
        }
    }

    match hit_lists.len() {
        0 => Ok(Vec::new()),
        1 => Ok(hit_lists.into_iter().next().unwrap_or_default()),
        _ => {
            let mut fused = reciprocal_rank_fusion(&hit_lists, 60.0);
            fused.truncate(limit);
            Ok(fused)
        }
    }
}

impl ChatDocIndex {
    /// Build the index:
    /// 1. Chunk all documents and populate SQLite + FTS5 *first* inside
    ///    `tokio::task::spawn_blocking` (no sync SQLite I/O on async workers).
    /// 2. Attempt batch embedding generation; if embeddings succeed, upsert
    ///    vectors onto the existing chunks inside `spawn_blocking`.
    /// 3. If embeddings are unavailable or fail (e.g. `nomic-embed-text` not
    ///    pulled, auth/server error, redirect refused), log a PHI-safe `warn!`
    ///    and degrade cleanly to BM25/FTS5-only retrieval (`bm25_only = true`).
    pub(crate) async fn build(
        documents: &[ChatDocumentInput],
        embeddings: EmbeddingGenerator,
    ) -> AppResult<Self> {
        let key = doc_set_key(documents);
        let display_names = dedupe_names(documents);
        let mut names = HashMap::new();
        let mut chunks: Vec<DocumentChunk> = Vec::new();

        for (doc, doc_name) in documents.iter().zip(&display_names) {
            let doc_name = doc_name.clone();
            let text_chunks = chunk_text(&doc.content, CHUNK_WORDS, CHUNK_OVERLAP);
            if text_chunks.is_empty() {
                continue;
            }
            // Deterministic id per (deduped) name → stable citation mapping
            // across rebuilds of the same set.
            let document_id = Uuid::new_v5(&Uuid::NAMESPACE_URL, doc_name.as_bytes());
            names.insert(document_id, doc_name.clone());
            let total = text_chunks.len() as u32;

            for (i, text) in text_chunks.into_iter().enumerate() {
                chunks.push(DocumentChunk {
                    id: Uuid::new_v4(),
                    document_id,
                    content: text,
                    embedding: Vec::new(),
                    chunk_index: i as u32,
                    metadata: RagChunkMetadata {
                        document_title: Some(doc_name.clone()),
                        chunk_index: i as u32,
                        total_chunks: total,
                        page_number: None,
                    },
                });
            }
        }

        // Phase 1: open in-memory SQLite and populate FTS5 chunks BEFORE any
        // embedding HTTP calls, entirely off the Tokio async runtime.
        let initial_chunks = chunks.clone();
        let (vector, bm25) = tokio::task::spawn_blocking(move || -> AppResult<_> {
            let db = Arc::new(
                Database::open_in_memory()
                    .map_err(|e| AppError::Other(format!("chat doc index db: {e}")))?,
            );
            let vector = VectorStore::new(Arc::clone(&db));
            let bm25 = Bm25Search::new(Arc::clone(&db));
            vector
                .store_chunks(&initial_chunks)
                .map_err(|e| AppError::Other(format!("chat doc index store: {e}")))?;
            Ok((vector, bm25))
        })
        .await
        .map_err(super::join_err)??;

        let total_chunks = chunks.len();
        if total_chunks == 0 {
            return Ok(Self(Arc::new(ChatDocIndexInner {
                key,
                vector,
                bm25,
                names,
                embeddings,
                bm25_only: false,
            })));
        }

        // Phase 2: attempt embedding generation. Any failure degrades to
        // BM25/FTS5-only retrieval rather than failing chart review.
        let refs: Vec<&str> = chunks.iter().map(|c| c.content.as_str()).collect();
        let bm25_only = match embeddings.embed_batch(&refs).await {
            Ok(vectors) if vectors.len() == total_chunks && !vectors.iter().any(Vec::is_empty) => {
                for (chunk, vec) in chunks.iter_mut().zip(vectors) {
                    chunk.embedding = vec;
                }
                let vector_for_upsert = vector.clone();
                tokio::task::spawn_blocking(move || -> AppResult<()> {
                    vector_for_upsert
                        .store_chunks(&chunks)
                        .map_err(|e| AppError::Other(format!("chat doc index store: {e}")))?;
                    Ok(())
                })
                .await
                .map_err(super::join_err)??;
                false
            }
            Ok(_) => {
                tracing::warn!(
                    host = %embeddings.host(),
                    model = %embeddings.model(),
                    chunk_count = total_chunks,
                    error_class = "invalid_embedding_response",
                    "Chart review embeddings returned empty/mismatched vectors; falling back to BM25/FTS5 keyword retrieval"
                );
                true
            }
            Err(err) => {
                tracing::warn!(
                    host = %embeddings.host(),
                    model = %embeddings.model(),
                    chunk_count = total_chunks,
                    error_class = classify_embedding_error(&err),
                    "Chart review embeddings unavailable; falling back to BM25/FTS5 keyword retrieval"
                );
                true
            }
        };

        Ok(Self(Arc::new(ChatDocIndexInner {
            key,
            vector,
            bm25,
            names,
            embeddings,
            bm25_only,
        })))
    }

    /// Whether this index was degraded to BM25/FTS5-only retrieval because
    /// semantic embeddings were unavailable at build time.
    pub(crate) fn is_bm25_only(&self) -> bool {
        self.0.bm25_only
    }

    /// Whether this cached index can be reused for `documents` under the
    /// current effective `embeddings` endpoint (`host`, `model`, auth presence).
    ///
    /// Returns `false` (triggering a rebuild) when:
    /// - the document set changed,
    /// - the effective embedding `(host, model)` or bearer-token presence changed, or
    /// - the cached index previously degraded to `bm25_only`, so pulling the
    ///   embedding model or updating settings recovers to hybrid retrieval.
    pub(crate) fn matches(
        &self,
        documents: &[ChatDocumentInput],
        embeddings: &EmbeddingGenerator,
    ) -> bool {
        !self.0.bm25_only
            && self.0.key == doc_set_key(documents)
            && self.0.embeddings.host() == embeddings.host()
            && self.0.embeddings.model() == embeddings.model()
            && self.0.embeddings.has_bearer_token() == embeddings.has_bearer_token()
    }

    fn map_hits(&self, hits: Vec<RagResult>) -> Vec<(String, String)> {
        hits.into_iter()
            .take(TOP_K)
            .map(|r| {
                let name = self
                    .0
                    .names
                    .get(&r.document_id)
                    .cloned()
                    .unwrap_or_else(|| "document".to_string());
                (name, r.content)
            })
            .collect()
    }

    /// Retrieve the most relevant excerpts for one question.
    ///
    /// Runs hybrid (vector + BM25 + RRF) when embeddings are available, or
    /// BM25/FTS5-only when the index degraded at build time or query embedding
    /// fails. All SQLite queries run inside `tokio::task::spawn_blocking`.
    pub(crate) async fn retrieve(&self, question: &str) -> AppResult<RetrievalResult> {
        let query_vec = if self.is_bm25_only() {
            None
        } else {
            match self.0.embeddings.embed(question).await {
                Ok(vec) if !vec.is_empty() => Some(vec),
                Ok(_) => {
                    tracing::warn!(
                        host = %self.0.embeddings.host(),
                        model = %self.0.embeddings.model(),
                        error_class = "empty_query_embedding",
                        "Chart review query embedding was empty; falling back to BM25/FTS5 keyword retrieval"
                    );
                    None
                }
                Err(err) => {
                    tracing::warn!(
                        host = %self.0.embeddings.host(),
                        model = %self.0.embeddings.model(),
                        error_class = classify_embedding_error(&err),
                        "Chart review query embedding failed; falling back to BM25/FTS5 keyword retrieval"
                    );
                    None
                }
            }
        };

        let bm25 = self.0.bm25.clone();
        let question_owned = question.to_owned();

        match query_vec {
            Some(qvec) => {
                let vector = self.0.vector.clone();
                let (vector_hits, bm25_hits) =
                    tokio::task::spawn_blocking(move || -> AppResult<_> {
                        let vector_hits = vector
                            .search(&qvec, TOP_K * 2, 0.3)
                            .map_err(|e| AppError::Other(format!("chat doc vector search: {e}")))?;
                        let bm25_hits =
                            search_bm25_with_term_fallback(&bm25, &question_owned, TOP_K * 2)
                                .map_err(|e| {
                                    AppError::Other(format!("chat doc bm25 search: {e}"))
                                })?;
                        Ok((vector_hits, bm25_hits))
                    })
                    .await
                    .map_err(super::join_err)??;

                let fused = reciprocal_rank_fusion(&[vector_hits, bm25_hits], 60.0);
                Ok(RetrievalResult {
                    excerpts: self.map_hits(fused),
                    bm25_only: false,
                })
            }
            None => {
                let bm25_hits = tokio::task::spawn_blocking(move || -> AppResult<_> {
                    search_bm25_with_term_fallback(&bm25, &question_owned, TOP_K)
                        .map_err(|e| AppError::Other(format!("chat doc bm25 search: {e}")))
                })
                .await
                .map_err(super::join_err)??;

                Ok(RetrievalResult {
                    excerpts: self.map_hits(bm25_hits),
                    bm25_only: true,
                })
            }
        }
    }
}

/// Lock-free, cancel-aware chart-review retrieval (P2-25):
/// - Locks `cache` ONLY to check/clone an existing matching index and to swap
///   in a newly built index — NEVER across `ChatDocIndex::build` or
///   `ChatDocIndex::retrieve`, so `chat_clear_documents` and superseding
///   streams never block behind a multi-hundred-page embedding pass.
/// - Races endpoint resolution, `build`, and `retrieve` against
///   `cancel.cancelled()` so cancelling or superseding a turn immediately
///   aborts in-flight embedding HTTP work and returns `Ok(None)` without
///   installing a stale index.
pub(crate) async fn retrieve_excerpts_cancellable<F, Fut>(
    cache: &tokio::sync::Mutex<Option<ChatDocIndex>>,
    documents: &[ChatDocumentInput],
    query: &str,
    make_embeddings: F,
    cancel: &tokio_util::sync::CancellationToken,
) -> AppResult<Option<RetrievalResult>>
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = AppResult<EmbeddingGenerator>>,
{
    if cancel.is_cancelled() {
        return Ok(None);
    }

    // 1. Resolve the effective embedding target FIRST (without holding `cache`,
    //    racing cancellation) so cache matching checks the live `(host, model)`
    //    and auth configuration against the cached index.
    let embeddings = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Ok(None),
        res = make_embeddings() => res?,
    };

    // 2. Short lock: check for a matching cached index and clone its Arc handle.
    let cached = {
        let slot = cache.lock().await;
        slot.as_ref()
            .filter(|i| i.matches(documents, &embeddings))
            .cloned()
    };

    // 3. On cache miss (new docs, changed embedding host/model/auth, or
    //    retrying a previously degraded `bm25_only` index), build WITHOUT
    //    holding `cache`, racing cancellation.
    let index = match cached {
        Some(existing) => existing,
        None => {
            let built = tokio::select! {
                biased;
                _ = cancel.cancelled() => return Ok(None),
                res = ChatDocIndex::build(documents, embeddings) => res?,
            };
            if cancel.is_cancelled() {
                return Ok(None);
            }
            let mut slot = cache.lock().await;
            *slot = Some(built.clone());
            built
        }
    };

    // 4. Retrieve WITHOUT holding `cache`, racing cancellation.
    let retrieval = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Ok(None),
        res = index.retrieve(query) => res?,
    };
    if cancel.is_cancelled() {
        return Ok(None);
    }
    Ok(Some(retrieval))
}

/// Compose the retrieval query for chart-review mode.
///
/// The LATEST user question alone loses conversational referents — "and the
/// trend before that?" retrieves nothing useful. Prepending a slice of the
/// preceding turn (the prior question + the head of the prior answer)
/// restores the anchor terms, which the prior answer almost always
/// contains. Pure; unit-tested. Empty result = no user question at all.
pub(crate) fn compose_retrieval_query(messages: &[super::chat::ChatMessageInput]) -> String {
    /// Head of the previous question kept as context.
    const PRIOR_QUESTION_CAP: usize = 300;
    /// Head of the previous answer kept as context (answers carry the
    /// entity anchors a follow-up refers to).
    const PRIOR_ANSWER_CAP: usize = 500;
    /// Total query cap — comfortably inside embedding-model context
    /// windows (nomic-embed-text: 8k tokens).
    const QUERY_CAP: usize = 2_000;

    let Some(last_pos) = messages.iter().rposition(|m| m.role == "user") else {
        return String::new();
    };
    let last_question = messages[last_pos].content.trim();
    if last_question.is_empty() {
        return String::new();
    }

    // One preceding turn (newest answer + newest question before it),
    // collected newest-first then restored to chronological order.
    let mut parts: Vec<String> = Vec::new();
    for m in messages[..last_pos].iter().rev() {
        if parts.len() >= 2 {
            break;
        }
        let (label, cap) = match m.role.as_str() {
            "assistant" => ("assistant", PRIOR_ANSWER_CAP),
            "user" => ("user", PRIOR_QUESTION_CAP),
            _ => continue,
        };
        let text = m.content.trim();
        if text.is_empty() {
            continue;
        }
        // Flatten internal newlines so prior-turn snippets stay strictly on
        // their `[user]` / `[assistant]` prefixed line (never mistaken for the
        // trailing latest user question by `extract_bm25_fallback_terms`).
        let snippet: String = text
            .chars()
            .take(cap)
            .map(|c| if c == '\r' || c == '\n' { ' ' } else { c })
            .collect();
        parts.push(format!("[{label}] {snippet}"));
    }
    parts.reverse();

    let mut query = parts.join("\n");
    if !query.is_empty() {
        query.push('\n');
    }
    query.push_str(last_question);
    query.chars().take(QUERY_CAP).collect()
}

/// Deduplicate display names: two files both named "scan.pdf" would
/// otherwise collapse into one UUIDv5 citation identity. Later duplicates
/// get a " (2)" suffix (originals keep their exact name).
pub(crate) fn dedupe_names(documents: &[ChatDocumentInput]) -> Vec<String> {
    let mut seen: HashMap<String, usize> = HashMap::new();
    documents
        .iter()
        .map(|d| {
            let count = seen.entry(d.name.clone()).or_insert(0);
            *count += 1;
            if *count == 1 {
                d.name.clone()
            } else {
                format!("{} ({})", d.name, count)
            }
        })
        .collect()
}

/// Compose the excerpt section appended to the grounding prompt in
/// retrieval mode. Pure — unit-tested.
#[cfg(test)]
pub(crate) fn build_excerpt_section(excerpts: &[(String, String)]) -> String {
    build_excerpt_section_with_mode(excerpts, false)
}

/// Compose the excerpt section appended to the grounding prompt in retrieval
/// mode, appending a non-fatal notice when semantic embeddings were unavailable
/// and retrieval degraded to BM25/FTS5 keyword search.
pub(crate) fn build_excerpt_section_with_mode(
    excerpts: &[(String, String)],
    bm25_only: bool,
) -> String {
    let mut section = String::from(
        "\n\n## Relevant document excerpts\n\n\
         The user's documents are too large to include whole. Below are the \
         excerpts most relevant to their latest question, retrieved by search. \
         Ground the answer in these excerpts and cite the document name. If they \
         do not contain the answer, say so plainly — never guess at unretrieved \
         content.",
    );
    if bm25_only {
        section.push_str(
            " Note: Semantic embeddings were unavailable for this chart index, \
             so these excerpts were retrieved via keyword (BM25) search only.",
        );
    }
    section.push_str("\n\n");
    for (i, (name, content)) in excerpts.iter().enumerate() {
        section.push_str(&format!(
            "--- Excerpt {} — document: {} ---\n{}\n\n",
            i + 1,
            name,
            content
        ));
    }
    section
}

/// Drop the conversation document index (chart-review mode teardown).
/// Called when the chat is cleared; the frontend treats it as best-effort.
/// Nothing else persists, so this is the entire lifecycle.
#[tauri::command]
pub async fn chat_clear_documents(
    state: tauri::State<'_, crate::state::AppState>,
) -> AppResult<()> {
    *state.chat_doc_index.lock().await = None;
    Ok(())
}

/// Total document chars (name + content), the mode-decision input.
pub(crate) fn documents_total_chars(documents: &[ChatDocumentInput]) -> usize {
    documents
        .iter()
        .map(|d| d.name.len() + d.content.len())
        .sum()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn doc(name: &str, content: &str) -> ChatDocumentInput {
        ChatDocumentInput {
            name: name.into(),
            content: content.into(),
        }
    }

    fn msg(role: &str, content: &str) -> super::super::chat::ChatMessageInput {
        super::super::chat::ChatMessageInput {
            role: role.into(),
            content: content.into(),
        }
    }

    #[test]
    fn retrieval_query_carries_prior_turn_anchors_into_follow_ups() {
        let messages = vec![
            msg("user", "What was his latest creatinine?"),
            msg(
                "assistant",
                "The most recent creatinine (2024-03-12) was 112 umol/L.",
            ),
            msg("user", "and the trend before that?"),
        ];
        let q = compose_retrieval_query(&messages);
        // The follow-up keeps its own words AND regains the referent.
        assert!(q.contains("and the trend before that?"), "{q}");
        assert!(q.contains("creatinine"), "anchor from prior answer: {q}");
        assert!(q.contains("[user] What was his latest creatinine?"));
    }

    #[test]
    fn retrieval_query_is_bare_question_when_no_history() {
        let q = compose_retrieval_query(&[msg("user", "lipid history?")]);
        assert_eq!(q, "lipid history?");
    }

    #[test]
    fn retrieval_query_caps_oversized_context() {
        let messages = vec![
            msg("assistant", &"x".repeat(40_000)),
            msg("user", &"y".repeat(40_000)),
            msg("assistant", &"z".repeat(40_000)),
            msg("user", "current question"),
        ];
        let q = compose_retrieval_query(&messages);
        assert!(q.chars().count() <= 2_000, "cap respected");
        assert!(
            q.ends_with("current question"),
            "latest question survives: {q}"
        );
    }

    #[test]
    fn retrieval_query_empty_without_a_user_message() {
        assert_eq!(compose_retrieval_query(&[msg("assistant", "hi")]), "");
    }

    #[test]
    fn duplicate_document_names_get_distinct_citation_names() {
        let names = dedupe_names(&[
            doc("scan.pdf", "first"),
            doc("other.pdf", "x"),
            doc("scan.pdf", "second"),
            doc("scan.pdf", "third"),
        ]);
        assert_eq!(
            names,
            vec![
                "scan.pdf".to_string(),
                "other.pdf".to_string(),
                "scan.pdf (2)".to_string(),
                "scan.pdf (3)".to_string(),
            ]
        );
    }

    #[test]
    fn doc_set_key_is_stable_and_sensitive() {
        let a = vec![doc("a.pdf", "one"), doc("b.pdf", "two")];
        let same = vec![doc("a.pdf", "one"), doc("b.pdf", "two")];
        assert_eq!(doc_set_key(&a), doc_set_key(&same));
        let reordered = vec![doc("b.pdf", "two"), doc("a.pdf", "one")];
        assert_ne!(doc_set_key(&a), doc_set_key(&reordered), "order matters");
        let changed = vec![doc("a.pdf", "one!"), doc("b.pdf", "two")];
        assert_ne!(doc_set_key(&a), doc_set_key(&changed));
    }

    #[test]
    fn excerpt_section_numbers_and_cites_documents() {
        let section = build_excerpt_section(&[
            ("consult.pdf".into(), "Cardiology text".into()),
            ("labs.pdf".into(), "LDL 3.2".into()),
        ]);
        assert!(section.contains("## Relevant document excerpts"));
        assert!(section.contains("--- Excerpt 1 — document: consult.pdf ---"));
        assert!(section.contains("Cardiology text"));
        assert!(section.contains("--- Excerpt 2 — document: labs.pdf ---"));
        assert!(section.contains("never guess"));
        assert!(!section.contains("BM25"));
    }

    #[test]
    fn excerpt_section_notes_bm25_fallback_when_degraded() {
        let section =
            build_excerpt_section_with_mode(&[("labs.pdf".into(), "HbA1c 7.1".into())], true);
        assert!(section.contains("keyword (BM25) search only"));
        assert!(section.contains("--- Excerpt 1 — document: labs.pdf ---"));
    }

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

    /// End-to-end index + retrieval over a wiremock embeddings server:
    /// proves chunk→store(FTS5)→embed→upsert→hybrid-search→citation mapping
    /// works without any real model. The server returns the same vector for
    /// every input, so ranking is driven by BM25.
    #[tokio::test]
    async fn index_build_and_retrieve_maps_excerpts_to_document_names() {
        use wiremock::matchers::{body_partial_json, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/embeddings"))
            .and(body_partial_json(
                serde_json::json!({ "model": "nomic-embed-text" }),
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "data": [{ "embedding": [1.0, 0.0] }]
            })))
            .mount(&server)
            .await;

        let emb = EmbeddingGenerator::new_openai_compatible(Some(&server.uri()), None)
            .expect("generator");
        let big = "word ".repeat(400); // forces multiple chunks
        let index = ChatDocIndex::build(
            &[
                doc("cardiology.pdf", &format!("{big}echo shows ef 45 percent")),
                doc("labs.pdf", &format!("{big}ldl 3.2 hba1c 7.1")),
            ],
            emb,
        )
        .await
        .expect("index builds");
        assert!(!index.is_bm25_only(), "embeddings succeeded");

        // The BM25 half of hybrid search keys on distinctive terms.
        let result = index.retrieve("hba1c").await.expect("retrieve");
        assert!(!result.bm25_only);
        assert!(!result.excerpts.is_empty(), "must find something");
        assert!(
            result
                .excerpts
                .iter()
                .any(|(name, content)| name == "labs.pdf" && content.contains("hba1c")),
            "excerpt must map to the right document: {:?}",
            result.excerpts
        );
    }

    /// Regression: when `nomic-embed-text` is not pulled (404) or embeddings
    /// fail, Chart Review MUST NOT fail — SQLite FTS5 is populated first and
    /// retrieval degrades cleanly to BM25-only search, handling both single
    /// keywords and natural-language clinical questions.
    #[tokio::test]
    async fn build_degrades_to_bm25_only_when_embeddings_fail() {
        use wiremock::matchers::{body_partial_json, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        // Because the index degrades to bm25_only on build failure, subsequent
        // retrieve() queries must NEVER hit the embeddings endpoint.
        Mock::given(method("POST"))
            .and(path("/v1/embeddings"))
            .and(body_partial_json(serde_json::json!({ "input": ["hba1c"] })))
            .respond_with(ResponseTemplate::new(404))
            .expect(0)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/v1/embeddings"))
            .and(body_partial_json(serde_json::json!({
                "input": ["What was the patient's latest HbA1c and creatinine?"]
            })))
            .respond_with(ResponseTemplate::new(404))
            .expect(0)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/v1/embeddings"))
            .respond_with(ResponseTemplate::new(404).set_body_string("model not found"))
            .mount(&server)
            .await;

        let emb = EmbeddingGenerator::new_openai_compatible(Some(&server.uri()), None)
            .expect("generator");
        let big = "routine clinical note filler ".repeat(120);
        let index = ChatDocIndex::build(
            &[
                doc(
                    "cardiology.pdf",
                    &format!(
                        "{big}transthoracic echocardiogram shows ejection fraction 45 percent"
                    ),
                ),
                doc(
                    "labs.pdf",
                    &format!("{big}fasting panel ldl 3.2 hba1c 7.1 creatinine 112"),
                ),
            ],
            emb,
        )
        .await
        .expect("build must succeed in BM25-only fallback mode");

        assert!(index.is_bm25_only(), "index must record bm25_only = true");

        // Single-keyword retrieval
        let kw = index.retrieve("hba1c").await.expect("bm25 keyword search");
        assert!(kw.bm25_only);
        assert!(
            kw.excerpts
                .iter()
                .any(|(name, content)| name == "labs.pdf" && content.contains("hba1c")),
            "BM25 must find labs.pdf excerpt: {:?}",
            kw.excerpts
        );

        // Natural-language question retrieval (exercises per-term RRF fallback)
        let nl = index
            .retrieve("What was the patient's latest HbA1c and creatinine?")
            .await
            .expect("bm25 natural-language search");
        assert!(nl.bm25_only);
        assert!(
            nl.excerpts
                .iter()
                .any(|(name, content)| name == "labs.pdf" && content.contains("creatinine")),
            "BM25 fallback must match natural-language question: {:?}",
            nl.excerpts
        );

        server.verify().await;
    }

    /// Redirect refusal during build degrades gracefully to BM25-only while
    /// never contacting the redirect target or leaking bearer credentials.
    #[tokio::test]
    async fn build_refuses_redirect_and_degrades_to_bm25_only() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let redirector = MockServer::start().await;
        let evil = MockServer::start().await;

        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200))
            .expect(0)
            .mount(&evil)
            .await;

        Mock::given(method("POST"))
            .and(path("/v1/embeddings"))
            .respond_with(
                ResponseTemplate::new(307)
                    .insert_header("location", format!("{}/v1/embeddings", evil.uri())),
            )
            .mount(&redirector)
            .await;

        let emb = EmbeddingGenerator::new_openai_compatible(Some(&redirector.uri()), None)
            .expect("generator")
            .with_bearer_token(Some("secret-bearer".into()));

        let index = ChatDocIndex::build(
            &[doc(
                "consult.pdf",
                "neurology consult notes persistent migraine",
            )],
            emb,
        )
        .await
        .expect("redirect refusal must degrade to BM25-only");

        assert!(index.is_bm25_only());
        let res = index.retrieve("migraine").await.expect("bm25 retrieve");
        assert!(res.bm25_only);
        assert_eq!(res.excerpts.len(), 1);
        assert_eq!(res.excerpts[0].0, "consult.pdf");
        evil.verify().await;
    }

    /// If build succeeds with embeddings but a subsequent query's embedding
    /// fails transiently, retrieve() still returns relevant BM25 excerpts with
    /// `bm25_only = true` instead of failing the turn.
    #[tokio::test]
    async fn retrieve_degrades_to_bm25_only_when_query_embedding_fails() {
        use wiremock::matchers::{body_partial_json, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        // Build chunk succeeds
        Mock::given(method("POST"))
            .and(path("/v1/embeddings"))
            .and(body_partial_json(serde_json::json!({
                "input": ["cardiology consult notes atrial fibrillation"]
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "data": [{ "embedding": [1.0, 0.0] }]
            })))
            .mount(&server)
            .await;
        // Query embedding fails with 500
        Mock::given(method("POST"))
            .and(path("/v1/embeddings"))
            .and(body_partial_json(serde_json::json!({
                "input": ["fibrillation"]
            })))
            .respond_with(ResponseTemplate::new(500).set_body_string("server busy"))
            .mount(&server)
            .await;

        let emb = EmbeddingGenerator::new_openai_compatible(Some(&server.uri()), None)
            .expect("generator");
        let index = ChatDocIndex::build(
            &[doc(
                "cardio.pdf",
                "cardiology consult notes atrial fibrillation",
            )],
            emb,
        )
        .await
        .expect("build");
        assert!(!index.is_bm25_only());

        let res = index
            .retrieve("fibrillation")
            .await
            .expect("query failure degrades to BM25");
        assert!(res.bm25_only);
        assert_eq!(res.excerpts.len(), 1);
        assert_eq!(res.excerpts[0].0, "cardio.pdf");
    }

    /// P2-25 regression: while `retrieve_excerpts_cancellable` is running an
    /// embedding build, `chat_doc_index` MUST NOT be locked (so
    /// `chat_clear_documents` / superseding streams never block), and
    /// cancelling the token must abort the build immediately without waiting
    /// for the slow embedding server.
    #[tokio::test]
    async fn retrieve_excerpts_releases_cache_lock_during_build_and_honors_cancel() {
        use std::time::{Duration, Instant};
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        // Delay embedding response for 20 seconds to simulate a large chart drop.
        Mock::given(method("POST"))
            .and(path("/v1/embeddings"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_delay(Duration::from_secs(20))
                    .set_body_json(serde_json::json!({
                        "data": [{ "embedding": [1.0, 0.0] }]
                    })),
            )
            .mount(&server)
            .await;

        let cache = Arc::new(tokio::sync::Mutex::new(None::<ChatDocIndex>));
        let cancel = tokio_util::sync::CancellationToken::new();
        let docs = vec![doc("huge.pdf", &"clinical note ".repeat(300))];

        let cache_for_task = Arc::clone(&cache);
        let cancel_for_task = cancel.clone();
        let uri = server.uri();
        let handle = tokio::spawn(async move {
            retrieve_excerpts_cancellable(
                &cache_for_task,
                &docs,
                "medications?",
                move || async move { EmbeddingGenerator::new_openai_compatible(Some(&uri), None) },
                &cancel_for_task,
            )
            .await
        });

        // Wait until the build task has actually issued its HTTP embedding call
        // (up to 5s under heavy parallel test CPU contention).
        let wait_deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < wait_deadline {
            if server
                .received_requests()
                .await
                .is_some_and(|r| !r.is_empty())
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }

        // Cache mutex must be free while build is in flight (chat_clear_documents unblocked).
        assert!(
            cache.try_lock().is_ok(),
            "chat_doc_index mutex must NOT be held across ChatDocIndex::build"
        );

        // Cancel mid-build — must return Ok(None) promptly, well under the 20s delay.
        let cancel_start = Instant::now();
        cancel.cancel();
        let res = handle
            .await
            .unwrap()
            .expect("cancelled build returns Ok(None)");
        assert!(res.is_none(), "cancelled retrieval must return Ok(None)");
        assert!(
            cancel_start.elapsed() < Duration::from_secs(2),
            "cancellation must abort build immediately, took {:?}",
            cancel_start.elapsed()
        );
        assert!(
            cache.lock().await.is_none(),
            "cancelled build must not install a partial/stale index"
        );
    }

    /// Regression (#87.2): on Turn 2+, `compose_retrieval_query` prepends the
    /// prior `[user]` / `[assistant]` turn before the latest question.
    /// `extract_bm25_fallback_terms` MUST extract the latest user question's
    /// terms FIRST so a long prior turn never consumes `MAX_TERMS = 16` and
    /// drops the clinician's current question, while still backfilling prior
    /// anchors for short follow-ups.
    #[tokio::test]
    async fn bm25_fallback_prioritizes_latest_question_on_turn_2_and_backfills_referents() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let messages = vec![
            msg(
                "user",
                "Summarize the cardiology workup including echocardiogram stress test holter monitor lipid panel blood pressure",
            ),
            msg(
                "assistant",
                "Cardiology summary:\nEjection fraction 45 percent, mild mitral regurgitation, normal sinus rhythm, elevated cholesterol, hyperlipidemia, hypertension managed with metoprolol, atorvastatin, and lisinopril.",
            ),
            msg("user", "What is current TSH and levothyroxine dose?"),
        ];
        let query = compose_retrieval_query(&messages);
        let terms = extract_bm25_fallback_terms(&query);
        assert!(terms.len() <= 16, "respects MAX_TERMS: {terms:?}");
        assert!(
            terms.contains(&"tsh".to_string()) && terms.contains(&"levothyroxine".to_string()),
            "latest Turn 2 clinical keywords must survive: {terms:?}"
        );
        // Latest-question terms must appear BEFORE prior-turn backfill terms.
        let tsh_pos = terms.iter().position(|t| t == "tsh").unwrap();
        let levo_pos = terms.iter().position(|t| t == "levothyroxine").unwrap();
        assert!(
            tsh_pos < 4 && levo_pos < 4,
            "current question terms must lead: {terms:?}"
        );

        // Short follow-up still backfills anchor terms from the prior turn.
        let followup_messages = vec![
            msg("user", "What was his latest creatinine?"),
            msg(
                "assistant",
                "The most recent creatinine (2024-03-12) was 112 umol/L.",
            ),
            msg("user", "and the trend before that?"),
        ];
        let followup_q = compose_retrieval_query(&followup_messages);
        let followup_terms = extract_bm25_fallback_terms(&followup_q);
        assert!(
            followup_terms.contains(&"trend".to_string())
                && followup_terms.contains(&"creatinine".to_string()),
            "anaphoric follow-up must keep its own words AND backfill prior anchors: {followup_terms:?}"
        );

        // End-to-end BM25-only retrieval on Turn 2 topic switch actually returns
        // the thyroid chunk instead of cardiology chunks.
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/embeddings"))
            .respond_with(ResponseTemplate::new(404))
            .mount(&server)
            .await;

        let emb = EmbeddingGenerator::new_openai_compatible(Some(&server.uri()), None)
            .expect("generator");
        let filler = "routine clinic visit follow up notes ".repeat(90);
        let index = ChatDocIndex::build(
            &[
                doc(
                    "cardiology.pdf",
                    &format!(
                        "{filler}echocardiogram ejection fraction 45 percent metoprolol atorvastatin lisinopril"
                    ),
                ),
                doc(
                    "endocrine.pdf",
                    &format!("{filler}thyroid panel TSH 6.8 mIU/L increase levothyroxine dose to 75 mcg daily"),
                ),
            ],
            emb,
        )
        .await
        .expect("bm25 build");
        assert!(index.is_bm25_only());

        let retrieval = index.retrieve(&query).await.expect("turn 2 retrieve");
        assert!(
            retrieval
                .excerpts
                .iter()
                .any(|(name, text)| name == "endocrine.pdf" && text.contains("levothyroxine")),
            "Turn 2 BM25 retrieval must retrieve endocrine.pdf: {:?}",
            retrieval.excerpts
        );
    }

    /// Regression (#87.8): `ChatDocIndex::matches` and `retrieve_excerpts_cancellable`
    /// must invalidate when `(host, model)` or bearer presence changes, AND must
    /// retry/rebuild a previously `bm25_only` index so pulling the model or
    /// switching embedding settings recovers to full hybrid retrieval.
    #[tokio::test]
    async fn cache_invalidates_on_embedding_settings_change_and_recovers_from_bm25_only() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use wiremock::matchers::{body_partial_json, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let failing_server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/embeddings"))
            .respond_with(ResponseTemplate::new(404).set_body_string("model not found"))
            .mount(&failing_server)
            .await;

        let healthy_server_a = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/embeddings"))
            .and(body_partial_json(
                serde_json::json!({ "model": "nomic-embed-text" }),
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "data": [{ "embedding": [1.0, 0.0] }]
            })))
            .mount(&healthy_server_a)
            .await;

        let healthy_server_b = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/embeddings"))
            .and(body_partial_json(serde_json::json!({ "model": "bge-m3" })))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "data": [{ "embedding": [0.0, 1.0] }]
            })))
            .mount(&healthy_server_b)
            .await;

        let cache = tokio::sync::Mutex::new(None::<ChatDocIndex>);
        let cancel = tokio_util::sync::CancellationToken::new();
        let docs = vec![doc(
            "labs.pdf",
            "Endocrine labs: TSH 6.8 mIU/L, levothyroxine 75 mcg daily",
        )];

        // 1. Turn 1 against failing endpoint degrades to bm25_only.
        let fail_uri = failing_server.uri();
        let r1 = retrieve_excerpts_cancellable(
            &cache,
            &docs,
            "levothyroxine",
            move || async move {
                EmbeddingGenerator::new_openai_compatible(Some(&fail_uri), Some("nomic-embed-text"))
            },
            &cancel,
        )
        .await
        .expect("turn 1 ok")
        .expect("turn 1 not cancelled");
        assert!(r1.bm25_only, "turn 1 must degrade to bm25_only");

        // 2. Turn 2 after switching to healthy_server_a rebuilds and recovers!
        let uri_a = healthy_server_a.uri();
        let r2 = retrieve_excerpts_cancellable(
            &cache,
            &docs,
            "levothyroxine",
            move || async move {
                EmbeddingGenerator::new_openai_compatible(Some(&uri_a), Some("nomic-embed-text"))
            },
            &cancel,
        )
        .await
        .expect("turn 2 ok")
        .expect("turn 2 not cancelled");
        assert!(
            !r2.bm25_only,
            "switching to working endpoint must rebuild and recover from bm25_only"
        );

        // 3. Turn 3 with same docs + same (host, model) hits the cache (only 1
        //    query embed call, no chunk re-embed).
        let before_reqs = healthy_server_a
            .received_requests()
            .await
            .unwrap_or_default()
            .len();
        let uri_a2 = healthy_server_a.uri();
        let r3 = retrieve_excerpts_cancellable(
            &cache,
            &docs,
            "TSH",
            move || async move {
                EmbeddingGenerator::new_openai_compatible(Some(&uri_a2), Some("nomic-embed-text"))
            },
            &cancel,
        )
        .await
        .expect("turn 3 ok")
        .expect("turn 3 not cancelled");
        assert!(!r3.bm25_only);
        let after_reqs = healthy_server_a
            .received_requests()
            .await
            .unwrap_or_default()
            .len();
        assert_eq!(
            after_reqs - before_reqs,
            1,
            "matching cache hit should issue only the query embedding, not re-embed chunks"
        );

        // 4. Turn 4 changing embedding model (and/or host) invalidates cache
        //    and rebuilds against healthy_server_b with `bge-m3`.
        let uri_b = healthy_server_b.uri();
        let r4 = retrieve_excerpts_cancellable(
            &cache,
            &docs,
            "TSH",
            move || async move {
                EmbeddingGenerator::new_openai_compatible(Some(&uri_b), Some("bge-m3"))
            },
            &cancel,
        )
        .await
        .expect("turn 4 ok")
        .expect("turn 4 not cancelled");
        assert!(!r4.bm25_only);
        assert!(
            healthy_server_b
                .received_requests()
                .await
                .unwrap_or_default()
                .len()
                >= 2,
            "model/host change must invalidate cache and embed chunks + query on new endpoint"
        );

        // 5. Same (host, model) recovery after transient bm25_only (e.g. user
        //    ran `ollama pull nomic-embed-text` without changing settings).
        let dynamic_server = MockServer::start().await;
        let attempts = Arc::new(AtomicUsize::new(0));
        let attempts_resp = Arc::clone(&attempts);
        Mock::given(method("POST"))
            .and(path("/v1/embeddings"))
            .respond_with(move |_req: &wiremock::Request| {
                if attempts_resp.fetch_add(1, Ordering::SeqCst) == 0 {
                    ResponseTemplate::new(404).set_body_string("model not pulled yet")
                } else {
                    ResponseTemplate::new(200).set_body_json(serde_json::json!({
                        "data": [{ "embedding": [0.5, 0.5] }]
                    }))
                }
            })
            .mount(&dynamic_server)
            .await;

        let dyn_cache = tokio::sync::Mutex::new(None::<ChatDocIndex>);
        let dyn_uri1 = dynamic_server.uri();
        let first = retrieve_excerpts_cancellable(
            &dyn_cache,
            &docs,
            "TSH",
            move || async move {
                EmbeddingGenerator::new_openai_compatible(Some(&dyn_uri1), Some("nomic-embed-text"))
            },
            &cancel,
        )
        .await
        .expect("first ok")
        .expect("first some");
        assert!(first.bm25_only);

        let dyn_uri2 = dynamic_server.uri();
        let second = retrieve_excerpts_cancellable(
            &dyn_cache,
            &docs,
            "TSH",
            move || async move {
                EmbeddingGenerator::new_openai_compatible(Some(&dyn_uri2), Some("nomic-embed-text"))
            },
            &cancel,
        )
        .await
        .expect("second ok")
        .expect("second some");
        assert!(
            !second.bm25_only,
            "previously bm25_only cache must retry and recover once model becomes available"
        );
    }
}
