use std::sync::Arc;

use uuid::Uuid;

use medical_core::types::rag::{DocumentChunk, RagChunkMetadata, RagResult, SearchSource};
use medical_db::Database;
use medical_db::vectors::VectorsRepo;

use crate::RagError;
use crate::mmr::cosine_similarity;

/// Vector store backed by SQLite via `medical_db::vectors::VectorsRepo`.
///
/// Stores document chunk embeddings and performs brute-force cosine similarity
/// search over all stored embeddings.
#[derive(Clone)]
pub struct VectorStore {
    db: Arc<Database>,
}

impl VectorStore {
    /// Create a new `VectorStore` backed by the given database.
    pub fn new(db: Arc<Database>) -> Self {
        Self { db }
    }

    /// Persist a document chunk with its embedding into SQLite.
    pub fn store_chunk(&self, chunk: &DocumentChunk) -> Result<(), RagError> {
        let conn = self
            .db
            .conn()
            .map_err(|e| RagError::Database(e.to_string()))?;

        let metadata_json = serde_json::to_string(&chunk.metadata)
            .map_err(|e| RagError::Database(format!("failed to serialize metadata: {e}")))?;

        let embedding_ref: Option<&[f32]> = if chunk.embedding.is_empty() {
            None
        } else {
            Some(&chunk.embedding)
        };

        VectorsRepo::insert_chunk(
            &conn,
            &chunk.id.to_string(),
            &chunk.document_id.to_string(),
            &chunk.content,
            embedding_ref,
            chunk.chunk_index as i64,
            &metadata_json,
        )
        .map_err(|e| RagError::Database(e.to_string()))?;

        Ok(())
    }

    /// Persist a batch of document chunks in a single SQLite transaction.
    ///
    /// Preserves rowids on conflict (`ON CONFLICT(id) DO UPDATE`), so callers
    /// can populate text + FTS5 first (`embedding: vec![]`) and later upsert
    /// embeddings for the same chunk IDs without losing FTS5 consistency.
    pub fn store_chunks(&self, chunks: &[DocumentChunk]) -> Result<(), RagError> {
        if chunks.is_empty() {
            return Ok(());
        }
        let conn = self
            .db
            .conn()
            .map_err(|e| RagError::Database(e.to_string()))?;
        let tx = medical_db::unchecked_transaction_immediate(&conn)
            .map_err(|e| RagError::Database(e.to_string()))?;

        for chunk in chunks {
            let metadata_json = serde_json::to_string(&chunk.metadata)
                .map_err(|e| RagError::Database(format!("failed to serialize metadata: {e}")))?;

            let embedding_ref: Option<&[f32]> = if chunk.embedding.is_empty() {
                None
            } else {
                Some(&chunk.embedding)
            };

            VectorsRepo::insert_chunk(
                &tx,
                &chunk.id.to_string(),
                &chunk.document_id.to_string(),
                &chunk.content,
                embedding_ref,
                chunk.chunk_index as i64,
                &metadata_json,
            )
            .map_err(|e| RagError::Database(e.to_string()))?;
        }

        tx.commit().map_err(|e| RagError::Database(e.to_string()))?;
        Ok(())
    }

    /// Update only the `embedding` BLOB column for existing chunks in a single
    /// transaction without touching `content` or re-firing `chunks_fts_update`.
    pub fn update_embeddings(&self, updates: &[(Uuid, Vec<f32>)]) -> Result<usize, RagError> {
        if updates.is_empty() {
            return Ok(0);
        }
        let conn = self
            .db
            .conn()
            .map_err(|e| RagError::Database(e.to_string()))?;
        let pairs: Vec<(String, &[f32])> = updates
            .iter()
            .map(|(id, emb)| (id.to_string(), emb.as_slice()))
            .collect();
        VectorsRepo::update_embeddings(&conn, &pairs).map_err(|e| RagError::Database(e.to_string()))
    }

    /// Load `(chunk_id, content)` for chunks that currently have no embedding,
    /// enabling in-place vector backfill without retaining duplicate text copies.
    pub fn get_unembedded_chunks(&self) -> Result<Vec<(Uuid, String)>, RagError> {
        let conn = self
            .db
            .conn()
            .map_err(|e| RagError::Database(e.to_string()))?;
        let rows = VectorsRepo::get_unembedded_chunks(&conn)
            .map_err(|e| RagError::Database(e.to_string()))?;
        let mut out = Vec::with_capacity(rows.len());
        for (id_str, content) in rows {
            let id = Uuid::parse_str(&id_str)
                .map_err(|e| RagError::Database(format!("invalid chunk uuid: {e}")))?;
            out.push((id, content));
        }
        Ok(out)
    }

    /// Search for the closest chunks to a query embedding vector.
    ///
    /// Loads embedding vectors (no content) from the database, computes
    /// cosine similarity against each, filters by `threshold`, keeps the
    /// top `top_k` via a bounded selection, then hydrates content only for
    /// those winners. This avoids loading the entire corpus's content
    /// strings into memory on every query.
    pub fn search(
        &self,
        query_embedding: &[f32],
        top_k: usize,
        threshold: f32,
    ) -> Result<Vec<RagResult>, RagError> {
        if top_k == 0 || query_embedding.is_empty() {
            return Ok(vec![]);
        }

        let conn = self
            .db
            .conn()
            .map_err(|e| RagError::Database(e.to_string()))?;

        // Phase 1: score only (no content loaded — avoids deserializing
        // large text strings for the entire corpus).
        let vectors = VectorsRepo::get_all_embedding_vectors(&conn)
            .map_err(|e| RagError::Database(e.to_string()))?;

        let mut scored: Vec<(f32, &medical_db::vectors::EmbeddingVectorRecord)> = vectors
            .iter()
            .map(|rec| {
                let sim = cosine_similarity(query_embedding, &rec.embedding);
                (sim, rec)
            })
            .filter(|(sim, _)| sim.is_finite() && *sim >= threshold)
            .collect();

        // Bounded O(N + k log k) top-k selection with deterministic tie-breaking.
        let cmp_scored =
            |a: &(f32, &medical_db::vectors::EmbeddingVectorRecord),
             b: &(f32, &medical_db::vectors::EmbeddingVectorRecord)| {
                b.0.total_cmp(&a.0).then_with(|| a.1.id.cmp(&b.1.id))
            };
        if scored.len() > top_k {
            scored.select_nth_unstable_by(top_k, cmp_scored);
            scored.truncate(top_k);
        }
        scored.sort_by(cmp_scored);

        if scored.is_empty() {
            return Ok(vec![]);
        }

        // Phase 2: hydrate content only for the top-k winners.
        let ids: Vec<String> = scored.iter().map(|(_, r)| r.id.clone()).collect();
        let content_map = VectorsRepo::get_content_by_ids(&conn, &ids)
            .map_err(|e| RagError::Database(e.to_string()))?;

        let results = scored
            .into_iter()
            .map(|(score, rec)| {
                let chunk_id = Uuid::parse_str(&rec.id).unwrap_or(Uuid::nil());
                let content = content_map.get(&rec.id).cloned().unwrap_or_default();

                RagResult {
                    chunk_id,
                    document_id: Uuid::parse_str(&rec.document_id).unwrap_or(Uuid::nil()),
                    content,
                    score,
                    source: SearchSource::Vector,
                    metadata: RagChunkMetadata {
                        document_title: None,
                        chunk_index: 0,
                        total_chunks: 0,
                        page_number: None,
                    },
                }
            })
            .collect();

        Ok(results)
    }

    /// Delete all chunks belonging to a document.
    pub fn delete_document(&self, document_id: &Uuid) -> Result<(), RagError> {
        let conn = self
            .db
            .conn()
            .map_err(|e| RagError::Database(e.to_string()))?;

        VectorsRepo::delete_by_document(&conn, &document_id.to_string())
            .map_err(|e| RagError::Database(e.to_string()))?;

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_db() -> Arc<Database> {
        Arc::new(Database::open_in_memory().expect("open in-memory DB"))
    }

    fn make_chunk(
        id: u128,
        doc_id: u128,
        content: &str,
        embedding: Vec<f32>,
        index: u32,
    ) -> DocumentChunk {
        DocumentChunk {
            id: Uuid::from_u128(id),
            document_id: Uuid::from_u128(doc_id),
            content: content.to_string(),
            embedding,
            chunk_index: index,
            metadata: RagChunkMetadata {
                document_title: Some("Test Document".to_string()),
                chunk_index: index,
                total_chunks: 1,
                page_number: None,
            },
        }
    }

    #[test]
    fn store_and_search_returns_results() {
        let db = make_db();
        let store = VectorStore::new(db);

        // Store two chunks with different embeddings
        let chunk1 = make_chunk(1, 100, "diabetes management", vec![1.0, 0.0, 0.0], 0);
        let chunk2 = make_chunk(2, 100, "hypertension treatment", vec![0.0, 1.0, 0.0], 1);
        let chunk3 = make_chunk(3, 200, "diabetes insulin therapy", vec![0.9, 0.1, 0.0], 0);

        store.store_chunk(&chunk1).expect("store chunk1");
        store.store_chunk(&chunk2).expect("store chunk2");
        store.store_chunk(&chunk3).expect("store chunk3");

        // Search with an embedding close to chunk1 and chunk3
        let query = vec![1.0, 0.0, 0.0];
        let results = store.search(&query, 10, 0.0).expect("search");

        assert!(!results.is_empty(), "should return at least one result");
        // chunk1 should be ranked first (exact match)
        assert_eq!(results[0].chunk_id, Uuid::from_u128(1));
        assert!(
            (results[0].score - 1.0).abs() < 1e-5,
            "exact match should have score ~1.0"
        );
    }

    #[test]
    fn search_respects_threshold() {
        let db = make_db();
        let store = VectorStore::new(db);

        let chunk1 = make_chunk(1, 100, "relevant content", vec![1.0, 0.0], 0);
        let chunk2 = make_chunk(2, 100, "irrelevant content", vec![0.0, 1.0], 1);

        store.store_chunk(&chunk1).expect("store chunk1");
        store.store_chunk(&chunk2).expect("store chunk2");

        // With a high threshold, only the highly similar chunk should be returned
        let query = vec![1.0, 0.0];
        let results = store.search(&query, 10, 0.9).expect("search");

        assert_eq!(results.len(), 1);
        assert_eq!(results[0].chunk_id, Uuid::from_u128(1));
    }

    #[test]
    fn search_respects_top_k() {
        let db = make_db();
        let store = VectorStore::new(db);

        for i in 0..5 {
            let chunk = make_chunk(i, 100, &format!("chunk {i}"), vec![1.0, 0.0], i as u32);
            store.store_chunk(&chunk).expect("store chunk");
        }

        let query = vec![1.0, 0.0];
        let results = store.search(&query, 2, 0.0).expect("search");
        assert_eq!(results.len(), 2);
    }

    #[test]
    fn search_orders_by_score_descending() {
        let db = make_db();
        let store = VectorStore::new(db);

        // Embeddings with decreasing similarity to [1, 0, 0]
        let chunk1 = make_chunk(1, 100, "most similar", vec![1.0, 0.0, 0.0], 0);
        let chunk2 = make_chunk(2, 100, "somewhat similar", vec![0.7, 0.7, 0.0], 1);
        let chunk3 = make_chunk(3, 100, "least similar", vec![0.0, 0.0, 1.0], 2);

        store.store_chunk(&chunk1).expect("store");
        store.store_chunk(&chunk2).expect("store");
        store.store_chunk(&chunk3).expect("store");

        let query = vec![1.0, 0.0, 0.0];
        let results = store.search(&query, 10, 0.0).expect("search");

        assert_eq!(results.len(), 3);
        assert!(results[0].score >= results[1].score);
        assert!(results[1].score >= results[2].score);
    }

    #[test]
    fn delete_document_removes_chunks() {
        let db = make_db();
        let store = VectorStore::new(db);

        let doc_id: u128 = 100;
        let chunk1 = make_chunk(1, doc_id, "chunk a", vec![1.0, 0.0], 0);
        let chunk2 = make_chunk(2, doc_id, "chunk b", vec![0.0, 1.0], 1);
        let chunk3 = make_chunk(3, 200, "other doc chunk", vec![0.5, 0.5], 0);

        store.store_chunk(&chunk1).expect("store");
        store.store_chunk(&chunk2).expect("store");
        store.store_chunk(&chunk3).expect("store");

        store
            .delete_document(&Uuid::from_u128(doc_id))
            .expect("delete");

        // Only chunk3 (from doc 200) should remain
        let query = vec![1.0, 0.0];
        let results = store.search(&query, 10, 0.0).expect("search");
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].chunk_id, Uuid::from_u128(3));
    }

    #[test]
    fn search_empty_store_returns_empty() {
        let db = make_db();
        let store = VectorStore::new(db);

        let query = vec![1.0, 0.0, 0.0];
        let results = store.search(&query, 10, 0.0).expect("search");
        assert!(results.is_empty());
    }

    #[test]
    fn store_chunks_supports_fts_first_then_embedding_upsert() {
        let db = make_db();
        let store = VectorStore::new(Arc::clone(&db));
        let bm25 = crate::bm25::Bm25Search::new(Arc::clone(&db));

        // Phase 1: insert text-only chunks (no embeddings) to populate FTS5 first.
        let c1 = make_chunk(10, 500, "patient creatinine 112", vec![], 0);
        let c2 = make_chunk(11, 500, "patient hemoglobin 140", vec![], 1);
        store
            .store_chunks(&[c1.clone(), c2.clone()])
            .expect("phase 1");

        // FTS5 is immediately searchable while vector search has no embeddings yet.
        assert_eq!(bm25.search("creatinine", 5).expect("bm25").len(), 1);
        assert!(store.search(&[1.0, 0.0], 5, 0.0).expect("vec").is_empty());

        // Phase 2: backfill embeddings in place without touching content or FTS5.
        let unembedded = store.get_unembedded_chunks().expect("unembedded");
        assert_eq!(unembedded.len(), 2);
        let updated = store
            .update_embeddings(&[(c1.id, vec![1.0, 0.0]), (c2.id, vec![0.0, 1.0])])
            .expect("phase 2 embedding-only update");
        assert_eq!(updated, 2);
        assert!(store.get_unembedded_chunks().expect("none left").is_empty());

        // Both vector and FTS5 searches work with no duplicate rows.
        let vec_hits = store.search(&[1.0, 0.0], 5, 0.5).expect("vec after update");
        assert_eq!(vec_hits.len(), 1);
        assert_eq!(vec_hits[0].chunk_id, Uuid::from_u128(10));
        assert_eq!(
            bm25.search("creatinine", 5)
                .expect("bm25 after update")
                .len(),
            1
        );
    }

    #[test]
    fn search_short_circuits_empty_or_zero_k_and_tie_breaks_deterministically() {
        let db = make_db();
        let store = VectorStore::new(db);

        // Insert tied chunks in reverse UUID order to exercise `select_nth_unstable_by`
        // + deterministic `id` tie-breaking.
        for id in [50_u128, 10, 40, 20, 30] {
            let chunk = make_chunk(id, 100, &format!("chunk {id}"), vec![1.0, 0.0], 0);
            store.store_chunk(&chunk).expect("store");
        }

        assert!(
            store
                .search(&[1.0, 0.0], 0, 0.0)
                .expect("zero k")
                .is_empty()
        );
        assert!(store.search(&[], 5, 0.0).expect("empty query").is_empty());

        let top3 = store.search(&[1.0, 0.0], 3, 0.5).expect("top 3");
        let ids: Vec<Uuid> = top3.iter().map(|r| r.chunk_id).collect();
        assert_eq!(
            ids,
            vec![
                Uuid::from_u128(10),
                Uuid::from_u128(20),
                Uuid::from_u128(30)
            ],
            "equal-score ties must select and order deterministically by id"
        );
    }
}
