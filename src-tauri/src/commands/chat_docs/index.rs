//! In-memory conversation document index, monotonic epoch PHI-clear guard,
//! throttled indexing progress callbacks, and cooldown-throttled BM25 recovery.

use std::collections::HashMap;
use std::collections::hash_map::DefaultHasher;
use std::future::Future;
use std::hash::{Hash, Hasher};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use medical_core::error::{AppError, AppResult};
use medical_core::types::rag::{DocumentChunk, RagChunkMetadata, RagResult};
use medical_db::Database;
use medical_rag::bm25::Bm25Search;
use medical_rag::embeddings::EmbeddingGenerator;
use medical_rag::fusion::reciprocal_rank_fusion;
use medical_rag::ingestion::chunk_text;
use medical_rag::vector_store::VectorStore;
use uuid::Uuid;

use crate::commands::chat::ChatDocumentInput;

use super::embeddings::classify_embedding_error;
use super::query::{
    dedupe_names, extract_bm25_fallback_terms, search_bm25_with_term_fallback, split_query_lines,
};

/// Chunk shape — the rag crate's proven defaults (200 words, 50 overlap).
const CHUNK_WORDS: usize = 200;
const CHUNK_OVERLAP: usize = 50;

/// Excerpts cited per question, post-fusion.
const TOP_K: usize = 12;

/// Minimum interval between single-probe recovery attempts while a cached
/// index is degraded to `bm25_only`. Prevents hammering a missing/unpulled
/// embedding endpoint on every single chat turn.
const BM25_RECOVERY_COOLDOWN: Duration = Duration::from_secs(60);

/// Minimum interval between intermediate progress emissions during chunk
/// embedding (start `(0, total)` and completion `(total, total)` always fire).
const PROGRESS_THROTTLE: Duration = Duration::from_millis(250);

/// Outcome of a chart-review retrieval call: cited `(document_name, content)`
/// excerpts plus whether retrieval ran in BM25/FTS5-only fallback mode
/// (because semantic embeddings were unavailable at build or query time).
#[derive(Debug, Clone)]
pub(crate) struct RetrievalResult {
    pub excerpts: Vec<(String, String)>,
    pub bm25_only: bool,
}

/// Optional throttled progress callback `(completed_chunks, total_chunks)`
/// invoked during chunk embedding.
pub(crate) type IndexingProgressCallback = Arc<dyn Fn(usize, usize) + Send + Sync>;

struct ProgressState {
    last_emit: Option<Instant>,
    max_done: usize,
    finished: bool,
}

/// Wrap a caller's progress callback so intermediate updates are throttled
/// to `PROGRESS_THROTTLE`, progress is strictly monotonic (concurrent batches
/// finishing out of order never move `done` backwards), and start `(0, total)`
/// and completion `(total, total)` always fire exactly once.
fn make_throttled_progress(
    cb: Option<IndexingProgressCallback>,
) -> impl Fn(usize, usize) + Send + Sync {
    let state = StdMutex::new(ProgressState {
        last_emit: None,
        max_done: 0,
        finished: false,
    });
    move |done: usize, total: usize| {
        let Some(ref cb) = cb else {
            return;
        };
        let clamped = done.min(total);
        let emit_done = {
            let Ok(mut guard) = state.lock() else {
                return;
            };
            if guard.finished || clamped < guard.max_done {
                return;
            }
            let is_start = clamped == 0 && guard.last_emit.is_none();
            let is_end = clamped >= total;
            let should_emit = if is_start || is_end {
                true
            } else if clamped == guard.max_done {
                false
            } else {
                !matches!(guard.last_emit, Some(prev) if prev.elapsed() < PROGRESS_THROTTLE)
            };
            if !should_emit {
                return;
            }
            guard.max_done = clamped;
            guard.last_emit = Some(Instant::now());
            if is_end {
                guard.finished = true;
            }
            clamped
        };
        cb(emit_done, total);
    }
}

/// A built conversation index (or an empty monotonic-epoch tombstone left by
/// [`clear_doc_index`]).
///
/// Cheap to query and cheaply cloneable (`Arc`), expensive to build (chunk
/// embedding), so it is cached in `AppState::chat_doc_index` keyed by the
/// document-set hash. Wrapping the inner state in `Option<Arc<...>>` lets:
/// - `chat_stream` lock `state.chat_doc_index` ONLY for lookup/swap and
///   release it during both embedding build and query retrieval (P2-25).
/// - `clear_doc_index` immediately drop ALL PHI (`inner = None`) while
///   bumping `epoch`, so an in-flight `ChatDocIndex::build` can never
///   resurrect cleared PHI after `chat_clear_documents` returns.
#[derive(Clone)]
pub(crate) struct ChatDocIndex {
    /// Monotonic clear epoch bumped by [`clear_doc_index`] (0 until first clear).
    epoch: u64,
    /// Monotonic mutation generation bumped on every cache install/replacement
    /// AND on clear so a stale build racing a superseding install can never
    /// overwrite a newer index even within the same clear epoch.
    install_gen: u64,
    inner: Option<Arc<ChatDocIndexInner>>,
}

struct ChatDocIndexInner {
    key: u64,
    vector: VectorStore,
    bm25: Bm25Search,
    /// document_id → source document name, for citations.
    names: HashMap<Uuid, String>,
    /// Total indexed chunks; `0` means whitespace-only/empty corpus (skip all
    /// embedding HTTP calls and SQLite searches).
    chunk_count: usize,
    /// The generator used at build time — queries MUST use the same model,
    /// so it travels with the index.
    embeddings: EmbeddingGenerator,
    /// True when embedding generation failed or was unavailable during index
    /// build, so retrieval degrades cleanly to BM25/FTS5 keyword search.
    bm25_only: AtomicBool,
    /// Timestamp of the last failed build or recovery probe while degraded.
    last_recovery_probe: StdMutex<Option<Instant>>,
    /// Cooldown between single-probe recovery attempts.
    recovery_cooldown: Duration,
}

fn slot_epoch(slot: &Option<ChatDocIndex>) -> u64 {
    slot.as_ref().map_or(0, |entry| entry.epoch)
}

fn slot_gen(slot: &Option<ChatDocIndex>) -> u64 {
    slot.as_ref().map_or(0, |entry| entry.install_gen)
}

/// Drop any cached conversation document index immediately (zero PHI retained)
/// and advance the monotonic epoch + generation so any concurrent in-flight
/// build discards its result instead of re-installing stale PHI.
pub(crate) async fn clear_doc_index(slot: &tokio::sync::Mutex<Option<ChatDocIndex>>) {
    let mut guard = slot.lock().await;
    let next_epoch = slot_epoch(&guard).saturating_add(1);
    let next_gen = slot_gen(&guard).saturating_add(1);
    *guard = Some(ChatDocIndex {
        epoch: next_epoch,
        install_gen: next_gen,
        inner: None,
    });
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

impl ChatDocIndex {
    /// Construct a PHI-free tombstone carrying the bumped monotonic `epoch`.
    #[allow(dead_code)]
    pub(crate) fn cleared(epoch: u64) -> Self {
        Self {
            epoch,
            install_gen: epoch,
            inner: None,
        }
    }

    /// True when this slot holds a cleared tombstone with no PHI attached.
    #[cfg(test)]
    pub(crate) fn is_empty(&self) -> bool {
        self.inner.is_none()
    }

    /// Monotonic clear epoch stored on this slot (for post-merge integration tests).
    #[cfg(test)]
    pub(crate) fn epoch(&self) -> u64 {
        self.epoch
    }

    /// Build the index without progress reporting.
    #[allow(dead_code)]
    pub(crate) async fn build(
        documents: &[ChatDocumentInput],
        embeddings: EmbeddingGenerator,
    ) -> AppResult<Self> {
        Self::build_with_progress(documents, embeddings, None).await
    }

    /// Build the index:
    /// 1. Compute key, deduplicate names, chunk all documents, and populate
    ///    in-memory SQLite + FTS5 entirely inside `tokio::task::spawn_blocking`
    ///    (no sync CPU chunking or SQLite I/O on Tokio async workers).
    /// 2. If `total_chunks == 0` (e.g. whitespace-only drop), return immediately
    ///    without issuing any embedding HTTP call.
    /// 3. Attempt batched embedding generation with throttled `on_progress`
    ///    callbacks; on success, write ONLY the `embedding` BLOB column via
    ///    `VectorStore::update_embeddings` (without re-firing `chunks_fts_update`
    ///    or cloning all chunk text).
    /// 4. On embedding failure, log a PHI-safe `warn!` and degrade cleanly to
    ///    BM25/FTS5-only retrieval (`bm25_only = true`) with a recovery cooldown.
    #[allow(dead_code)]
    pub(crate) async fn build_with_progress(
        documents: &[ChatDocumentInput],
        embeddings: EmbeddingGenerator,
        on_progress: Option<IndexingProgressCallback>,
    ) -> AppResult<Self> {
        let docs_shared: Arc<[ChatDocumentInput]> = Arc::from(documents);
        let inner =
            ChatDocIndexInner::build_with_progress(docs_shared, embeddings, on_progress).await?;
        Ok(Self {
            epoch: 0,
            install_gen: 0,
            inner: Some(Arc::new(inner)),
        })
    }

    /// Whether this index was degraded to BM25/FTS5-only retrieval because
    /// semantic embeddings were unavailable at build time.
    #[allow(dead_code)]
    pub(crate) fn is_bm25_only(&self) -> bool {
        self.inner
            .as_ref()
            .is_some_and(|i| i.bm25_only.load(Ordering::Acquire))
    }

    /// Whether this cached index can be reused directly as a hybrid index for
    /// `documents` under the current effective `embeddings` endpoint
    /// (`host`, `model`, and SHA-256 bearer-token fingerprint).
    #[allow(dead_code)]
    pub(crate) fn matches(
        &self,
        documents: &[ChatDocumentInput],
        embeddings: &EmbeddingGenerator,
    ) -> bool {
        let Some(inner) = self.inner.as_ref() else {
            return false;
        };
        !inner.bm25_only.load(Ordering::Acquire)
            && inner.matches_target_key(doc_set_key(documents), embeddings)
    }

    /// Retrieve the most relevant excerpts for one question.
    #[allow(dead_code)]
    pub(crate) async fn retrieve(&self, question: &str) -> AppResult<RetrievalResult> {
        let Some(inner) = self.inner.as_ref() else {
            return Ok(RetrievalResult {
                excerpts: Vec::new(),
                bm25_only: false,
            });
        };
        inner.retrieve(question).await
    }

    /// Test-only helper to immediately expire the `bm25_only` recovery
    /// cooldown so tests can exercise the cooldown-gated recovery probe
    /// without sleeping 60 seconds.
    #[cfg(test)]
    pub(crate) fn expire_recovery_cooldown_for_test(&self) {
        if let Some(inner) = self.inner.as_ref()
            && let Ok(mut guard) = inner.last_recovery_probe.lock()
        {
            *guard = Instant::now().checked_sub(inner.recovery_cooldown + Duration::from_secs(1));
        }
    }
}

impl ChatDocIndexInner {
    async fn build_with_progress(
        documents: Arc<[ChatDocumentInput]>,
        embeddings: EmbeddingGenerator,
        on_progress: Option<IndexingProgressCallback>,
    ) -> AppResult<Self> {
        // Phase 1: hash, dedupe, chunk (up to 5 MB), open in-memory SQLite, and
        // populate FTS5 entirely off the Tokio async runtime (without re-cloning
        // the shared `Arc<[ChatDocumentInput]>`).
        let (key, vector, bm25, names, chunk_texts) =
            tokio::task::spawn_blocking(move || -> AppResult<_> {
                let key = doc_set_key(&documents);
                let display_names = dedupe_names(&documents);
                let mut names = HashMap::new();
                let mut chunks: Vec<DocumentChunk> = Vec::new();

                for (doc, doc_name) in documents.iter().zip(&display_names) {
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

                let db = Arc::new(
                    Database::open_in_memory()
                        .map_err(|e| AppError::Other(format!("chat doc index db: {e}")))?,
                );
                let vector = VectorStore::new(Arc::clone(&db));
                let bm25 = Bm25Search::new(Arc::clone(&db));
                vector
                    .store_chunks(&chunks)
                    .map_err(|e| AppError::Other(format!("chat doc index store: {e}")))?;

                // Move `(id, content)` out of `chunks` — avoids cloning chunk text.
                let chunk_texts: Vec<(Uuid, String)> =
                    chunks.into_iter().map(|c| (c.id, c.content)).collect();
                Ok((key, vector, bm25, names, chunk_texts))
            })
            .await
            .map_err(crate::commands::join_err)??;

        let total_chunks = chunk_texts.len();
        if total_chunks == 0 {
            return Ok(Self {
                key,
                vector,
                bm25,
                names,
                chunk_count: 0,
                embeddings,
                bm25_only: AtomicBool::new(false),
                last_recovery_probe: StdMutex::new(None),
                recovery_cooldown: BM25_RECOVERY_COOLDOWN,
            });
        }

        // Phase 2: attempt batched embedding generation with throttled progress
        // callbacks. Any failure degrades cleanly to BM25/FTS5-only retrieval
        // and emits terminal `(total, total)` progress so the UI never stalls
        // in `'indexing'` state.
        let progress_cb = make_throttled_progress(on_progress);
        progress_cb(0, total_chunks);

        let refs: Vec<&str> = chunk_texts.iter().map(|(_, t)| t.as_str()).collect();
        let bm25_only = match embeddings
            .embed_batch_with_progress(&refs, &progress_cb)
            .await
        {
            Ok(vectors) if vectors.len() == total_chunks && !vectors.iter().any(Vec::is_empty) => {
                let updates: Vec<(Uuid, Vec<f32>)> = chunk_texts
                    .into_iter()
                    .map(|(id, _)| id)
                    .zip(vectors)
                    .collect();
                let vector_for_update = vector.clone();
                tokio::task::spawn_blocking(move || -> AppResult<()> {
                    vector_for_update
                        .update_embeddings(&updates)
                        .map_err(|e| AppError::Other(format!("chat doc index store: {e}")))?;
                    Ok(())
                })
                .await
                .map_err(crate::commands::join_err)??;
                progress_cb(total_chunks, total_chunks);
                false
            }
            Ok(_) => {
                progress_cb(total_chunks, total_chunks);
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
                progress_cb(total_chunks, total_chunks);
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

        let last_probe = if bm25_only {
            Some(Instant::now())
        } else {
            None
        };

        Ok(Self {
            key,
            vector,
            bm25,
            names,
            chunk_count: total_chunks,
            embeddings,
            bm25_only: AtomicBool::new(bm25_only),
            last_recovery_probe: StdMutex::new(last_probe),
            recovery_cooldown: BM25_RECOVERY_COOLDOWN,
        })
    }

    fn matches_target_key(&self, key: u64, embeddings: &EmbeddingGenerator) -> bool {
        self.key == key
            && self.embeddings.host() == embeddings.host()
            && self.embeddings.model() == embeddings.model()
            && self.embeddings.bearer_fingerprint() == embeddings.bearer_fingerprint()
    }

    fn stamp_recovery_probe(&self) {
        if let Ok(mut guard) = self.last_recovery_probe.lock() {
            *guard = Some(Instant::now());
        }
    }

    /// When degraded to `bm25_only`, keep the already-built FTS5 index intact
    /// and gate recovery on a cooldown-throttled single probe (`"probe"`, never
    /// PHI). If the probe succeeds, backfill embeddings in place without
    /// rebuilding SQLite or re-firing FTS5 triggers.
    async fn maybe_recover_bm25_in_place(&self, on_progress: Option<IndexingProgressCallback>) {
        if !self.bm25_only.load(Ordering::Acquire) || self.chunk_count == 0 {
            return;
        }

        // Cooldown gate: avoid hammering a missing embedding model on every turn.
        let should_probe = {
            let Ok(mut guard) = self.last_recovery_probe.lock() else {
                return;
            };
            match *guard {
                Some(prev) if prev.elapsed() < self.recovery_cooldown => false,
                _ => {
                    *guard = Some(Instant::now());
                    true
                }
            }
        };
        if !should_probe {
            return;
        }

        // Single fixed-literal probe (never PHI).
        match self.embeddings.embed("probe").await {
            Ok(vec) if !vec.is_empty() => {}
            Ok(_) => {
                self.stamp_recovery_probe();
                tracing::debug!(
                    host = %self.embeddings.host(),
                    model = %self.embeddings.model(),
                    error_class = "empty_probe_embedding",
                    "Chart review embedding recovery probe returned empty vector; staying in BM25-only mode"
                );
                return;
            }
            Err(err) => {
                self.stamp_recovery_probe();
                tracing::debug!(
                    host = %self.embeddings.host(),
                    model = %self.embeddings.model(),
                    error_class = classify_embedding_error(&err),
                    "Chart review embedding recovery probe failed; staying in BM25-only mode"
                );
                return;
            }
        }

        // Probe succeeded! Load unembedded chunks from the existing SQLite DB
        // and backfill ONLY the `embedding` BLOB column in place.
        let vector_for_load = self.vector.clone();
        let unembedded = match tokio::task::spawn_blocking(move || {
            vector_for_load.get_unembedded_chunks()
        })
        .await
        {
            Ok(Ok(rows)) => rows,
            Ok(Err(_)) | Err(_) => {
                self.stamp_recovery_probe();
                return;
            }
        };
        if unembedded.is_empty() {
            self.bm25_only.store(false, Ordering::Release);
            return;
        }

        let total = unembedded.len();
        let progress_cb = make_throttled_progress(on_progress);
        progress_cb(0, total);
        let refs: Vec<&str> = unembedded.iter().map(|(_, t)| t.as_str()).collect();
        match self
            .embeddings
            .embed_batch_with_progress(&refs, &progress_cb)
            .await
        {
            Ok(vectors) if vectors.len() == total && !vectors.iter().any(Vec::is_empty) => {
                let updates: Vec<(Uuid, Vec<f32>)> = unembedded
                    .into_iter()
                    .map(|(id, _)| id)
                    .zip(vectors)
                    .collect();
                let vector_for_update = self.vector.clone();
                if matches!(
                    tokio::task::spawn_blocking(
                        move || vector_for_update.update_embeddings(&updates)
                    )
                    .await,
                    Ok(Ok(_))
                ) {
                    progress_cb(total, total);
                    self.bm25_only.store(false, Ordering::Release);
                    tracing::info!(
                        host = %self.embeddings.host(),
                        model = %self.embeddings.model(),
                        chunk_count = total,
                        "Chart review embeddings recovered in place; switched back to hybrid retrieval"
                    );
                } else {
                    progress_cb(total, total);
                    self.stamp_recovery_probe();
                }
            }
            Ok(_) => {
                progress_cb(total, total);
                self.stamp_recovery_probe();
                tracing::warn!(
                    host = %self.embeddings.host(),
                    model = %self.embeddings.model(),
                    chunk_count = total,
                    error_class = "invalid_embedding_response",
                    "Chart review embedding backfill returned invalid vectors; staying in BM25-only mode"
                );
            }
            Err(err) => {
                progress_cb(total, total);
                self.stamp_recovery_probe();
                tracing::warn!(
                    host = %self.embeddings.host(),
                    model = %self.embeddings.model(),
                    chunk_count = total,
                    error_class = classify_embedding_error(&err),
                    "Chart review embedding backfill failed; staying in BM25-only mode"
                );
            }
        }
    }

    fn map_hits(&self, hits: Vec<RagResult>) -> Vec<(String, String)> {
        hits.into_iter()
            .take(TOP_K)
            .map(|r| {
                let name = self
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
    /// BM25/FTS5-only when degraded at build time or query embedding fails.
    /// Short-circuits with zero HTTP/DB work on empty/whitespace-only corpora
    /// or empty/whitespace-only questions.
    async fn retrieve(&self, question: &str) -> AppResult<RetrievalResult> {
        if self.chunk_count == 0 || question.trim().is_empty() {
            return Ok(RetrievalResult {
                excerpts: Vec::new(),
                bm25_only: self.bm25_only.load(Ordering::Acquire),
            });
        }

        // Embed the current-question text alone whenever the latest user turn
        // carries substantive query terms so prior-turn `[user]`/`[assistant]`
        // context never drowns out Turn 2+ topic switches in dense vector space.
        // Purely anaphoric follow-ups (no non-stopword current terms) embed the
        // full composed query to preserve conversational referents.
        let (current_lines, _) = split_query_lines(question);
        let fallback_terms = extract_bm25_fallback_terms(question);
        let current_only_text = current_lines.join(" ");
        let embed_query: &str =
            if !fallback_terms.current.is_empty() && !current_only_text.is_empty() {
                &current_only_text
            } else {
                question
            };

        let query_vec = if self.bm25_only.load(Ordering::Acquire) {
            None
        } else {
            match self.embeddings.embed(embed_query).await {
                Ok(vec) if !vec.is_empty() => Some(vec),
                Ok(_) => {
                    tracing::warn!(
                        host = %self.embeddings.host(),
                        model = %self.embeddings.model(),
                        error_class = "empty_query_embedding",
                        "Chart review query embedding was empty; falling back to BM25/FTS5 keyword retrieval"
                    );
                    None
                }
                Err(err) => {
                    tracing::warn!(
                        host = %self.embeddings.host(),
                        model = %self.embeddings.model(),
                        error_class = classify_embedding_error(&err),
                        "Chart review query embedding failed; falling back to BM25/FTS5 keyword retrieval"
                    );
                    None
                }
            }
        };

        let bm25 = self.bm25.clone();
        let question_owned = question.to_owned();

        match query_vec {
            Some(qvec) => {
                let vector = self.vector.clone();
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
                    .map_err(crate::commands::join_err)??;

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
                .map_err(crate::commands::join_err)??;

                Ok(RetrievalResult {
                    excerpts: self.map_hits(bm25_hits),
                    bm25_only: true,
                })
            }
        }
    }
}

/// Lock-free, cancel-aware chart-review retrieval (P2-25), delegating to
/// [`retrieve_excerpts_cancellable_with_progress`] without progress events.
#[cfg(test)]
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
    retrieve_excerpts_cancellable_with_progress(
        cache,
        documents,
        query,
        make_embeddings,
        cancel,
        None,
    )
    .await
}

/// Lock-free, cancel-aware, epoch-guarded chart-review retrieval with optional
/// throttled `(done, total)` embedding progress callbacks:
/// - Locks `cache` ONLY to snapshot `(start_epoch, cached_inner)` and to swap
///   in a newly built index — NEVER across `ChatDocIndex::build` or
///   `ChatDocIndex::retrieve`, so `chat_clear_documents` and superseding
///   streams never block behind a multi-hundred-page embedding pass.
/// - Reuses a matching cached `bm25_only` FTS5 index without tearing it down
///   and gates recovery on a cooldown-throttled single probe that backfills
///   vectors in place.
/// - Checks the monotonic `epoch` before installing `built` AND after
///   retrieval so `clear_doc_index` racing an in-flight build can never
///   resurrect cleared PHI.
pub(crate) async fn retrieve_excerpts_cancellable_with_progress<F, Fut>(
    cache: &tokio::sync::Mutex<Option<ChatDocIndex>>,
    documents: &[ChatDocumentInput],
    query: &str,
    make_embeddings: F,
    cancel: &tokio_util::sync::CancellationToken,
    on_progress: Option<IndexingProgressCallback>,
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
    //    and bearer-token fingerprint against the cached index.
    let embeddings = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Ok(None),
        res = make_embeddings() => res?,
    };

    // Share a single Arc snapshot across off-thread hashing and (on cache miss)
    // index building so multi-megabyte drops are never cloned twice.
    let docs_shared: Arc<[ChatDocumentInput]> = Arc::from(documents);
    let docs_for_key = Arc::clone(&docs_shared);
    let target_key = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Ok(None),
        res = tokio::task::spawn_blocking(move || doc_set_key(&docs_for_key)) => {
            res.map_err(crate::commands::join_err)?
        }
    };

    // 2. Short lock: snapshot monotonic epoch + install generation and check
    //    for a matching cached index (including degraded `bm25_only` indexes so
    //    we never rebuild SQLite/FTS5 on every turn).
    let (start_epoch, start_gen, cached) = {
        let slot = cache.lock().await;
        let epoch = slot_epoch(&slot);
        let generation = slot_gen(&slot);
        let matching = slot
            .as_ref()
            .and_then(|entry| entry.inner.as_ref())
            .filter(|inner| inner.matches_target_key(target_key, &embeddings))
            .cloned();
        (epoch, generation, matching)
    };

    // 3. On cache hit, reuse the existing FTS5 index (running a cooldown-gated
    //    single recovery probe if degraded). On cache miss, build WITHOUT
    //    holding `cache`, racing cancellation and verifying BOTH cancellation
    //    and `(epoch, install_gen)` under `cache.lock()` before installing.
    let (inner, expected_gen) = match cached {
        Some(existing) => {
            if existing.bm25_only.load(Ordering::Acquire) {
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => return Ok(None),
                    _ = existing.maybe_recover_bm25_in_place(on_progress) => {}
                }
            }
            (existing, start_gen)
        }
        None => {
            let built = tokio::select! {
                biased;
                _ = cancel.cancelled() => return Ok(None),
                res = ChatDocIndexInner::build_with_progress(docs_shared, embeddings, on_progress) => {
                    Arc::new(res?)
                }
            };
            if cancel.is_cancelled() {
                return Ok(None);
            }
            let mut slot = cache.lock().await;
            // Re-check cancellation AFTER acquiring the lock to close the
            // TOCTOU window where cancel/supersede fires while waiting on
            // `cache.lock().await`.
            if cancel.is_cancelled() {
                return Ok(None);
            }
            if slot_epoch(&slot) != start_epoch || slot_gen(&slot) != start_gen {
                // `clear_doc_index` bumped the epoch OR a newer stream already
                // installed a replacement index — discard `built` so stale or
                // cleared PHI can never overwrite a newer index.
                return Ok(None);
            }
            let next_gen = start_gen.saturating_add(1);
            *slot = Some(ChatDocIndex {
                epoch: start_epoch,
                install_gen: next_gen,
                inner: Some(Arc::clone(&built)),
            });
            (built, next_gen)
        }
    };

    // 4. Retrieve WITHOUT holding `cache`, racing cancellation.
    let retrieval = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Ok(None),
        res = inner.retrieve(query) => res?,
    };
    if cancel.is_cancelled() {
        return Ok(None);
    }
    {
        let slot = cache.lock().await;
        if slot_epoch(&slot) != start_epoch || slot_gen(&slot) != expected_gen {
            return Ok(None);
        }
    }
    Ok(Some(retrieval))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::chat::ChatMessageInput;
    use crate::commands::chat_docs::query::{compose_retrieval_query, extract_bm25_fallback_terms};

    fn doc(name: &str, content: &str) -> ChatDocumentInput {
        ChatDocumentInput {
            name: name.into(),
            content: content.into(),
        }
    }

    fn msg(role: &str, content: &str) -> ChatMessageInput {
        ChatMessageInput {
            role: role.into(),
            content: content.into(),
        }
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

        let kw = index.retrieve("hba1c").await.expect("bm25 keyword search");
        assert!(kw.bm25_only);
        assert!(
            kw.excerpts
                .iter()
                .any(|(name, content)| name == "labs.pdf" && content.contains("hba1c")),
            "BM25 must find labs.pdf excerpt: {:?}",
            kw.excerpts
        );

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

    #[tokio::test]
    async fn retrieve_degrades_to_bm25_only_when_query_embedding_fails() {
        use wiremock::matchers::{body_partial_json, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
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

    #[tokio::test]
    async fn retrieve_excerpts_releases_cache_lock_during_build_and_honors_cancel() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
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

        assert!(
            cache.try_lock().is_ok(),
            "chat_doc_index mutex must NOT be held across ChatDocIndex::build"
        );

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

    /// Regression (H3): `clear_doc_index` called while `ChatDocIndex::build` is
    /// in flight (even without cancelling the token first) advances the
    /// monotonic epoch tombstone so the finishing build MUST discard its result
    /// and NEVER re-install cleared PHI into `cache`.
    #[tokio::test]
    async fn clear_doc_index_racing_in_flight_build_discards_stale_phi_index() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/embeddings"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_delay(Duration::from_millis(250))
                    .set_body_json(serde_json::json!({
                        "data": [{ "embedding": [1.0, 0.0] }]
                    })),
            )
            .mount(&server)
            .await;

        let cache = Arc::new(tokio::sync::Mutex::new(None::<ChatDocIndex>));
        let cancel = tokio_util::sync::CancellationToken::new();
        let docs = vec![doc("patient_a.pdf", "Patient A confidential chart")];

        let cache_for_task = Arc::clone(&cache);
        let cancel_for_task = cancel.clone();
        let uri = server.uri();
        let handle = tokio::spawn(async move {
            retrieve_excerpts_cancellable(
                &cache_for_task,
                &docs,
                "confidential",
                move || async move { EmbeddingGenerator::new_openai_compatible(Some(&uri), None) },
                &cancel_for_task,
            )
            .await
        });

        // Wait until build is in flight (embedding HTTP request received).
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if server
                .received_requests()
                .await
                .is_some_and(|r| !r.is_empty())
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        // Clear the doc index WITHOUT cancelling the token (simulates fire-and-forget
        // `chat_clear_documents` arriving before `chat_cancel_stream`).
        clear_doc_index(&cache).await;

        let res = handle.await.unwrap().expect("stale build returns Ok(None)");
        assert!(
            res.is_none(),
            "build that raced clear_doc_index must return Ok(None)"
        );

        // Cache must hold ONLY the empty epoch tombstone — zero PHI!
        let guard = cache.lock().await;
        let entry = guard.as_ref().expect("epoch tombstone present");
        assert!(
            entry.is_empty(),
            "stale PHI index must NOT be installed after clear_doc_index"
        );
        assert_eq!(entry.epoch, 1);
    }

    /// Regression (H7): Turn 2+ topic switch with >15 prior-topic cardiology
    /// chunks and only 1 current-topic endocrine chunk MUST rank the endocrine
    /// chunk #1 (not buried below TOP_K = 12 cardiology chunks!).
    #[tokio::test]
    async fn bm25_turn2_topic_switch_ranks_current_topic_top_above_many_prior_chunks() {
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
            msg("user", "What is his TSH?"),
        ];
        let query = compose_retrieval_query(&messages);
        let terms = extract_bm25_fallback_terms(&query);
        assert_eq!(terms.current, vec!["tsh".to_string()]);
        assert!(
            terms.prior.len() >= 10,
            "prior turn must supply many anchor terms to stress ranking: {:?}",
            terms.prior
        );

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/embeddings"))
            .respond_with(ResponseTemplate::new(404))
            .mount(&server)
            .await;

        // Build 18 distinct cardiology chunks (all matching many Turn-1 terms)
        // plus 1 endocrine chunk matching ONLY "TSH".
        let mut docs = Vec::new();
        for i in 0..18 {
            docs.push(doc(
                &format!("cardiology_{i:02}.pdf"),
                &format!(
                    "Cardiology visit {i}: echocardiogram ejection fraction 45 percent mild mitral regurgitation normal sinus rhythm elevated cholesterol hyperlipidemia hypertension metoprolol atorvastatin lisinopril holter monitor stress test lipid panel blood pressure"
                ),
            ));
        }
        docs.push(doc(
            "endocrine.pdf",
            "Endocrine follow-up note: TSH 6.8 mIU/L, adjust levothyroxine to 75 mcg daily.",
        ));

        let emb = EmbeddingGenerator::new_openai_compatible(Some(&server.uri()), None)
            .expect("generator");
        let index = ChatDocIndex::build(&docs, emb).await.expect("bm25 build");
        assert!(index.is_bm25_only());

        let retrieval = index.retrieve(&query).await.expect("turn 2 retrieve");
        assert!(!retrieval.excerpts.is_empty());
        assert_eq!(
            retrieval.excerpts[0].0,
            "endocrine.pdf",
            "current-topic endocrine chunk MUST rank #1 above 18 prior-topic cardiology chunks: {:?}",
            retrieval
                .excerpts
                .iter()
                .map(|(n, _)| n.as_str())
                .collect::<Vec<_>>()
        );

        // Anaphoric follow-up still uses prior-turn anchors to break ties!
        let followup_docs = vec![
            doc(
                "lipids.pdf",
                "Annual lipid panel shows stable trend over two years.",
            ),
            doc(
                "renal.pdf",
                "Renal clinic: creatinine trend rose from 98 to 112 umol/L.",
            ),
        ];
        let emb2 = EmbeddingGenerator::new_openai_compatible(Some(&server.uri()), None)
            .expect("generator");
        let index2 = ChatDocIndex::build(&followup_docs, emb2)
            .await
            .expect("bm25 build");
        let followup_q = compose_retrieval_query(&[
            msg("user", "What was his latest creatinine?"),
            msg("assistant", "Latest creatinine was 112 umol/L."),
            msg("user", "and the trend before that?"),
        ]);
        let followup_res = index2.retrieve(&followup_q).await.expect("anaphoric");
        assert_eq!(
            followup_res.excerpts[0].0, "renal.pdf",
            "prior-turn anchor 'creatinine' must break tie for 'trend': {:?}",
            followup_res.excerpts
        );
    }

    /// Regression (M7 + #87.8):
    /// 1. Cached `bm25_only` index is REUSED during the cooldown window with
    ///    ZERO rebuilds and ZERO HTTP embedding calls.
    /// 2. Once the cooldown expires, ONE recovery probe runs and backfills
    ///    vectors in place without tearing down the SQLite/FTS5 index.
    /// 3. Changing `(host, model)` OR rotating the bearer token value
    ///    (`Some("token-a")` -> `Some("token-b")`) invalidates `matches()`
    ///    immediately and rebuilds cleanly.
    #[tokio::test]
    async fn bm25_only_reuses_cache_during_cooldown_recovers_in_place_and_invalidates_on_bearer_rotation()
     {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use wiremock::matchers::{header, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        // 1. Dynamic server: fails Turn 1 with 404, then succeeds once model is pulled.
        let dynamic_server = MockServer::start().await;
        let attempts = Arc::new(AtomicUsize::new(0));
        let attempts_resp = Arc::clone(&attempts);
        Mock::given(method("POST"))
            .and(path("/v1/embeddings"))
            .respond_with(move |req: &wiremock::Request| {
                if attempts_resp.fetch_add(1, Ordering::SeqCst) == 0 {
                    ResponseTemplate::new(404).set_body_string("model not pulled yet")
                } else {
                    let body: serde_json::Value = serde_json::from_slice(&req.body).unwrap();
                    let n = body["input"].as_array().map_or(1, Vec::len);
                    let data: Vec<_> = (0..n)
                        .map(|idx| serde_json::json!({ "index": idx, "embedding": [0.5, 0.5] }))
                        .collect();
                    ResponseTemplate::new(200).set_body_json(serde_json::json!({ "data": data }))
                }
            })
            .mount(&dynamic_server)
            .await;

        let cache = tokio::sync::Mutex::new(None::<ChatDocIndex>);
        let cancel = tokio_util::sync::CancellationToken::new();
        let docs = vec![doc(
            "labs.pdf",
            "Endocrine labs: TSH 6.8 mIU/L, levothyroxine 75 mcg daily",
        )];

        // Turn 1: fails 404 -> degrades to bm25_only.
        let uri1 = dynamic_server.uri();
        let r1 = retrieve_excerpts_cancellable(
            &cache,
            &docs,
            "TSH",
            move || async move {
                EmbeddingGenerator::new_openai_compatible(Some(&uri1), Some("nomic-embed-text"))
            },
            &cancel,
        )
        .await
        .expect("turn 1 ok")
        .expect("turn 1 some");
        assert!(r1.bm25_only);
        let reqs_after_t1 = dynamic_server.received_requests().await.unwrap().len();
        assert_eq!(reqs_after_t1, 1);

        // Turn 2 (within 60s cooldown): MUST reuse cached FTS5 index with ZERO
        // HTTP calls and ZERO rebuild!
        let uri2 = dynamic_server.uri();
        let r2 = retrieve_excerpts_cancellable(
            &cache,
            &docs,
            "levothyroxine",
            move || async move {
                EmbeddingGenerator::new_openai_compatible(Some(&uri2), Some("nomic-embed-text"))
            },
            &cancel,
        )
        .await
        .expect("turn 2 ok")
        .expect("turn 2 some");
        assert!(r2.bm25_only);
        assert_eq!(
            dynamic_server.received_requests().await.unwrap().len(),
            reqs_after_t1,
            "during cooldown, bm25_only cache must be reused with zero HTTP requests"
        );

        // Simulate cooldown expiry -> Turn 3 probes once, backfills in place,
        // and recovers to hybrid retrieval!
        {
            let guard = cache.lock().await;
            guard
                .as_ref()
                .expect("cached index")
                .expire_recovery_cooldown_for_test();
        }
        let uri3 = dynamic_server.uri();
        let r3 = retrieve_excerpts_cancellable(
            &cache,
            &docs,
            "TSH",
            move || async move {
                EmbeddingGenerator::new_openai_compatible(Some(&uri3), Some("nomic-embed-text"))
            },
            &cancel,
        )
        .await
        .expect("turn 3 ok")
        .expect("turn 3 some");
        assert!(
            !r3.bm25_only,
            "after cooldown, recovery probe must backfill embeddings in place"
        );

        // 2. Bearer token value rotation on the SAME (host, model) MUST invalidate cache!
        let auth_server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/embeddings"))
            .and(header("authorization", "Bearer token-a"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "data": [{ "embedding": [1.0, 0.0] }]
            })))
            .mount(&auth_server)
            .await;
        Mock::given(method("POST"))
            .and(path("/v1/embeddings"))
            .and(header("authorization", "Bearer token-b"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "data": [{ "embedding": [0.0, 1.0] }]
            })))
            .mount(&auth_server)
            .await;

        let emb_a = EmbeddingGenerator::new_openai_compatible(
            Some(&auth_server.uri()),
            Some("nomic-embed-text"),
        )
        .expect("emb a")
        .with_bearer_token(Some("token-a".into()));
        let emb_a_same = EmbeddingGenerator::new_openai_compatible(
            Some(&auth_server.uri()),
            Some("nomic-embed-text"),
        )
        .expect("emb a same")
        .with_bearer_token(Some("token-a".into()));
        let emb_b = EmbeddingGenerator::new_openai_compatible(
            Some(&auth_server.uri()),
            Some("nomic-embed-text"),
        )
        .expect("emb b")
        .with_bearer_token(Some("token-b".into()));

        let idx = ChatDocIndex::build(&docs, emb_a).await.expect("build a");
        assert!(idx.matches(&docs, &emb_a_same));
        assert!(
            !idx.matches(&docs, &emb_b),
            "bearer token value rotation on same (host, model) MUST invalidate matches()"
        );
    }

    /// Regression (L5 + H6): whitespace-only corpus issues zero HTTP calls;
    /// non-empty corpus emits `(0, total)` and `(total, total)` progress events.
    #[tokio::test]
    async fn empty_corpus_skips_embeddings_and_nonempty_emits_progress() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/embeddings"))
            .respond_with(|req: &wiremock::Request| {
                let body: serde_json::Value = serde_json::from_slice(&req.body).unwrap();
                let n = body["input"].as_array().map_or(1, Vec::len);
                let data: Vec<_> = (0..n)
                    .map(|idx| serde_json::json!({ "index": idx, "embedding": [1.0, 0.0] }))
                    .collect();
                ResponseTemplate::new(200).set_body_json(serde_json::json!({ "data": data }))
            })
            .mount(&server)
            .await;

        // Whitespace-only corpus -> zero embedding calls on build AND retrieve.
        let emb =
            EmbeddingGenerator::new_openai_compatible(Some(&server.uri()), None).expect("emb");
        let empty_idx = ChatDocIndex::build(&[doc("blank.txt", "   \n\t  ")], emb)
            .await
            .expect("empty build");
        let res = empty_idx
            .retrieve("anything")
            .await
            .expect("empty retrieve");
        assert!(res.excerpts.is_empty());
        assert!(!res.bm25_only);
        assert!(
            server.received_requests().await.unwrap().is_empty(),
            "whitespace-only corpus must issue zero embedding HTTP requests"
        );

        // Non-empty corpus with progress callback.
        let progress = Arc::new(StdMutex::new(Vec::<(usize, usize)>::new()));
        let progress_cb = Arc::clone(&progress);
        let cache = tokio::sync::Mutex::new(None::<ChatDocIndex>);
        let cancel = tokio_util::sync::CancellationToken::new();
        let docs = vec![doc("notes.pdf", &"clinical finding ".repeat(350))];
        let uri = server.uri();

        let ret = retrieve_excerpts_cancellable_with_progress(
            &cache,
            &docs,
            "clinical",
            move || async move { EmbeddingGenerator::new_openai_compatible(Some(&uri), None) },
            &cancel,
            Some(Arc::new(move |done, total| {
                progress_cb.lock().unwrap().push((done, total));
            })),
        )
        .await
        .expect("retrieve ok")
        .expect("not cancelled");
        assert!(!ret.excerpts.is_empty());

        let events = progress.lock().unwrap();
        assert!(
            events.len() >= 2,
            "progress must report start and completion: {events:?}"
        );
        assert_eq!(events.first().unwrap().0, 0);
        let total = events.first().unwrap().1;
        assert!(total >= 2);
        assert_eq!(*events.last().unwrap(), (total, total));
    }

    /// Regression (#42 H1): Turn 2+ topic switch in **hybrid mode** (embeddings
    /// succeed!) with 18 prior-topic cardiology chunks and 1 current-topic
    /// endocrine chunk MUST embed the current question alone and exclude
    /// prior-only BM25 hits so `endocrine.pdf` ranks #1 (not washed out below
    /// `TOP_K = 12`).
    #[tokio::test]
    async fn hybrid_turn2_topic_switch_ranks_current_topic_top_above_many_prior_chunks() {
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
            msg("user", "What is his TSH?"),
        ];
        let query = compose_retrieval_query(&messages);

        // Mock embedding server that produces distinct orthogonal vectors:
        // texts dominated by cardiology -> [1.0, 0.0]; texts about TSH/endocrine
        // -> [0.0, 1.0]. If `retrieve()` embedded the full 800-char cardiology
        // prior context, the query would map to [1.0, 0.0] and flood vector_hits
        // with all 18 cardiology chunks.
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/embeddings"))
            .respond_with(|req: &wiremock::Request| {
                let body: serde_json::Value = serde_json::from_slice(&req.body).unwrap();
                let inputs = body["input"].as_array().unwrap();
                let data: Vec<_> = inputs
                    .iter()
                    .enumerate()
                    .map(|(idx, val)| {
                        let s = val.as_str().unwrap().to_ascii_lowercase();
                        let vec = if s.contains("cardiology") || s.contains("echocardiogram") {
                            [1.0_f32, 0.0_f32]
                        } else if s.contains("tsh") || s.contains("endocrine") {
                            [0.0_f32, 1.0_f32]
                        } else {
                            [0.5_f32, 0.5_f32]
                        };
                        serde_json::json!({ "index": idx, "embedding": vec })
                    })
                    .collect();
                ResponseTemplate::new(200).set_body_json(serde_json::json!({ "data": data }))
            })
            .mount(&server)
            .await;

        let mut docs = Vec::new();
        for i in 0..18 {
            docs.push(doc(
                &format!("cardiology_{i:02}.pdf"),
                &format!(
                    "Cardiology visit {i}: echocardiogram ejection fraction 45 percent mild mitral regurgitation normal sinus rhythm elevated cholesterol hyperlipidemia hypertension metoprolol atorvastatin lisinopril holter monitor stress test lipid panel blood pressure"
                ),
            ));
        }
        docs.push(doc(
            "endocrine.pdf",
            "Endocrine follow-up note: TSH 6.8 mIU/L, adjust levothyroxine to 75 mcg daily.",
        ));

        let emb = EmbeddingGenerator::new_openai_compatible(Some(&server.uri()), None)
            .expect("generator");
        let index = ChatDocIndex::build(&docs, emb).await.expect("hybrid build");
        assert!(!index.is_bm25_only(), "must run in hybrid mode");

        let retrieval = index.retrieve(&query).await.expect("hybrid turn 2");
        assert!(!retrieval.bm25_only);
        assert!(!retrieval.excerpts.is_empty());
        assert_eq!(
            retrieval.excerpts[0].0,
            "endocrine.pdf",
            "hybrid Turn 2 topic switch must rank endocrine.pdf #1: {:?}",
            retrieval
                .excerpts
                .iter()
                .map(|(n, _)| n.as_str())
                .collect::<Vec<_>>()
        );
        assert!(
            !retrieval
                .excerpts
                .iter()
                .any(|(name, _)| name.starts_with("cardiology_")),
            "prior-topic cardiology chunks must not pollute Turn 2 TSH results: {:?}",
            retrieval
                .excerpts
                .iter()
                .map(|(n, _)| n.as_str())
                .collect::<Vec<_>>()
        );
    }

    /// Regression (#42 H3): TOCTOU race where a superseding stream installs
    /// index B while a slower stream A is waiting to acquire `cache.lock()`
    /// (without `clear_doc_index` ever being called). Stream A MUST NOT
    /// overwrite index B or install cancelled PHI.
    #[tokio::test]
    async fn cache_lock_toctou_prevents_stale_or_cancelled_build_from_overwriting_newer_index() {
        use axum::{Json, Router, routing::post};
        use tokio::sync::Notify;

        // Deterministic rendezvous: Patient A's `/v1/embeddings` handler
        // signals `a_entered` and awaits `a_release`; the test releases A ONLY
        // after Patient B has completed its install. Zero wall-clock sleeps.
        let a_entered = Arc::new(Notify::new());
        let a_release = Arc::new(Notify::new());
        let entered_for_handler = Arc::clone(&a_entered);
        let release_for_handler = Arc::clone(&a_release);

        let app = Router::new().route(
            "/v1/embeddings",
            post(move |Json(body): Json<serde_json::Value>| {
                let entered = Arc::clone(&entered_for_handler);
                let release = Arc::clone(&release_for_handler);
                async move {
                    let inputs = body["input"].as_array().unwrap();
                    let is_patient_a = inputs
                        .iter()
                        .any(|v| v.as_str().unwrap_or("").contains("Patient A"));
                    if is_patient_a {
                        entered.notify_one();
                        release.notified().await;
                    }
                    let data: Vec<_> = (0..inputs.len())
                        .map(|idx| serde_json::json!({ "index": idx, "embedding": [1.0, 0.0] }))
                        .collect();
                    Json(serde_json::json!({ "data": data }))
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind loopback");
        let base_uri = format!("http://{}", listener.local_addr().expect("local addr"));
        let server_task = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let cache = Arc::new(tokio::sync::Mutex::new(None::<ChatDocIndex>));
        let cancel_a = tokio_util::sync::CancellationToken::new();
        let cancel_b = tokio_util::sync::CancellationToken::new();
        let docs_a = vec![doc("patient_a.pdf", "Patient A confidential cardiology")];
        let docs_b = vec![doc("patient_b.pdf", "Patient B confidential endocrine")];

        // Start slower build A (not yet cancelled); it pauses inside `/v1/embeddings`.
        let cache_a = Arc::clone(&cache);
        let cancel_a_clone = cancel_a.clone();
        let uri_a = base_uri.clone();
        let docs_a_clone = docs_a.clone();
        let handle_a = tokio::spawn(async move {
            retrieve_excerpts_cancellable(
                &cache_a,
                &docs_a_clone,
                "cardiology",
                move || async move { EmbeddingGenerator::new_openai_compatible(Some(&uri_a), None) },
                &cancel_a_clone,
            )
            .await
        });

        // Deterministically wait until A has entered its HTTP embedding call,
        // then run superseding build B to completion (WITHOUT `clear_doc_index`).
        tokio::time::timeout(Duration::from_secs(5), a_entered.notified())
            .await
            .expect("Patient A must enter /v1/embeddings handler");

        let uri_b = base_uri.clone();
        let res_b = retrieve_excerpts_cancellable(
            &cache,
            &docs_b,
            "endocrine",
            move || async move { EmbeddingGenerator::new_openai_compatible(Some(&uri_b), None) },
            &cancel_b,
        )
        .await
        .expect("B ok")
        .expect("B some");
        assert_eq!(res_b.excerpts[0].0, "patient_b.pdf");

        // Now release A. A finishes building at the same `epoch == 0`, but
        // `install_gen` moved from 0 -> 1 so A MUST discard its stale build
        // and return None.
        a_release.notify_one();

        let res_a = handle_a.await.unwrap().expect("A ok");
        assert!(
            res_a.is_none(),
            "stale build A racing superseding install B must be discarded"
        );

        // Cache MUST still hold Patient B's index, NOT Patient A's.
        let emb_check =
            EmbeddingGenerator::new_openai_compatible(Some(&base_uri), None).expect("emb");
        let guard = cache.lock().await;
        let cached = guard.as_ref().expect("cache populated");
        assert_eq!(cached.epoch(), 0, "clear epoch stays 0 without clear");
        assert!(
            cached.matches(&docs_b, &emb_check),
            "Patient B must remain cached"
        );
        assert!(
            !cached.matches(&docs_a, &emb_check),
            "stale Patient A must NOT overwrite Patient B"
        );

        server_task.abort();
    }

    /// Regression (#42 M7 + M8):
    /// 1. Empty/whitespace query short-circuits with ZERO embedding HTTP calls.
    /// 2. `make_throttled_progress` is strictly monotonic (never regresses or
    ///    emits after completion).
    /// 3. BM25 fallback emits terminal `(total, total)` progress so UI never
    ///    stalls in `'indexing'`.
    #[tokio::test]
    async fn empty_query_skips_http_and_progress_is_monotonic_with_terminal_bm25_fallback() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        // 1. Monotonicity unit check on `make_throttled_progress`.
        let recorded = Arc::new(StdMutex::new(Vec::<(usize, usize)>::new()));
        let rec_cb = Arc::clone(&recorded);
        let throttled = make_throttled_progress(Some(Arc::new(move |done, total| {
            rec_cb.lock().unwrap().push((done, total));
        })));
        throttled(0, 100);
        // Simulate out-of-order concurrent completions + duplicate completion.
        throttled(100, 100);
        throttled(64, 100);
        throttled(100, 100);
        assert_eq!(
            *recorded.lock().unwrap(),
            vec![(0, 100), (100, 100)],
            "progress must never regress or re-emit after completion"
        );

        // 2. Empty/whitespace query skips HTTP calls on a populated hybrid index.
        let ok_server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/embeddings"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "data": [{ "embedding": [1.0, 0.0] }]
            })))
            .mount(&ok_server)
            .await;

        let emb =
            EmbeddingGenerator::new_openai_compatible(Some(&ok_server.uri()), None).expect("emb");
        let idx = ChatDocIndex::build(&[doc("note.pdf", "creatinine 112")], emb)
            .await
            .expect("build");
        let reqs_after_build = ok_server.received_requests().await.unwrap().len();
        assert_eq!(reqs_after_build, 1);

        let empty_res = idx.retrieve("   \n\t ").await.expect("empty query");
        assert!(empty_res.excerpts.is_empty());
        assert!(!empty_res.bm25_only);
        assert_eq!(
            ok_server.received_requests().await.unwrap().len(),
            reqs_after_build,
            "whitespace query must issue zero embedding HTTP requests"
        );

        // 3. BM25 fallback build emits both (0, total) and terminal (total, total).
        let fail_server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/embeddings"))
            .respond_with(ResponseTemplate::new(404).set_body_string("model not found"))
            .mount(&fail_server)
            .await;

        let fallback_progress = Arc::new(StdMutex::new(Vec::<(usize, usize)>::new()));
        let fb_cb = Arc::clone(&fallback_progress);
        let fail_emb =
            EmbeddingGenerator::new_openai_compatible(Some(&fail_server.uri()), None).expect("emb");
        let fail_idx = ChatDocIndex::build_with_progress(
            &[doc("labs.pdf", &"clinical value ".repeat(250))],
            fail_emb,
            Some(Arc::new(move |done, total| {
                fb_cb.lock().unwrap().push((done, total));
            })),
        )
        .await
        .expect("bm25 fallback build");
        assert!(fail_idx.is_bm25_only());

        let fb_events = fallback_progress.lock().unwrap();
        assert!(fb_events.len() >= 2, "got {fb_events:?}");
        let total = fb_events[0].1;
        assert_eq!(fb_events[0], (0, total));
        assert_eq!(
            *fb_events.last().unwrap(),
            (total, total),
            "BM25 fallback must emit terminal (total, total) progress"
        );
    }
}
