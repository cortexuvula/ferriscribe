//! CRUD operations for the `document_chunks` table (RAG vector store).

use std::collections::HashMap;

use rusqlite::{Connection, OptionalExtension, params};

use crate::DbResult;

/// Decode a native-endian `f32` embedding BLOB directly from a byte slice
/// without requiring 4-byte pointer alignment. Returns `None` when the byte
/// length is not a multiple of `size_of::<f32>()`.
fn decode_embedding_blob(blob: &[u8]) -> Option<Vec<f32>> {
    let (chunks, remainder) = blob.as_chunks::<4>();
    if !remainder.is_empty() {
        return None;
    }
    Some(chunks.iter().copied().map(f32::from_ne_bytes).collect())
}

/// A single document chunk with its embedding vector.
///
/// The `embedding` field is `None` when the chunk has not yet been embedded.
#[derive(Debug, Clone)]
pub struct DocumentChunk {
    pub id: String,
    pub document_id: String,
    pub content: String,
    pub embedding: Option<Vec<f32>>,
    pub chunk_index: i64,
    pub metadata: String,
    pub created_at: String,
}

/// Lightweight record returned by [`VectorsRepo::get_all_embeddings`].
///
/// Only includes chunks that have a non-NULL embedding.
#[derive(Debug, Clone)]
pub struct EmbeddingRecord {
    pub id: String,
    pub document_id: String,
    pub content: String,
    pub embedding: Vec<f32>,
}

/// Lightweight record for the scoring-only pass of vector search —
/// excludes content to avoid loading large strings for the whole corpus.
/// Content is hydrated only for the top-k winners via [`VectorsRepo::get_content_by_ids`].
#[derive(Debug, Clone)]
pub struct EmbeddingVectorRecord {
    pub id: String,
    pub document_id: String,
    pub embedding: Vec<f32>,
}

/// Result of an FTS5 full-text search via [`VectorsRepo::search_fts`].
///
/// Higher `rank` values indicate better matches (BM25 score negated so
/// higher = better).
#[derive(Debug, Clone)]
pub struct FtsResult {
    pub id: String,
    /// Owning document for the chunk — lets BM25 results carry the same
    /// document identity as vector results (used for chat citations).
    pub document_id: String,
    pub content: String,
    pub rank: f64,
}

/// Repository for the `document_chunks` table (RAG vector store).
///
/// Stores text chunks with optional `f32` embedding vectors serialized as
/// `BLOB` via `bytemuck`. Also provides FTS5 full-text search through the
/// companion `chunks_fts` virtual table.
pub struct VectorsRepo;

impl VectorsRepo {
    pub fn new() -> Self {
        Self
    }

    // ------------------------------------------------------------------
    // Write operations
    // ------------------------------------------------------------------

    /// Insert (or replace) a document chunk with an optional embedding.
    /// Insert or update a single document chunk (preserving its `rowid` on
    /// conflict so the external-content `chunks_fts_update` trigger fires
    /// cleanly instead of leaving stale FTS5 postings behind).
    pub fn insert_chunk(
        conn: &Connection,
        id: &str,
        document_id: &str,
        content: &str,
        embedding: Option<&[f32]>,
        chunk_index: i64,
        metadata: &str,
    ) -> DbResult<()> {
        let blob: Option<Vec<u8>> = embedding.map(|e| bytemuck::cast_slice(e).to_vec());

        conn.execute(
            "INSERT INTO document_chunks
                (id, document_id, content, embedding, chunk_index, metadata)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(id) DO UPDATE SET
                document_id = excluded.document_id,
                content = excluded.content,
                embedding = excluded.embedding,
                chunk_index = excluded.chunk_index,
                metadata = excluded.metadata",
            params![id, document_id, content, blob, chunk_index, metadata],
        )?;
        Ok(())
    }

    /// Ensure the `chunks_fts_update` trigger is scoped to `AFTER UPDATE OF content`
    /// so embedding-only backfills (`UPDATE document_chunks SET embedding = ...`)
    /// do not unnecessarily delete and re-index every FTS5 row.
    ///
    /// Safe to call repeatedly: becomes a fast read-only check once scoped.
    pub fn ensure_fts_update_trigger_scoped(conn: &Connection) -> DbResult<()> {
        let existing_sql: Option<String> = conn
            .query_row(
                "SELECT sql FROM sqlite_master WHERE type = 'trigger' AND name = 'chunks_fts_update'",
                [],
                |r| r.get(0),
            )
            .optional()?;

        let Some(sql) = existing_sql else {
            return Ok(());
        };
        if sql.to_ascii_lowercase().contains("update of content") {
            return Ok(());
        }

        let rescore_sql = "DROP TRIGGER IF EXISTS chunks_fts_update;
            CREATE TRIGGER chunks_fts_update
            AFTER UPDATE OF content ON document_chunks BEGIN
                INSERT INTO chunks_fts(chunks_fts, rowid, content)
                VALUES ('delete', old.rowid, old.content);
                INSERT INTO chunks_fts(rowid, content)
                VALUES (new.rowid, new.content);
            END;";

        if conn.is_autocommit() {
            let tx = crate::unchecked_transaction_immediate(conn)?;
            tx.execute_batch(rescore_sql)?;
            tx.commit()?;
        } else {
            conn.execute_batch(rescore_sql)?;
        }
        Ok(())
    }

    /// Update only the `embedding` BLOB column for existing chunks without
    /// rewriting `content` or re-firing `chunks_fts_update`.
    ///
    /// Ensures `chunks_fts_update` is scoped to `UPDATE OF content` first so
    /// FTS5 postings remain completely untouched. Runs in an `IMMEDIATE`
    /// transaction when `conn` is in autocommit mode, or joins the caller's
    /// active transaction. Returns the number of rows updated.
    pub fn update_embeddings<S, E>(conn: &Connection, updates: &[(S, E)]) -> DbResult<usize>
    where
        S: AsRef<str>,
        E: AsRef<[f32]>,
    {
        if updates.is_empty() {
            return Ok(0);
        }
        Self::ensure_fts_update_trigger_scoped(conn)?;

        let apply = |c: &Connection| -> DbResult<usize> {
            let mut stmt =
                c.prepare_cached("UPDATE document_chunks SET embedding = ?1 WHERE id = ?2")?;
            let mut updated = 0usize;
            for (id, emb) in updates {
                let slice = emb.as_ref();
                let blob: Option<&[u8]> = if slice.is_empty() {
                    None
                } else {
                    Some(bytemuck::cast_slice(slice))
                };
                updated += stmt.execute(params![blob, id.as_ref()])?;
            }
            Ok(updated)
        };

        if conn.is_autocommit() {
            let tx = crate::unchecked_transaction_immediate(conn)?;
            let count = apply(&tx)?;
            tx.commit()?;
            Ok(count)
        } else {
            apply(conn)
        }
    }

    /// Return `(id, content)` for all chunks whose `embedding` is currently
    /// `NULL` (excluding soft-deleted recordings), ordered by `rowid ASC`.
    /// Used for in-place vector backfills without retaining a duplicate
    /// in-memory copy of chunk texts.
    pub fn get_unembedded_chunks(conn: &Connection) -> DbResult<Vec<(String, String)>> {
        let mut stmt = conn.prepare(
            "SELECT dc.id, dc.content
             FROM document_chunks dc
             LEFT JOIN recordings r ON r.id = dc.document_id
             WHERE dc.embedding IS NULL
               AND r.deleted_at IS NULL
             ORDER BY dc.rowid ASC",
        )?;
        let rows = stmt
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// Transactionally rebuild `chunks_fts` from authoritative `document_chunks`
    /// rows to repair any historical FTS5 index drift.
    pub fn rebuild_fts(conn: &Connection) -> DbResult<()> {
        conn.execute("INSERT INTO chunks_fts(chunks_fts) VALUES('rebuild')", [])?;
        Ok(())
    }

    /// One-time durable FTS5 repair for existing installations upgraded from
    /// the historical `INSERT OR REPLACE` upsert path (#31 / R2-8). Runs
    /// `chunks_fts` rebuild and persists the completion marker inside a single
    /// `IMMEDIATE` transaction so existing orphan postings are repaired once.
    pub fn ensure_fts_repaired_once(conn: &Connection) -> DbResult<bool> {
        const MARKER_KEY: &str = "chunks_fts_repaired_v1";
        if crate::settings::SettingsRepo::get(conn, MARKER_KEY)?.as_deref() == Some("1") {
            return Ok(false);
        }
        let tx = crate::unchecked_transaction_immediate(conn)?;
        if crate::settings::SettingsRepo::get(&tx, MARKER_KEY)?.as_deref() == Some("1") {
            return Ok(false);
        }
        Self::rebuild_fts(&tx)?;
        crate::settings::SettingsRepo::set(&tx, MARKER_KEY, "1")?;
        tx.commit()?;
        Ok(true)
    }

    // ------------------------------------------------------------------
    // Read operations
    // ------------------------------------------------------------------

    /// Return every chunk that has a non-NULL embedding.
    ///
    /// Each `BLOB` is deserialised back into `Vec<f32>` via `bytemuck`.
    /// Chunks without embeddings are excluded. Chunks whose embedding BLOB
    /// cannot be deserialised (e.g. wrong length / corrupt) are skipped with
    /// a warning rather than silently returning an empty vector, which would
    /// pollute search results with a zero-similarity entry.
    pub fn get_all_embeddings(conn: &Connection) -> DbResult<Vec<EmbeddingRecord>> {
        let mut stmt = conn.prepare(
            "SELECT dc.id, dc.document_id, dc.content, dc.embedding
             FROM document_chunks dc
             LEFT JOIN recordings r ON r.id = dc.document_id
             WHERE dc.embedding IS NOT NULL
               AND r.deleted_at IS NULL",
        )?;

        // Stream directly from SQLite's row buffer without allocating an
        // intermediate `Vec<u8>` per row, and decode via `chunks_exact(4)`
        // (alignment-independent). Corrupt BLOBs are skipped individually.
        let mut rows = Vec::new();
        let mut query_rows = stmt.query([])?;
        while let Some(row) = query_rows.next()? {
            let id: String = row.get(0)?;
            let document_id: String = row.get(1)?;
            let blob = row.get_ref(3)?.as_blob().map_err(|e| {
                rusqlite::Error::FromSqlConversionFailure(
                    3,
                    rusqlite::types::Type::Blob,
                    Box::new(e),
                )
            })?;
            let Some(embedding) = decode_embedding_blob(blob) else {
                tracing::warn!(
                    doc_len = blob.len(),
                    chunk_id = %id,
                    "corrupt embedding blob, skipping"
                );
                continue;
            };
            let content: String = row.get(2)?;
            rows.push(EmbeddingRecord {
                id,
                document_id,
                content,
                embedding,
            });
        }

        Ok(rows)
    }

    /// Return every chunk's id, document_id, and embedding (no content).
    ///
    /// Used by the vector search's first phase (score-only pass) to avoid
    /// loading potentially large content strings for the entire corpus.
    /// Content is fetched only for the top-k winners via [`get_content_by_ids`].
    /// Corrupt embedding BLOBs are skipped with a warning (same policy as
    /// [`get_all_embeddings`]).
    pub fn get_all_embedding_vectors(conn: &Connection) -> DbResult<Vec<EmbeddingVectorRecord>> {
        let mut stmt = conn.prepare(
            "SELECT dc.id, dc.document_id, dc.embedding
             FROM document_chunks dc
             LEFT JOIN recordings r ON r.id = dc.document_id
             WHERE dc.embedding IS NOT NULL
               AND r.deleted_at IS NULL",
        )?;

        // Decode directly from the SQLite row buffer (`as_blob()`) without
        // allocating an intermediate `Vec<u8>` for every chunk, avoiding both
        // 2x peak memory and `bytemuck::try_cast_slice` alignment requirements.
        let mut rows = Vec::new();
        let mut query_rows = stmt.query([])?;
        while let Some(row) = query_rows.next()? {
            let id: String = row.get(0)?;
            let document_id: String = row.get(1)?;
            let blob = row.get_ref(2)?.as_blob().map_err(|e| {
                rusqlite::Error::FromSqlConversionFailure(
                    2,
                    rusqlite::types::Type::Blob,
                    Box::new(e),
                )
            })?;
            let Some(embedding) = decode_embedding_blob(blob) else {
                tracing::warn!(
                    doc_len = blob.len(),
                    chunk_id = %id,
                    "corrupt embedding blob, skipping"
                );
                continue;
            };
            rows.push(EmbeddingVectorRecord {
                id,
                document_id,
                embedding,
            });
        }

        Ok(rows)
    }

    /// Fetch content for specific chunk IDs (used after the top-k scoring
    /// pass to hydrate only the winning results).
    pub fn get_content_by_ids(
        conn: &Connection,
        ids: &[String],
    ) -> DbResult<HashMap<String, String>> {
        if ids.is_empty() {
            return Ok(HashMap::new());
        }
        let placeholders = ids.iter().map(|_| "?").collect::<Vec<_>>().join(",");
        let sql = format!(
            "SELECT dc.id, dc.content
             FROM document_chunks dc
             LEFT JOIN recordings r ON r.id = dc.document_id
             WHERE dc.id IN ({placeholders})
               AND r.deleted_at IS NULL"
        );
        let mut stmt = conn.prepare(&sql)?;
        let params: Vec<&dyn rusqlite::ToSql> =
            ids.iter().map(|s| s as &dyn rusqlite::ToSql).collect();
        let rows = stmt
            .query_map(params.as_slice(), |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows.into_iter().collect())
    }

    /// Retrieve all chunks belonging to a given document, ordered by
    /// `chunk_index ASC`.
    ///
    /// A corrupt embedding BLOB (one whose byte length is not a multiple of
    /// 4) surfaces as an error rather than silently returning an empty
    /// vector — unlike the `get_all_embeddings` bulk loaders, this is a
    /// targeted single-document read where the caller should know the data
    /// is damaged.
    pub fn get_by_document(conn: &Connection, document_id: &str) -> DbResult<Vec<DocumentChunk>> {
        let mut stmt = conn.prepare(
            "SELECT id, document_id, content, embedding, chunk_index, metadata, created_at
             FROM document_chunks
             WHERE document_id = ?1
             ORDER BY chunk_index ASC",
        )?;

        let rows = stmt
            .query_map([document_id], |row| {
                let embedding = match row.get_ref(3)? {
                    rusqlite::types::ValueRef::Null => None,
                    rusqlite::types::ValueRef::Blob(b) => match decode_embedding_blob(b) {
                        Some(vec) => Some(vec),
                        None => {
                            tracing::warn!(doc_len = b.len(), "corrupt embedding blob");
                            return Err(rusqlite::Error::FromSqlConversionFailure(
                                3,
                                rusqlite::types::Type::Blob,
                                Box::<dyn std::error::Error + Send + Sync>::from(format!(
                                    "corrupt embedding: byte length {} is not a multiple of 4",
                                    b.len()
                                )),
                            ));
                        }
                    },
                    other => {
                        return Err(rusqlite::Error::InvalidColumnType(
                            3,
                            "embedding".to_string(),
                            other.data_type(),
                        ));
                    }
                };

                Ok(DocumentChunk {
                    id: row.get(0)?,
                    document_id: row.get(1)?,
                    content: row.get(2)?,
                    embedding,
                    chunk_index: row.get(4)?,
                    metadata: row.get(5)?,
                    created_at: row.get(6)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;

        Ok(rows)
    }

    /// Total number of rows in `document_chunks` (with or without embeddings).
    pub fn count(conn: &Connection) -> DbResult<u32> {
        let n: i64 = conn.query_row("SELECT COUNT(*) FROM document_chunks", [], |r| r.get(0))?;
        Ok(n as u32)
    }

    /// Full-text search via the FTS5 index.
    ///
    /// Quotes natural-language terms as literal FTS5 phrases (matching
    /// `SearchRepo::search`) and caps the query to a bounded term budget so
    /// hyphenated clinical terms (`covid-19`), punctuation, or oversized input
    /// never trigger FTS5 syntax errors or parser abuse.
    pub fn search_fts(conn: &Connection, query: &str, top_k: u32) -> DbResult<Vec<FtsResult>> {
        const MAX_FTS_TERMS: usize = 64;
        let bounded: String = query
            .split_whitespace()
            .take(MAX_FTS_TERMS)
            .collect::<Vec<_>>()
            .join(" ");
        let Some(fts_query) = crate::search::literal_phrase_match(&bounded) else {
            return Ok(Vec::new());
        };
        let mut stmt = conn.prepare_cached(
            "SELECT dc.id, dc.document_id, dc.content, f.rank
             FROM chunks_fts f
             JOIN document_chunks dc ON dc.rowid = f.rowid
             LEFT JOIN recordings r ON r.id = dc.document_id
             WHERE chunks_fts MATCH ?1
               AND r.deleted_at IS NULL
             ORDER BY f.rank
             LIMIT ?2",
        )?;

        let rows = stmt
            .query_map(params![fts_query, top_k], |row| {
                Ok(FtsResult {
                    id: row.get(0)?,
                    document_id: row.get(1)?,
                    content: row.get(2)?,
                    rank: row.get(3)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;

        Ok(rows)
    }

    // ------------------------------------------------------------------
    // Delete operations
    // ------------------------------------------------------------------

    /// Delete all chunks belonging to a document.
    ///
    /// Returns the number of rows removed (0 if the document had no chunks).
    ///
    /// FTS drift repair: `chunks_fts` is an EXTERNAL-CONTENT index derived
    /// from the authoritative `document_chunks` rows. A chunk row whose
    /// index entry has gone missing (historical drift — e.g. a past
    /// de-index-without-row-delete) makes the `chunks_fts_delete` trigger's
    /// 'delete' command run against absent index state, which FTS5 rejects
    /// with SQLITE_CORRUPT ("database disk image is malformed"). That error
    /// aborts the CALLER's whole transaction — for the manual "Purge Now"
    /// purge this was the deterministic "Couldn't purge Trash: unexpected
    /// error" failure. Before deleting, rebuild ONLY the missing entries
    /// from the authoritative rows (same guarded re-index discipline the
    /// recordings side uses — see `RecordingsRepo::purge_soft_deleted_core`
    /// and `restore_row_within_tx`'s membership probe; the `_docsize` shadow
    /// table is the membership oracle). Any error still propagates: this
    /// repair rebuilds a derived index, it never weakens failure semantics,
    /// and it never touches surviving rows of other documents.
    pub fn delete_by_document(conn: &Connection, document_id: &str) -> DbResult<u32> {
        {
            let mut repair = conn.prepare_cached(
                "INSERT INTO chunks_fts(rowid, content)
                 SELECT c.rowid, c.content
                   FROM document_chunks c
                  WHERE c.document_id = ?1
                    AND NOT EXISTS (
                        SELECT 1 FROM chunks_fts_docsize d WHERE d.rowid = c.rowid
                    )",
            )?;
            repair.execute([document_id])?;
        }
        let mut del = conn.prepare_cached("DELETE FROM document_chunks WHERE document_id = ?1")?;
        let deleted = del.execute([document_id])?;
        Ok(deleted as u32)
    }
}

impl Default for VectorsRepo {
    fn default() -> Self {
        Self::new()
    }
}

// ======================================================================
// Tests
// ======================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use crate::migrations::MigrationEngine;
    use rusqlite::Connection;

    fn migrated_conn() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        MigrationEngine::migrate(&conn).unwrap();
        conn
    }

    #[test]
    fn insert_and_count() {
        let conn = migrated_conn();
        assert_eq!(VectorsRepo::count(&conn).unwrap(), 0);

        VectorsRepo::insert_chunk(
            &conn,
            "c1",
            "doc1",
            "Hello world",
            Some(&[1.0, 2.0, 3.0]),
            0,
            "{}",
        )
        .unwrap();

        assert_eq!(VectorsRepo::count(&conn).unwrap(), 1);
    }

    #[test]
    fn insert_and_retrieve_embedding() {
        let conn = migrated_conn();
        let emb = vec![0.1_f32, 0.2, 0.3, 0.4];

        VectorsRepo::insert_chunk(&conn, "c1", "doc1", "test content", Some(&emb), 0, "{}")
            .unwrap();

        let all = VectorsRepo::get_all_embeddings(&conn).unwrap();
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].id, "c1");
        assert_eq!(all[0].content, "test content");
        assert_eq!(all[0].embedding, emb);
    }

    #[test]
    fn null_embedding_excluded_from_get_all() {
        let conn = migrated_conn();

        // Insert one with embedding, one without.
        VectorsRepo::insert_chunk(
            &conn,
            "c1",
            "doc1",
            "has embedding",
            Some(&[1.0, 2.0]),
            0,
            "{}",
        )
        .unwrap();
        VectorsRepo::insert_chunk(&conn, "c2", "doc1", "no embedding", None, 1, "{}").unwrap();

        let all = VectorsRepo::get_all_embeddings(&conn).unwrap();
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].id, "c1");
    }

    #[test]
    fn get_by_document_ordered() {
        let conn = migrated_conn();

        // Insert out of order.
        VectorsRepo::insert_chunk(&conn, "c2", "doc1", "second chunk", None, 1, "{}").unwrap();
        VectorsRepo::insert_chunk(&conn, "c1", "doc1", "first chunk", None, 0, "{}").unwrap();

        let chunks = VectorsRepo::get_by_document(&conn, "doc1").unwrap();
        assert_eq!(chunks.len(), 2);
        assert_eq!(chunks[0].id, "c1");
        assert_eq!(chunks[0].chunk_index, 0);
        assert_eq!(chunks[1].id, "c2");
        assert_eq!(chunks[1].chunk_index, 1);
    }

    #[test]
    fn delete_by_document() {
        let conn = migrated_conn();

        VectorsRepo::insert_chunk(&conn, "c1", "doc1", "chunk a", None, 0, "{}").unwrap();
        VectorsRepo::insert_chunk(&conn, "c2", "doc1", "chunk b", None, 1, "{}").unwrap();
        VectorsRepo::insert_chunk(&conn, "c3", "doc2", "other doc", None, 0, "{}").unwrap();

        let deleted = VectorsRepo::delete_by_document(&conn, "doc1").unwrap();
        assert_eq!(deleted, 2);
        assert_eq!(VectorsRepo::count(&conn).unwrap(), 1);
    }

    #[test]
    fn delete_nonexistent_returns_zero() {
        let conn = migrated_conn();
        let deleted = VectorsRepo::delete_by_document(&conn, "nope").unwrap();
        assert_eq!(deleted, 0);
    }

    /// Drift regression: a `document_chunks` row whose `chunks_fts` entry is
    /// missing (the residue of any historical de-index-without-row-delete).
    /// The external-content delete trigger alone would reject the DELETE with
    /// SQLITE_CORRUPT "database disk image is malformed"; the delete must
    /// rebuild the missing entry from the authoritative row first and still
    /// succeed — while other documents' chunks and index entries stay
    /// untouched, and BM25 search over them keeps working.
    #[test]
    fn delete_by_document_survives_missing_fts_entry() {
        let conn = migrated_conn();

        VectorsRepo::insert_chunk(&conn, "d1c0", "doc1", "knee pain assessment", None, 0, "{}")
            .unwrap();
        VectorsRepo::insert_chunk(&conn, "d1c1", "doc1", "followup plan", None, 1, "{}").unwrap();
        VectorsRepo::insert_chunk(&conn, "d2c0", "doc2", "unrelated visit", None, 0, "{}").unwrap();

        // Inject the drift with the LEGITIMATE FTS 'delete' command (the
        // exact state a historical de-index leaves): row survives, entry gone.
        conn.execute(
            "INSERT INTO chunks_fts(chunks_fts, rowid, content)
             SELECT 'delete', rowid, content FROM document_chunks WHERE id = 'd1c0'",
            [],
        )
        .expect("de-index d1c0");
        let indexed: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM chunks_fts_docsize d
                  JOIN document_chunks c ON c.rowid = d.rowid
                  WHERE c.id = 'd1c0'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(indexed, 0, "fixture: d1c0 row present but unindexed");

        // Pre-fix: SQLITE_CORRUPT. Post-fix: clean delete of the whole doc.
        let deleted = VectorsRepo::delete_by_document(&conn, "doc1").unwrap();
        assert_eq!(deleted, 2, "both doc1 chunks deleted");

        // The other document is untouched and still searchable.
        assert_eq!(VectorsRepo::count(&conn).unwrap(), 1);
        let hits: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM chunks_fts WHERE chunks_fts MATCH 'unrelated'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(hits, 1, "doc2 still indexed and searchable");

        // And the index is internally consistent afterwards.
        conn.execute(
            "INSERT INTO chunks_fts(chunks_fts) VALUES('integrity-check')",
            [],
        )
        .expect("chunks_fts integrity-check after drift repair");
    }

    #[test]
    fn fts_search() {
        let conn = migrated_conn();

        VectorsRepo::insert_chunk(
            &conn,
            "c1",
            "doc1",
            "the patient has diabetes mellitus",
            None,
            0,
            "{}",
        )
        .unwrap();
        VectorsRepo::insert_chunk(
            &conn,
            "c2",
            "doc1",
            "hypertension treatment protocol",
            None,
            1,
            "{}",
        )
        .unwrap();
        VectorsRepo::insert_chunk(
            &conn,
            "c3",
            "doc2",
            "diabetes management guidelines",
            None,
            0,
            "{}",
        )
        .unwrap();

        let results = VectorsRepo::search_fts(&conn, "diabetes", 10).unwrap();
        assert_eq!(results.len(), 2);
        // Both results should mention diabetes-related content.
        let ids: Vec<&str> = results.iter().map(|r| r.id.as_str()).collect();
        assert!(ids.contains(&"c1"));
        assert!(ids.contains(&"c3"));
    }

    #[test]
    fn fts_search_top_k_limit() {
        let conn = migrated_conn();

        for i in 0..5 {
            let id = format!("c{i}");
            let content = format!("medical record number {i}");
            VectorsRepo::insert_chunk(&conn, &id, "doc1", &content, None, i, "{}").unwrap();
        }

        let results = VectorsRepo::search_fts(&conn, "medical", 2).unwrap();
        assert_eq!(results.len(), 2);
    }

    #[test]
    fn insert_or_replace_overwrites() {
        let conn = migrated_conn();

        VectorsRepo::insert_chunk(&conn, "c1", "doc1", "original", Some(&[1.0]), 0, "{}").unwrap();

        VectorsRepo::insert_chunk(&conn, "c1", "doc1", "updated", Some(&[2.0]), 0, "{}").unwrap();

        assert_eq!(VectorsRepo::count(&conn).unwrap(), 1);

        let all = VectorsRepo::get_all_embeddings(&conn).unwrap();
        assert_eq!(all[0].content, "updated");
        assert_eq!(all[0].embedding, vec![2.0_f32]);
    }

    #[test]
    fn queries_exclude_soft_deleted_recordings_but_keep_active_and_non_recording_docs() {
        use crate::recordings::RecordingsRepo;
        use medical_core::types::recording::Recording;
        use std::path::PathBuf;

        let conn = migrated_conn();
        let active_rec = Recording::new("active.wav", PathBuf::from("/audio/active.wav"));
        let trashed_rec = Recording::new("trashed.wav", PathBuf::from("/audio/trashed.wav"));
        RecordingsRepo::insert(&conn, &active_rec).unwrap();
        RecordingsRepo::insert(&conn, &trashed_rec).unwrap();

        let emb = vec![1.0_f32, 0.0];
        VectorsRepo::insert_chunk(
            &conn,
            "c-active",
            &active_rec.id.to_string(),
            "sharedclinicalterm active",
            Some(&emb),
            0,
            "{}",
        )
        .unwrap();
        VectorsRepo::insert_chunk(
            &conn,
            "c-trashed",
            &trashed_rec.id.to_string(),
            "sharedclinicalterm trashed",
            Some(&emb),
            0,
            "{}",
        )
        .unwrap();
        VectorsRepo::insert_chunk(
            &conn,
            "c-nonrec",
            "standalone-guideline-doc",
            "sharedclinicalterm guideline",
            Some(&emb),
            0,
            "{}",
        )
        .unwrap();

        RecordingsRepo::soft_delete(&conn, &trashed_rec.id).unwrap();

        let all_emb = VectorsRepo::get_all_embeddings(&conn).unwrap();
        let emb_ids: Vec<&str> = all_emb.iter().map(|r| r.id.as_str()).collect();
        assert!(emb_ids.contains(&"c-active"));
        assert!(emb_ids.contains(&"c-nonrec"));
        assert!(!emb_ids.contains(&"c-trashed"));

        let vecs = VectorsRepo::get_all_embedding_vectors(&conn).unwrap();
        let vec_ids: Vec<&str> = vecs.iter().map(|r| r.id.as_str()).collect();
        assert!(vec_ids.contains(&"c-active"));
        assert!(vec_ids.contains(&"c-nonrec"));
        assert!(!vec_ids.contains(&"c-trashed"));

        let hydrated = VectorsRepo::get_content_by_ids(
            &conn,
            &["c-active".into(), "c-trashed".into(), "c-nonrec".into()],
        )
        .unwrap();
        assert!(hydrated.contains_key("c-active"));
        assert!(hydrated.contains_key("c-nonrec"));
        assert!(!hydrated.contains_key("c-trashed"));

        let fts = VectorsRepo::search_fts(&conn, "sharedclinicalterm", 10).unwrap();
        let fts_ids: Vec<&str> = fts.iter().map(|r| r.id.as_str()).collect();
        assert!(fts_ids.contains(&"c-active"));
        assert!(fts_ids.contains(&"c-nonrec"));
        assert!(!fts_ids.contains(&"c-trashed"));

        // Restoring the recording makes its chunks queryable again.
        RecordingsRepo::restore(&conn, &trashed_rec.id).unwrap();
        let fts_after = VectorsRepo::search_fts(&conn, "sharedclinicalterm", 10).unwrap();
        assert_eq!(fts_after.len(), 3);
    }

    #[test]
    fn get_unembedded_chunks_excludes_soft_deleted_recordings() {
        use crate::recordings::RecordingsRepo;
        use medical_core::types::recording::Recording;
        use std::path::PathBuf;

        let conn = migrated_conn();
        let active_rec = Recording::new("active.wav", PathBuf::from("/audio/active.wav"));
        let trashed_rec = Recording::new("trashed.wav", PathBuf::from("/audio/trashed.wav"));
        RecordingsRepo::insert(&conn, &active_rec).unwrap();
        RecordingsRepo::insert(&conn, &trashed_rec).unwrap();

        VectorsRepo::insert_chunk(
            &conn,
            "u-active",
            &active_rec.id.to_string(),
            "active unembedded chunk",
            None,
            0,
            "{}",
        )
        .unwrap();
        VectorsRepo::insert_chunk(
            &conn,
            "u-trashed",
            &trashed_rec.id.to_string(),
            "trashed unembedded chunk",
            None,
            0,
            "{}",
        )
        .unwrap();
        VectorsRepo::insert_chunk(
            &conn,
            "u-nonrec",
            "standalone-doc",
            "standalone unembedded chunk",
            None,
            0,
            "{}",
        )
        .unwrap();

        RecordingsRepo::soft_delete(&conn, &trashed_rec.id).unwrap();

        let unembedded = VectorsRepo::get_unembedded_chunks(&conn).unwrap();
        let ids: Vec<&str> = unembedded.iter().map(|(id, _)| id.as_str()).collect();
        assert!(ids.contains(&"u-active"));
        assert!(ids.contains(&"u-nonrec"));
        assert!(
            !ids.contains(&"u-trashed"),
            "soft-deleted recording chunks must be excluded from get_unembedded_chunks"
        );

        // Restoring makes it visible again.
        RecordingsRepo::restore(&conn, &trashed_rec.id).unwrap();
        let restored = VectorsRepo::get_unembedded_chunks(&conn).unwrap();
        assert_eq!(restored.len(), 3);
    }

    #[test]
    fn fts_search_quotes_hyphens_and_operators_safely() {
        let conn = migrated_conn();
        VectorsRepo::insert_chunk(
            &conn,
            "c-covid",
            "doc-covid",
            "Patient tested positive for COVID-19 and received follow-up.",
            None,
            0,
            "{}",
        )
        .unwrap();

        let hits = VectorsRepo::search_fts(&conn, "COVID-19", 10).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].id, "c-covid");

        // FTS metacharacters / unbalanced quotes must never return a syntax error.
        let hits_meta = VectorsRepo::search_fts(&conn, "foo:bar \"unclosed (OR)", 10).unwrap();
        assert!(hits_meta.is_empty());
    }

    #[test]
    fn upsert_updates_fts_without_leaving_stale_postings() {
        let conn = migrated_conn();
        VectorsRepo::insert_chunk(
            &conn,
            "c-upsert",
            "doc-upsert",
            "originaluniquephrase alpha",
            None,
            0,
            "{}",
        )
        .unwrap();
        assert_eq!(
            VectorsRepo::search_fts(&conn, "originaluniquephrase", 10)
                .unwrap()
                .len(),
            1
        );

        // Overwriting the same chunk id must remove old FTS postings.
        VectorsRepo::insert_chunk(
            &conn,
            "c-upsert",
            "doc-upsert",
            "replaceduniquephrase beta",
            None,
            0,
            "{}",
        )
        .unwrap();
        assert!(
            VectorsRepo::search_fts(&conn, "originaluniquephrase", 10)
                .unwrap()
                .is_empty(),
            "stale FTS postings must be removed on conflict update"
        );
        assert_eq!(
            VectorsRepo::search_fts(&conn, "replaceduniquephrase", 10)
                .unwrap()
                .len(),
            1
        );
    }

    #[test]
    fn ensure_fts_repaired_once_eliminates_historical_replace_drift() {
        let conn = migrated_conn();
        // Simulate legacy INSERT OR REPLACE drift with recursive_triggers=0.
        conn.execute("PRAGMA recursive_triggers = OFF", []).unwrap();
        conn.execute(
            "INSERT OR REPLACE INTO document_chunks (id, document_id, content, embedding, chunk_index, metadata)
             VALUES ('c1', 'doc1', 'legacyorphanterm alpha', NULL, 0, '{}')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT OR REPLACE INTO document_chunks (id, document_id, content, embedding, chunk_index, metadata)
             VALUES ('c1', 'doc1', 'updatedterm beta', NULL, 0, '{}')",
            [],
        )
        .unwrap();
        conn.execute("DELETE FROM document_chunks WHERE id = 'c1'", [])
            .unwrap();
        // Reinsert a new unrelated chunk that reuses rowid 1.
        VectorsRepo::insert_chunk(
            &conn,
            "c2",
            "doc2",
            "unrelatednewchunk gamma",
            None,
            0,
            "{}",
        )
        .unwrap();

        // Repair runs once, eliminates orphan postings, and marks durable completion.
        assert!(VectorsRepo::ensure_fts_repaired_once(&conn).unwrap());
        assert!(
            VectorsRepo::search_fts(&conn, "legacyorphanterm", 10)
                .unwrap()
                .is_empty(),
            "orphan FTS term must not match unrelated document after repair"
        );
        assert_eq!(
            VectorsRepo::search_fts(&conn, "unrelatednewchunk", 10)
                .unwrap()
                .len(),
            1
        );
        // Second call is a no-op because durable completion marker is set.
        assert!(!VectorsRepo::ensure_fts_repaired_once(&conn).unwrap());
    }

    #[test]
    fn update_embeddings_skips_fts_trigger_while_content_updates_still_sync_fts() {
        let conn = migrated_conn();
        VectorsRepo::insert_chunk(
            &conn,
            "c-emb-1",
            "doc1",
            "baseline endocrine tsh 6.8",
            None,
            0,
            "{}",
        )
        .unwrap();
        VectorsRepo::insert_chunk(
            &conn,
            "c-emb-2",
            "doc1",
            "baseline cardiology ef 45",
            None,
            1,
            "{}",
        )
        .unwrap();

        // Deliberately remove c-emb-1's FTS entry to prove that
        // `update_embeddings` does NOT fire `chunks_fts_update` (if the
        // trigger fired, external-content FTS5 would reject the `'delete'`
        // command with SQLITE_CORRUPT).
        conn.execute(
            "INSERT INTO chunks_fts(chunks_fts, rowid, content)
             SELECT 'delete', rowid, content FROM document_chunks WHERE id = 'c-emb-1'",
            [],
        )
        .expect("de-index c-emb-1");

        let unembedded = VectorsRepo::get_unembedded_chunks(&conn).unwrap();
        assert_eq!(unembedded.len(), 2);
        assert_eq!(unembedded[0].0, "c-emb-1");
        assert_eq!(unembedded[1].0, "c-emb-2");

        let updated = VectorsRepo::update_embeddings(
            &conn,
            &[
                ("c-emb-1", vec![1.0_f32, 0.0]),
                ("c-emb-2", vec![0.0_f32, 1.0]),
            ],
        )
        .expect("embedding-only update must not fire chunks_fts_update");
        assert_eq!(updated, 2);

        // Trigger SQL is now scoped to `AFTER UPDATE OF content`.
        let trigger_sql: String = conn
            .query_row(
                "SELECT sql FROM sqlite_master WHERE type = 'trigger' AND name = 'chunks_fts_update'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(
            trigger_sql
                .to_ascii_lowercase()
                .contains("update of content"),
            "trigger must be scoped to content updates: {trigger_sql}"
        );

        // Embeddings are persisted and unembedded list is now empty.
        assert!(
            VectorsRepo::get_unembedded_chunks(&conn)
                .unwrap()
                .is_empty()
        );
        let all = VectorsRepo::get_all_embedding_vectors(&conn).unwrap();
        assert_eq!(all.len(), 2);

        // Content updates MUST still keep FTS5 in sync.
        VectorsRepo::insert_chunk(
            &conn,
            "c-emb-2",
            "doc1",
            "updated cardiology atrial flutter",
            Some(&[0.5_f32, 0.5]),
            1,
            "{}",
        )
        .unwrap();
        assert!(
            VectorsRepo::search_fts(&conn, "ef", 10).unwrap().is_empty(),
            "old content term must be removed from FTS on content update"
        );
        assert_eq!(
            VectorsRepo::search_fts(&conn, "flutter", 10).unwrap().len(),
            1,
            "new content term must be indexed in FTS on content update"
        );
    }
}
