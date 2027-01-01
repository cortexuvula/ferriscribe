//! CRUD operations for the `recordings` table.

use std::path::PathBuf;

use chrono::{DateTime, Utc};
use rusqlite::{Connection, Row};
use uuid::Uuid;

use medical_core::types::recording::{
    ProcessingStatus, Recording, RecordingSummary, TrashedRecordingSummary,
    latest_tokens_per_second,
};

use crate::content_identity::{ContentField, ContentIdentityRepo};
use crate::{DbError, DbResult};

/// Read the logical synopsis target off a metadata JSON value using the
/// same normalization as the product reader: a non-empty string under
/// `synopsis`, otherwise absent. Shared by every writer that must decide
/// whether a metadata write touched the synopsis TARGET (Stage14 E1a).
pub(crate) fn synopsis_of_metadata(metadata: &serde_json::Value) -> Option<String> {
    metadata
        .get("synopsis")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// Tombstone identity for the manual "Purge Now" flow: the recording id
/// plus the RAW stored `deleted_at` string. Byte-equality on the stored
/// string is the recheck contract: it is exact and format-agnostic, and
/// a restore or a fresh delete always writes a NEW value — so only the
/// exact deletion the user reviewed can match.
#[derive(Debug, Clone)]
pub struct TrashPurgeSnapshotCandidate {
    pub id: Uuid,
    pub deleted_at: String,
}

/// Purge-transaction classification of an exact reviewed snapshot binding:
/// (audio_path, generation, encryption_pending, lifecycle,
/// ciphertext_sha256, ciphertext_len) captured BEFORE the cascade.
pub type ClassifiedSnapshotBinding = (
    Option<String>,
    Option<String>,
    i64,
    Option<String>,
    Option<String>,
    Option<i64>,
);

/// Purge-transaction read of a CURRENT eligible binding's evidence:
/// (audio_path, generation, ciphertext_sha256, ciphertext_len, lifecycle).
pub type CurrentEligibleBinding = (
    Option<String>,
    Option<String>,
    Option<String>,
    Option<i64>,
    Option<String>,
);

/// Outcome of the exact-set snapshot purge
/// ([`RecordingsRepo::purge_soft_deleted_snapshot_with_ledger`]).
#[derive(Debug, Default)]
pub struct SnapshotPurgeOutcome {
    /// Actually purged ids, each with the `audio_path` read from the live
    /// row INSIDE the deletion transaction (never a stale preview path).
    /// Empty string when the row carried no path.
    pub purged: Vec<(Uuid, String)>,
    /// Still trashed under the reviewed identity, but mid-encryption —
    /// never purged, never ledgered; callers must say they were KEPT.
    pub protected: Vec<Uuid>,
    /// No longer trashed under the reviewed identity (restored, re-trashed
    /// with a NEW deletion, or already gone). A purge of these requires a
    /// new preview + confirmation.
    pub changed: Vec<Uuid>,
    /// Immutable cleanup intents durably enqueued in the SAME transaction
    /// as the purge (transactional outbox, Stage10 C2 typed). Every
    /// intent here has committed deletion identity in
    /// `pending_file_removals` — the caller may attempt an immediate
    /// qualified drain, and if anything (crash, unlink failure, ack
    /// failure) intervenes, the boot/tick drain finishes the job. Paths
    /// still referenced by a surviving row are NOT enqueued (live owner).
    /// Includes intents for these paths that were ALREADY queued by a
    /// prior purge's crash window (equivalent obligations) so the
    /// immediate attempt covers them and completion is never claimed for
    /// unfulfilled work.
    pub cleanup_enqueued: Vec<crate::cleanup_intent::CleanupIntent>,
    /// Count of remaining soft-deleted rows in Trash still protected by
    /// `encryption_pending != 0`, queried inside the same purge transaction
    /// right after deletions (M4). Covers BOTH candidates that raced into
    /// encryption after preview (`protected`) AND rows already encrypting
    /// at preview time (omitted from `snapshot`) so callers can report
    /// remaining protected recordings honestly.
    pub remaining_protected: u32,
}

/// Project the richer shared outcome onto the original `Vec<Uuid>` returns
/// of the first three public purge APIs (Stage08 C1): the ids of rows that
/// were ACTUALLY purged, in input order. The durable intent behind those
/// purges stays committed in `pending_file_removals` regardless.
fn project_purged_ids(outcome: SnapshotPurgeOutcome) -> Vec<Uuid> {
    outcome.purged.into_iter().map(|(id, _)| id).collect()
}

/// Eligibility class selecting the predicate each public purge API
/// rechecks INSIDE the shared deletion transaction (Stage08 C1: one
/// transaction core for all four purge APIs, each preserving its exact
/// eligibility/ledger contract).
enum PurgeEligibility<'a> {
    /// First three APIs: currently trashed, optional strict local-Trash
    /// age cutoff (`local_deleted_at`/`deleted_at` clock), encryption
    /// NULL/0. A row failing any clause is simply not purged.
    Trashed { cutoff: Option<&'a str> },
    /// Manual snapshot: the exact reviewed raw `(id, deleted_at)` identity.
    Snapshot { deleted_at: &'a str },
}

impl PurgeEligibility<'_> {
    /// `(SQL predicate fragment, bound values)` applied IDENTICALLY to the
    /// current-binding read, the guarded FTS re-insert and the DELETE, so
    /// a row cannot change class between statements of one transaction.
    fn predicate(&self, id_str: &str) -> (String, Vec<rusqlite::types::Value>) {
        use rusqlite::types::Value;
        match self {
            PurgeEligibility::Trashed { cutoff } => (
                "id = ?1 AND deleted_at IS NOT NULL
                   AND (?2 IS NULL OR datetime(COALESCE(local_deleted_at, deleted_at)) < datetime(?2))
                   AND (encryption_pending IS NULL OR encryption_pending = 0)"
                    .to_string(),
                vec![
                    Value::from(id_str.to_string()),
                    cutoff.map(|c| Value::from(c.to_string())).unwrap_or(Value::Null),
                ],
            ),
            PurgeEligibility::Snapshot { deleted_at } => (
                "id = ?1 AND deleted_at IS NOT NULL AND deleted_at = ?2
                   AND (encryption_pending IS NULL OR encryption_pending = 0)"
                    .to_string(),
                vec![Value::from(id_str.to_string()), Value::from((*deleted_at).to_string())],
            ),
        }
    }
}

/// One row's guarded destructive sequence under the caller's eligibility
/// predicate, inside the open purge transaction: re-insert the row into
/// the external-content FTS index with its currently stored values so the
/// delete-trigger matches, hard-DELETE under the same predicate, then —
/// only if the row actually went away — delete the RAG chunks (same
/// transaction: orphaned `document_chunks` stay searchable with no
/// recordings join), purge audio-artifact state/reservations (Stage02
/// B1a), and write the resurrection ledger when this API's contract has
/// one. Any failure propagates and rolls the WHOLE purge back before any
/// filesystem operation.
///
/// Returns `Ok(Some(chunks_deleted))` if the row was actually deleted, or
/// `Ok(None)` if no row matched the predicate.
fn purge_row_under_predicate(
    tx: &rusqlite::Transaction<'_>,
    fragment: &str,
    values: Vec<rusqlite::types::Value>,
    write_ledger: bool,
    purged_at: &str,
    has_graph_table: bool,
) -> DbResult<Option<u32>> {
    let id_str = match values.first() {
        Some(rusqlite::types::Value::Text(s)) => s.clone(),
        _ => return Err(DbError::Migration("purge predicate lost its id".into())),
    };
    let values = &values;
    {
        let mut fts_stmt = tx.prepare_cached(&format!(
            "INSERT INTO recordings_fts(rowid, id, filename, transcript, soap_note, referral, letter, patient_name)
             SELECT rowid, id, filename, transcript, soap_note, referral, letter, patient_name
             FROM recordings
             WHERE ({fragment})
               AND NOT EXISTS (
                   SELECT 1 FROM recordings_fts_docsize d WHERE d.id = recordings.rowid
               )"
        ))?;
        fts_stmt.execute(rusqlite::params_from_iter(values.iter()))?;
    }
    // The delete trigger now finds matching indexed values, so the hard
    // DELETE de-indexes cleanly instead of corrupting FTS.
    let rows = {
        let mut del_stmt =
            tx.prepare_cached(&format!("DELETE FROM recordings WHERE {fragment}"))?;
        del_stmt.execute(rusqlite::params_from_iter(values.iter()))?
    };
    if rows == 0 {
        return Ok(None);
    }
    // RAG chunks for the purged document go in the SAME transaction:
    // orphaned document_chunks are queryable by the vector store with no
    // recordings join, so a silent vector failure would leave consented
    // PHI searchable. A failure here aborts the whole transaction — row,
    // chunks, and ledger all roll back together and the error propagates
    // before ANY artifact cleanup runs.
    let chunks_deleted = crate::vectors::VectorsRepo::delete_by_document(tx, &id_str)?;
    // If the lazily-created RAG graph provenance table exists, prune links for
    // this purged recording and remove entities exclusively sourced from it.
    if has_graph_table {
        prune_graph_provenance_in_tx(tx, &id_str)?;
    }
    // Audio evidence dies with its row (Stage02 B1a): state and
    // reservations for the purged recording are removed in the SAME
    // transaction as the row deletion.
    let id = Uuid::parse_str(&id_str)
        .map_err(|e| DbError::Migration(format!("purge id unparseable: {e}")))?;
    crate::audio_artifacts::AudioArtifactsRepo::purge_state(tx, &id)?;
    if write_ledger {
        // Upsert keeps re-purges (and any replay of this batch) idempotent
        // while refreshing both `purged_at` and arrival watermark `recorded_at`.
        // Same transaction as the DELETE.
        let mut ledger_stmt = tx.prepare_cached(
            "INSERT INTO purged_recordings (id, purged_at, recorded_at) VALUES (?1, ?2, ?2)
             ON CONFLICT(id) DO UPDATE SET purged_at = excluded.purged_at, recorded_at = excluded.recorded_at",
        )?;
        ledger_stmt.execute(rusqlite::params![id_str, purged_at])?;
    }
    crate::audit::AuditRepo::append(
        tx,
        crate::audit::actions::RECORDING_PURGE,
        "system",
        &format!("recording/{id_str}"),
        Some(if write_ledger {
            "ledger=true"
        } else {
            "ledger=false"
        }),
    )?;
    Ok(Some(chunks_deleted))
}

/// Check once per purge transaction whether the lazily-created RAG graph
/// provenance table (`graph_entity_documents`) exists.
fn graph_provenance_table_exists(tx: &rusqlite::Transaction<'_>) -> DbResult<bool> {
    let has_table: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'graph_entity_documents')",
        [],
        |r| r.get(0),
    )?;
    Ok(has_table)
}

/// Prune `graph_entity_documents` provenance for a purged recording and remove
/// any `graph_entities`/`graph_relations` whose last provenance link was that
/// recording. Caller verifies `graph_entity_documents` exists once per tx.
fn prune_graph_provenance_in_tx(tx: &rusqlite::Transaction<'_>, doc_id: &str) -> DbResult<()> {
    let candidates: Vec<String> = {
        let mut stmt = tx.prepare_cached(
            "SELECT entity_id FROM graph_entity_documents WHERE document_id = ?1",
        )?;
        let rows = stmt.query_map([doc_id], |r| r.get::<_, String>(0))?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };
    {
        let mut del_links =
            tx.prepare_cached("DELETE FROM graph_entity_documents WHERE document_id = ?1")?;
        del_links.execute([doc_id])?;
    }
    for entity_id in &candidates {
        let still_referenced: i64 = {
            let mut count_stmt = tx.prepare_cached(
                "SELECT COUNT(*) FROM graph_entity_documents WHERE entity_id = ?1",
            )?;
            count_stmt.query_row([entity_id], |r| r.get(0))?
        };
        if still_referenced == 0 {
            let mut del_rel =
                tx.prepare_cached("DELETE FROM graph_relations WHERE from_id = ?1 OR to_id = ?1")?;
            del_rel.execute([entity_id])?;
            let mut del_ent = tx.prepare_cached("DELETE FROM graph_entities WHERE id = ?1")?;
            del_ent.execute([entity_id])?;
        }
    }
    Ok(())
}

/// Merge all FTS5 LSM segments in `recordings_fts` (and `chunks_fts` when
/// `optimize_chunks` is true — i.e., when at least one chunk was deleted in
/// the batch) after a permanent purge so tombstone segments containing deleted
/// PHI tokens are physically eliminated from `*_fts_data` (and never carried
/// forward into `VACUUM INTO` backups). Runs inside the purge transaction so
/// any rollback restores prior FTS state atomically.
fn optimize_fts_after_purge(tx: &rusqlite::Transaction<'_>, optimize_chunks: bool) -> DbResult<()> {
    tx.execute(
        "INSERT INTO recordings_fts(recordings_fts) VALUES('optimize')",
        [],
    )?;
    if optimize_chunks {
        tx.execute("INSERT INTO chunks_fts(chunks_fts) VALUES('optimize')", [])?;
    }
    Ok(())
}

/// Best-effort `PRAGMA wal_checkpoint(TRUNCATE)` outside the purge transaction
/// immediately after commit so pre-purge PHI frames do not linger in the WAL.
/// Non-fatal when a concurrent reader holds the WAL or on an in-memory DB.
fn checkpoint_wal_truncate_best_effort(conn: &Connection) {
    if let Err(e) = conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, i64>(1)?,
            r.get::<_, i64>(2)?,
        ))
    }) {
        tracing::debug!(
            error_kind = crate::sqlite_error_category(&e),
            "post-purge WAL truncate checkpoint deferred"
        );
    }
}

/// Transactional-outbox merge shared by ALL four purge APIs (Stage08 C1 /
/// DB-02): for every purged row's CURRENT audio path (captured in the
/// deletion transaction, never a stale listing), record durable cleanup
/// intent in `pending_file_removals` IN THIS TRANSACTION, BEFORE the
/// commit. Once the commit lands, every needed unlink has durable intent
/// even if the process dies before cleanup, the unlink fails, or the
/// later ack write fails. A queue read/parse/write failure aborts the
/// WHOLE purge (rows, chunks, FTS, ledger, and the queue itself roll back
/// together) and NO artifact is touched. A corrupt queue is never reset.
///
/// Paths still referenced by a SURVIVING row (active or trashed — a
/// shared-path collision or a synced copy) are skipped: the file belongs
/// to that live owner. The QUEUE is deduped (one durable entry per path),
/// but EVERY eligible intended path is reported — including paths already
/// queued by a prior purge's crash window — so the immediate cleanup
/// attempts them and the result can never claim completion for an
/// unfulfilled intent (Codie R-A). A true no-audio purge does not parse
/// the unrelated queue (existing semantic preserved).
/// Transactional-outbox merge shared by ALL four purge APIs (Stage08 C1 /
/// DB-02, typed Stage10 C2): for every purged row's CURRENT audio path
/// AND generation (both captured in the deletion transaction, never a
/// stale listing), record a durable IMMUTABLE cleanup intent in
/// `pending_file_removals` IN THIS TRANSACTION, BEFORE the commit. Once
/// the commit lands, every needed unlink has durable identity even if
/// the process dies before cleanup, the unlink fails, or the later ack
/// write fails. A queue read/parse/write failure aborts the WHOLE purge
/// (rows, chunks, FTS, ledger, and the queue itself roll back together)
/// and NO artifact is touched. A corrupt queue is never reset; a valid
/// legacy path-array upgrades to the v2 typed form with EVERY legacy
/// obligation preserved as an unbound intent.
///
/// Target binding: a purge API invoked WITHOUT preflight proofs (the
/// original four public wrappers — usable with no filesystem/keychain
/// IO) enqueues explicit UNBOUND intents: durable, visible, and carrying
/// NO destructive authority. The qualified adapters pass proofs prepared
/// by the production orchestration while it held the artifact mutation
/// guard; a proof binds to the intent ONLY when the transaction
/// revalidates it against this row's CURRENT binding — the exact
/// recording id, the exact path string, and the exact audio-artifact
/// generation observed at preflight. A proof for a superseded binding is
/// refused (the row gets an unbound intent instead), never granted stale
/// file authority.
///
/// Paths still referenced by a SURVIVING row (active or trashed — a
/// shared-path collision or a synced copy) are skipped: the file belongs
/// to that live owner. Dedup is per OBLIGATION (same path + generation +
/// target proof), never per path string: a path reused for different
/// bytes/generation is a different obligation and both stay.
/// Per-purged-row binding evidence captured BEFORE the destructive
/// cascade (Stage10 C2): the CURRENT path, the B publication generation,
/// and — when the B row was FINALIZED with verified ciphertext evidence —
/// the authorized bytes' SHA-256/length. An unbound intent carrying the
/// authorized evidence can be qualified by the retry drain UNDER the
/// guard (e.g. when the preflight guard was busy on a real capture),
/// without ever blessing a legacy obligation with today's object.
#[derive(Debug, Clone)]
struct CapturedBinding {
    id: Uuid,
    path: String,
    generation: Option<String>,
    evidence: Option<crate::cleanup_intent::AuthorizedEvidence>,
}

/// Build the authorized-evidence capture from the B row's FINALIZED
/// columns. Only `lifecycle = FINALIZED` rows whose evidence was written
/// by the verified finalize path qualify; anything else is UNKNOWN and
/// yields no authority.
fn captured_evidence(
    lifecycle: Option<String>,
    ciphertext_sha256: Option<String>,
    ciphertext_len: Option<i64>,
) -> Option<crate::cleanup_intent::AuthorizedEvidence> {
    if lifecycle.as_deref() != Some("FINALIZED") {
        return None;
    }
    let sha = ciphertext_sha256?;
    let len = ciphertext_len?;
    if len <= 0
        || sha.len() != 64
        || !sha
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return None;
    }
    Some(crate::cleanup_intent::AuthorizedEvidence {
        content_sha256: sha,
        content_len: len as u64,
        crypto_kind: crate::cleanup_intent::CryptoKind::FinalizedAead,
    })
}

/// Merge the durable cleanup intents for the purged bindings into the
/// queue, INSIDE the purge transaction (transactional outbox). The
/// original public purge APIs (which must stay usable with no
/// filesystem/keychain IO) enqueue explicit UNBOUND intents: durable,
/// visible, and carrying NO destructive authority — except the AUTHORIZED
/// PUBLICATION EVIDENCE captured above, which is DB-only and authorizes
/// the drain to verify (not bless) the bound bytes later. The qualified
/// adapters pass proofs prepared by the production orchestration while it
/// held the artifact mutation guard; a proof binds to the intent ONLY
/// when the transaction revalidates it against this row's CURRENT
/// binding — the exact recording id, the exact path string, and the exact
/// audio-artifact generation observed at preflight. A proof for a
/// superseded binding is refused (the row gets an unbound intent
/// instead), never granted stale file authority.
///
/// Paths still referenced by a SURVIVING row (active or trashed — a
/// shared-path collision or a synced copy) are skipped: the file belongs
/// to that live owner. Dedup is per OBLIGATION (same path + generation +
/// target proof), never per path string: a path reused for different
/// bytes/generation is a different obligation and both stay.
fn merge_cleanup_intent(
    tx: &rusqlite::Transaction<'_>,
    purged: &[CapturedBinding],
    proofs: &[crate::cleanup_intent::PreparedCleanupProof],
    alias_owned_paths: &std::collections::HashSet<String>,
) -> DbResult<Vec<crate::cleanup_intent::CleanupIntent>> {
    use crate::cleanup_intent::{
        CleanupIntent, CleanupTarget, LEGACY_ID_PREFIX, PreparedCleanupProof,
    };
    use std::collections::HashMap;

    // L4a + L5a: Pre-filter to bindings that actually need cleanup intent
    // (non-empty path, not excluded by preflight canonical-alias ownership,
    // and no surviving row still referencing the exact audio_path). If zero
    // bindings remain, return immediately WITHOUT reading or rewriting
    // `sync_state.pending_file_removals`.
    let mut need_cleanup: Vec<&CapturedBinding> = Vec::with_capacity(purged.len());
    {
        let mut owner_stmt =
            tx.prepare_cached("SELECT COUNT(*) FROM recordings WHERE audio_path = ?1")?;
        for binding in purged {
            if binding.path.is_empty() || alias_owned_paths.contains(&binding.path) {
                continue;
            }
            let owners: i64 =
                owner_stmt.query_row(rusqlite::params![binding.path], |r| r.get(0))?;
            if owners > 0 {
                continue;
            }
            need_cleanup.push(binding);
        }
    }
    if need_cleanup.is_empty() {
        return Ok(Vec::new());
    }

    // Improvement 2: index preflight proofs in O(P) so per-binding lookup
    // inside the write transaction is O(1) instead of O(N * P).
    let mut proof_index: HashMap<(Uuid, &str, Option<&str>), &PreparedCleanupProof> =
        HashMap::with_capacity(proofs.len());
    for proof in proofs {
        proof_index
            .entry((
                proof.recording_id,
                proof.path.as_str(),
                proof.generation.as_deref(),
            ))
            .or_insert(proof);
    }

    let mut queue = crate::content_sync::ContentSyncRepo::get_pending_file_removals(tx)?;
    let mut enqueued = Vec::with_capacity(need_cleanup.len());
    for binding in need_cleanup {
        // Bind a prepared proof ONLY to its exact revalidated binding.
        let matched = proof_index.get(&(
            binding.id,
            binding.path.as_str(),
            binding.generation.as_deref(),
        ));
        // L4b: A `PreparedCleanupProof` with `CleanupTarget::Unbound` (or no
        // matched proof) retains captured FINALIZED `authorized_evidence`.
        let (target, evidence) = match matched.map(|p| p.target.clone()) {
            Some(CleanupTarget::Unbound) | None => {
                (CleanupTarget::Unbound, binding.evidence.clone())
            }
            Some(target) => (target, None),
        };
        let intent = CleanupIntent {
            intent_id: CleanupIntent::mint_intent_id(),
            recording_id: Some(binding.id),
            path: binding.path.clone(),
            generation: binding.generation.clone(),
            target,
            authorized_evidence: evidence,
        };
        let already = queue
            .iter_mut()
            .find(|existing| existing.equivalent_to(&intent));
        match already {
            Some(existing) => {
                // Keep the survivor's immutable identity; an equivalent
                // obligation never loses captured evidence, and a
                // `legacy-sha256:` entry never receives authorized evidence.
                if !existing.intent_id.starts_with(LEGACY_ID_PREFIX)
                    && existing.authorized_evidence.is_none()
                    && intent.authorized_evidence.is_some()
                {
                    existing.authorized_evidence = intent.authorized_evidence.clone();
                }
                enqueued.push(existing.clone());
            }
            None => {
                queue.push(intent.clone());
                enqueued.push(intent);
            }
        }
    }
    crate::content_sync::ContentSyncRepo::set_pending_file_removals(tx, &queue)?;
    Ok(enqueued)
}

/// Repository for the `recordings` table -- the central entity of the app.
///
/// All methods are associated functions that take a `&Connection`. The table
/// stores audio metadata, transcripts, SOAP notes, referrals, letters, and
/// a JSON `metadata` column (see crate-level docs for the dual-field design).
pub struct RecordingsRepo;

/// Column-scoped update payload for [`RecordingsRepo::persist_producer_update`].
/// `None` fields are left untouched; the metadata patch is merged into the
/// row's CURRENT metadata at persist time (see the method docs).
///
/// `metadata_remove` lists keys REMOVED from the row's current metadata in
/// the same transaction as the patch — for evidence keys that must not
/// outlive the transcript they described (a successful re-transcription
/// replaces the transcript AND its evidence atomically). A sentinel JSON
/// value cannot express this: the patch merge treats a `null` patch value
/// as "write null", and the frontend's shape validator reads a null the
/// same as absence only for keys it knows about.
#[derive(Default)]
pub struct ProducerPersist {
    pub transcript: Option<String>,
    pub soap_note: Option<String>,
    pub referral: Option<String>,
    pub letter: Option<String>,
    pub peer_discussion: Option<String>,
    pub stt_provider: Option<String>,
    /// Pre-serialized `ProcessingStatus` JSON.
    pub processing_status: Option<String>,
    pub metadata_patch: Vec<(String, serde_json::Value)>,
    /// Metadata keys to REMOVE (applied after the patch, same transaction).
    pub metadata_remove: Vec<String>,
}

impl RecordingsRepo {
    /// Insert a new recording.  All JSON fields are serialised before storing.
    ///
    /// Stage14 E1a: the insert also seeds the recording's durable content
    /// identity (a fresh incarnation plus all seven fields at generation
    /// 0, even when the content columns are NULL/empty) in the SAME atomic
    /// unit. A SAVEPOINT nests inside a caller's already-open transaction
    /// and acts as a transaction of its own in autocommit — atomic in both
    /// cases, never a nested BEGIN. A failed seed rolls the recording row
    /// back with it: a row without identity would make every later writer
    /// fail closed.
    ///
    /// # Errors
    ///
    /// Returns [`DbError::Sqlite`] on constraint
    /// violation (e.g. duplicate ID) or serialisation failure.
    pub fn insert(conn: &Connection, recording: &Recording) -> DbResult<()> {
        let status_json = serde_json::to_string(&recording.status)
            .map_err(|e| DbError::Migration(e.to_string()))?;
        let tags_json = serde_json::to_string(&recording.tags)
            .map_err(|e| DbError::Migration(e.to_string()))?;
        let metadata_json = recording.metadata.to_string();

        crate::with_immediate_tx_or_savepoint(conn, "fs_insert_with_identity", |conn| {
            conn.execute(
                "INSERT INTO recordings (
                    id, filename, transcript, soap_note, referral, letter, peer_discussion, chat,
                    patient_name, audio_path, duration_seconds, file_size_bytes,
                    stt_provider, ai_provider, tags, processing_status, created_at, metadata,
                    updated_at
                 ) VALUES (
                    ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8,
                    ?9, ?10, ?11, ?12,
                    ?13, ?14, ?15, ?16, ?17, ?18,
                    ?19
                 )",
                rusqlite::params![
                    recording.id.to_string(),
                    recording.filename,
                    recording.transcript,
                    recording.soap_note,
                    recording.referral,
                    recording.letter,
                    recording.peer_discussion,
                    recording.chat,
                    recording.patient_name,
                    recording.audio_path.to_string_lossy().as_ref(),
                    recording.duration_seconds,
                    recording.file_size_bytes.map(|n| n as i64),
                    recording.stt_provider,
                    recording.ai_provider,
                    tags_json,
                    status_json,
                    recording.created_at.to_rfc3339(),
                    metadata_json,
                    recording.updated_at.unwrap_or_else(Utc::now).to_rfc3339(),
                ],
            )?;
            ContentIdentityRepo::initialize_recording_in_tx(conn, &recording.id)?;
            crate::audit::AuditRepo::append(
                conn,
                crate::audit::actions::RECORDING_CREATE,
                "user",
                &format!("recording/{}", recording.id),
                None,
            )?;
            Ok(())
        })
    }

    /// Fetch a single recording by its UUID.
    ///
    /// # Errors
    ///
    /// Returns [`DbError::NotFound`] if no recording with the given ID exists.
    pub fn get_by_id(conn: &Connection, id: &Uuid) -> DbResult<Recording> {
        let id_str = id.to_string();
        conn.query_row(
            "SELECT id, filename, transcript, soap_note, referral, letter, peer_discussion, chat,
                    patient_name, audio_path, duration_seconds, file_size_bytes,
                    stt_provider, ai_provider, tags, processing_status, created_at, metadata,
                    updated_at
             FROM recordings
             WHERE id = ?1",
            [&id_str],
            Self::row_to_recording,
        )
        .map_err(|e| match e {
            rusqlite::Error::QueryReturnedNoRows => {
                DbError::NotFound(format!("recording {id_str}"))
            }
            other => DbError::Sqlite(other),
        })
    }

    /// Fetch a single recording by its UUID, rejecting soft-deleted rows.
    ///
    /// Companion to [`Self::get_by_id`] for producer paths (generation,
    /// transcription) that must not spend minutes of LLM work on a recording
    /// the user has since moved to the trash: the persist at the end filters
    /// `deleted_at IS NULL`, so a deleted-mid-generation run would otherwise
    /// complete the whole completion and then fail with a bare `NotFound`.
    /// Restore/sync flows that legitimately operate on trashed rows keep
    /// using [`Self::get_by_id`].
    ///
    /// # Errors
    ///
    /// Returns [`DbError::NotFound`] — with an "is deleted" message when the
    /// row exists but is trashed — if no active recording with the given ID
    /// exists.
    pub fn get_by_id_active(conn: &Connection, id: &Uuid) -> DbResult<Recording> {
        let id_str = id.to_string();
        match conn.query_row(
            "SELECT id, filename, transcript, soap_note, referral, letter, peer_discussion, chat,
                    patient_name, audio_path, duration_seconds, file_size_bytes,
                    stt_provider, ai_provider, tags, processing_status, created_at, metadata,
                    updated_at
             FROM recordings
             WHERE id = ?1 AND deleted_at IS NULL",
            [&id_str],
            Self::row_to_recording,
        ) {
            Ok(recording) => Ok(recording),
            Err(rusqlite::Error::QueryReturnedNoRows) => {
                // Distinguish "never existed" from "soft-deleted" so the
                // producer error is actionable. The existence probe is
                // error-path-only — one extra query on failure.
                let exists: bool = conn
                    .query_row(
                        "SELECT EXISTS(SELECT 1 FROM recordings WHERE id = ?1)",
                        [&id_str],
                        |row| row.get(0),
                    )
                    .unwrap_or(false);
                if exists {
                    Err(DbError::NotFound(format!("recording {id_str} is deleted")))
                } else {
                    Err(DbError::NotFound(format!("recording {id_str}")))
                }
            }
            Err(other) => Err(DbError::Sqlite(other)),
        }
    }

    /// Return a page of lightweight summaries, newest first.
    ///
    /// Delegates to [`Self::query`] so `list_all` shares the narrow summary
    /// projection (no full PHI document columns), deterministic
    /// `julianday(created_at) DESC, id DESC` ordering, and strict error
    /// propagation (no silent dropping of unreadable rows).
    pub fn list_all(conn: &Connection, limit: u32, offset: u32) -> DbResult<Vec<RecordingSummary>> {
        Self::query(conn, None, None, limit, offset)
    }

    /// Timestamp-only availability projection for the recordings calendar:
    /// the `created_at` instant of EVERY active recording, one entry per
    /// recording — duplicates retained on purpose, the browser groups them
    /// into local-date counts.
    ///
    /// Deliberately narrow payload: no ids, names, filenames, paths, or any
    /// document/metadata fields — the availability surface must not move
    /// PHI (the frontend groups these into local dates and counts only, in
    /// the browser's own timezone; no backend timezone dependency).
    ///
    /// This is an O(n) timestamp-only scan of the active rows, deliberately
    /// not a full-row load; no covering index is added until measurement
    /// shows one is needed.
    ///
    /// Both legitimate stored timestamp formats (RFC 3339 with any offset,
    /// and legacy SQLite `datetime('now')` UTC text) are normalized through
    /// [`crate::parse_db_timestamp`]. A corrupt timestamp PROPAGATES as an
    /// error — never silently dropped, never manufactured into empty
    /// availability (an empty calendar must mean "no recordings", not
    /// "some rows were unreadable").
    pub fn list_creation_times(conn: &Connection) -> DbResult<Vec<DateTime<Utc>>> {
        let mut stmt =
            conn.prepare("SELECT created_at FROM recordings WHERE deleted_at IS NULL")?;
        let times = stmt
            .query_map([], |row| {
                let ts: String = row.get(0)?;
                crate::parse_db_timestamp(0, &ts, "recordings.created_at")
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(times)
    }

    /// Composite query for the Active recordings list: optional literal-term
    /// FTS `search`, an optional half-open `[start, end)` creation window
    /// (`created_between` carries both bounds — both or neither, by type),
    /// and LIMIT/OFFSET paging. Every filter is applied in SQL BEFORE the
    /// limit, so a date holding more rows than one page (or a search whose
    /// target sits beyond the old rank-ordered top-20) pages completely.
    ///
    /// Ordering is deterministic: actual-instant newest first, then id DESC
    /// as the tie-breaker — the SAME chronological order with or without a
    /// search term (deliberately not relevance order, so the date browser
    /// stays coherent while filtering).
    ///
    /// # Timestamp normalization
    ///
    /// `created_at` legitimately stores two text formats (RFC 3339 with any
    /// offset from Rust writers, legacy `YYYY-MM-DD HH:MM:SS` UTC from
    /// SQLite defaults); raw string comparison would misclassify mixed
    /// rows. `julianday(created_at)` normalizes every stored form — and the
    /// caller's bounds — to a UTC instant for both the window filters and
    /// the ORDER BY. Tradeoff: the expression bypasses the plain
    /// `created_at` index (full scan + sort per query), accepted until
    /// measurement says otherwise — no new index without evidence.
    ///
    /// # Search semantics
    ///
    /// `search` reuses [`crate::search::literal_phrase_match`] — the SAME
    /// escaping as `SearchRepo::search` (hyphens/quotes literal, implicit
    /// AND across terms). A query whose terms all strip away (e.g.
    /// quotes-only) matches NOTHING, mirroring `SearchRepo::search`; it
    /// never falls back to unfiltered. The caller decides whether
    /// whitespace-only input means "no filter" and passes `None`.
    ///
    /// Returns summary projections only: existence flags for the five
    /// document columns instead of their content, plus the metadata-derived
    /// sync badge (`synced_from`) and generation speed
    /// (`generation_stats`).
    pub fn query(
        conn: &Connection,
        search: Option<&str>,
        created_between: Option<(&str, &str)>,
        limit: u32,
        offset: u32,
    ) -> DbResult<Vec<RecordingSummary>> {
        // Column list mirrors row_to_summary's positional reads. The five
        // document columns project as `IS NOT NULL` flags — transcript/SOAP
        // text never leaves the DB for a list view.
        let mut sql = String::from(
            "SELECT id, filename, patient_name, duration_seconds, created_at, tags,
                    processing_status, metadata,
                    transcript IS NOT NULL, soap_note IS NOT NULL, referral IS NOT NULL,
                    letter IS NOT NULL, peer_discussion IS NOT NULL
             FROM recordings
             WHERE deleted_at IS NULL",
        );
        let mut params: Vec<Box<dyn rusqlite::types::ToSql>> = Vec::new();
        let mut next = 1usize;
        if let Some((start, end)) = created_between {
            sql.push_str(&format!(" AND julianday(created_at) >= julianday(?{next})"));
            params.push(Box::new(start.to_string()));
            next += 1;
            sql.push_str(&format!(" AND julianday(created_at) < julianday(?{next})"));
            params.push(Box::new(end.to_string()));
            next += 1;
        }
        if let Some(query_str) = search {
            let Some(match_str) = crate::search::literal_phrase_match(query_str) else {
                return Ok(Vec::new());
            };
            sql.push_str(&format!(
                " AND id IN (SELECT id FROM recordings_fts WHERE recordings_fts MATCH ?{next})"
            ));
            params.push(Box::new(match_str));
            next += 1;
        }
        sql.push_str(&format!(
            " ORDER BY julianday(created_at) DESC, id DESC LIMIT ?{next} OFFSET ?{}",
            next + 1
        ));
        params.push(Box::new(limit));
        params.push(Box::new(offset));

        let mut stmt = conn.prepare(sql.as_str())?;
        // Row-conversion failures PROPAGATE: silently dropping an
        // unreadable row would return a short page, which the caller reads
        // as "end of results" — pagination would stop early with no error
        // (the caller can't distinguish a dropped row from a true end).
        let summaries = stmt
            .query_map(
                rusqlite::params_from_iter(params.iter().map(|p| p.as_ref())),
                Self::row_to_summary,
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(summaries)
    }

    /// Replace all mutable fields of an existing recording.
    ///
    /// Stage14 E1a: this is an EXPLICIT whole-row mutation. It participates
    /// in durable content identity atomically: every content column it
    /// writes (transcript, soap_note, referral, letter, peer_discussion,
    /// chat — unconditionally, since a whole-row update assigns them all,
    /// even to identical values) and the logical synopsis target (when the
    /// incoming metadata's synopsis differs from the row's current one —
    /// set, change or removal) advance their generations inside the SAME
    /// savepoint as the row write. Status, tags, audio and sibling
    /// metadata never advance a text identity. Runtime status callers must
    /// use [`Self::set_processing_status`] instead.
    ///
    /// # Errors
    ///
    /// Returns [`DbError::NotFound`] if the recording does not exist.
    pub fn update(conn: &Connection, recording: &Recording) -> DbResult<()> {
        let status_json = serde_json::to_string(&recording.status)
            .map_err(|e| DbError::Migration(e.to_string()))?;
        let tags_json = serde_json::to_string(&recording.tags)
            .map_err(|e| DbError::Migration(e.to_string()))?;
        let metadata_json = recording.metadata.to_string();

        let now_rfc3339 = Utc::now().to_rfc3339();

        // Stage02 B1a stale-binding guard: a whole-row update must not
        // silently rebind a MANAGED audio binding (lifecycle PENDING or
        // FINALIZED in audio_artifact_state). The condition is atomic in
        // the UPDATE itself: the write proceeds only when the audio_path
        // is UNCHANGED or the recording has no managed binding. Path
        // changes on managed rows must go through
        // AudioArtifactsRepo::publish_binding / relocate_binding, which
        // rebind the evidence generation in the same transaction. This
        // catches stale in-memory copies racing a concurrent binding
        // publication (server PUT, download, import, relocation).
        let incoming_path = recording.audio_path.to_string_lossy().into_owned();

        use rusqlite::OptionalExtension;
        crate::with_immediate_tx_or_savepoint(conn, "fs_update_with_identity", |conn| {
            // Synopsis delta must be observed BEFORE the row write
            // overwrites the metadata column.
            let current_metadata_synopsis: Option<String> = conn
                .query_row(
                    "SELECT metadata FROM recordings WHERE id = ?1",
                    [&recording.id.to_string()],
                    |row| {
                        let raw: Option<String> = row.get(0)?;
                        Ok(raw
                            .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
                            .and_then(|md| synopsis_of_metadata(&md)))
                    },
                )
                .optional()?
                .flatten();

            let rows = conn.execute(
                "UPDATE recordings SET
                    filename = ?1,
                    transcript = ?2,
                    soap_note = ?3,
                    referral = ?4,
                    letter = ?5,
                    peer_discussion = ?6,
                    chat = ?7,
                    patient_name = ?8,
                    audio_path = ?9,
                    duration_seconds = ?10,
                    file_size_bytes = ?11,
                    stt_provider = ?12,
                    ai_provider = ?13,
                    tags = ?14,
                    processing_status = ?15,
                    metadata = ?16,
                    updated_at = ?17
                 WHERE id = ?18 AND deleted_at IS NULL
                   AND (
                        ?9 = (SELECT audio_path FROM recordings WHERE id = ?18)
                        OR NOT EXISTS (
                            SELECT 1 FROM audio_artifact_state s
                            WHERE s.recording_id = ?18
                              AND s.lifecycle IN ('PENDING', 'FINALIZED')
                        )
                   )",
                rusqlite::params![
                    recording.filename,
                    recording.transcript,
                    recording.soap_note,
                    recording.referral,
                    recording.letter,
                    recording.peer_discussion,
                    recording.chat,
                    recording.patient_name,
                    incoming_path,
                    recording.duration_seconds,
                    recording.file_size_bytes.map(|n| n as i64),
                    recording.stt_provider,
                    recording.ai_provider,
                    tags_json,
                    status_json,
                    metadata_json,
                    now_rfc3339,
                    recording.id.to_string(),
                ],
            )?;

            if rows == 0 {
                // Distinguish the two refusals: missing/trashed row vs a
                // guarded binding change. The re-query is on the same
                // connection after a failed conditional write.
                let visible: i64 = conn.query_row(
                    "SELECT COUNT(*) FROM recordings WHERE id = ?1 AND deleted_at IS NULL",
                    [&recording.id.to_string()],
                    |row| row.get(0),
                )?;
                if visible == 0 {
                    return Err(DbError::NotFound(format!("recording {}", recording.id)));
                }
                return Err(DbError::Constraint(format!(
                    "audio_path change on recording {} refused: a managed audio binding exists; \
                     use publish_binding/relocate_binding",
                    recording.id
                )));
            }

            // Identity adoption (Stage14 E1a): the six content columns are
            // assigned by every whole-row update — including assignments
            // identical to the stored value (an accepted target
            // assignment is a mutation). The synopsis target advances
            // only when the whole-metadata write actually changed it.
            for field in [
                ContentField::Transcript,
                ContentField::SoapNote,
                ContentField::Referral,
                ContentField::Letter,
                ContentField::PeerDiscussion,
                ContentField::Chat,
            ] {
                ContentIdentityRepo::advance_in_tx(conn, &recording.id, field)?;
            }
            if synopsis_of_metadata(&recording.metadata) != current_metadata_synopsis {
                ContentIdentityRepo::advance_in_tx(conn, &recording.id, ContentField::Synopsis)?;
            }
            Ok(())
        })
    }

    // Guard note: the WHERE clause above must keep `AND deleted_at IS NULL`.
    // Soft-deleted rows are de-indexed from the external-content FTS table;
    // an UPDATE firing the FTS update trigger on such a row fails with
    // SQLITE_CORRUPT. With the guard, updates to trashed rows are a clean
    // no-op → `NotFound` (callers surface "recording deleted").

    /// Update ONLY the audio-location columns (`audio_path`,
    /// `file_size_bytes`) of an existing recording, deliberately leaving
    /// `updated_at` untouched.
    ///
    /// Audio arrival is not a content change: the syncable fields
    /// (transcript, SOAP, …) didn't change, and the wire builder stamps
    /// every syncable field with max(revision, row). Bumping the row here
    /// would inflate those stamps with the audio arrival time and let a
    /// later pull overwrite a concurrent field edit on another machine
    /// with the older stored value — silent data loss. Callers touching
    /// actual content must use [`RecordingsRepo::update`] instead.
    ///
    /// # Errors
    ///
    /// Returns [`DbError::NotFound`] if the recording does not exist.
    pub fn update_audio_location(
        conn: &Connection,
        id: &Uuid,
        audio_path: &std::path::Path,
        file_size_bytes: Option<u64>,
    ) -> DbResult<()> {
        // Stage02 B1a stale-binding guard (same rule as
        // [`RecordingsRepo::update`]): an unguarded audio_path write must
        // not rebind a MANAGED binding. Binding changes go through
        // AudioArtifactsRepo::publish_binding / relocate_binding.
        let rows = conn.execute(
            "UPDATE recordings SET
                audio_path = ?1,
                file_size_bytes = ?2
             WHERE id = ?3 AND deleted_at IS NULL
               AND (
                    ?1 = (SELECT audio_path FROM recordings WHERE id = ?3)
                    OR NOT EXISTS (
                        SELECT 1 FROM audio_artifact_state s
                        WHERE s.recording_id = ?3
                          AND s.lifecycle IN ('PENDING', 'FINALIZED')
                    )
               )",
            rusqlite::params![
                audio_path.to_string_lossy().as_ref(),
                file_size_bytes.map(|n| n as i64),
                id.to_string(),
            ],
        )?;

        if rows == 0 {
            let visible: i64 = conn.query_row(
                "SELECT COUNT(*) FROM recordings WHERE id = ?1 AND deleted_at IS NULL",
                [&id.to_string()],
                |row| row.get(0),
            )?;
            if visible == 0 {
                return Err(DbError::NotFound(format!("recording {id}")));
            }
            return Err(DbError::Constraint(format!(
                "audio_path change on recording {id} refused: a managed audio binding exists; \
                 use publish_binding/relocate_binding"
            )));
        }
        Ok(())
    }

    /// Targeted persist for long-running producers (transcription, SOAP
    /// generation). These paths hold a recording snapshot across
    /// minutes-long operations; a whole-row [`RecordingsRepo::update`] on
    /// the stale snapshot would silently revert any column another writer
    /// changed in the window (the editor's field-level autosave, a
    /// concurrent document generator). This writes ONLY the carried
    /// columns, and merges the metadata PATCH into the CURRENT row's
    /// metadata at persist time — never a wholesale metadata write.
    ///
    /// `updated_at` still bumps: this is a real content change, and the
    /// sync wire builder's max(revision, row) stamp relies on it.
    ///
    /// # Errors
    ///
    /// Returns [`DbError::NotFound`] if the recording does not exist.
    pub fn persist_producer_update(
        conn: &Connection,
        id: &Uuid,
        update: &ProducerPersist,
    ) -> DbResult<()> {
        // IMMEDIATE: the metadata patch is a read-modify-write of the row's
        // CURRENT metadata. A DEFERRED transaction snapshots the metadata at
        // the SELECT; a concurrent writer committing before our UPDATE then
        // fails this persist with non-retryable SQLITE_BUSY_SNAPSHOT — after
        // the caller's (possibly minutes-long) LLM call. Taking the write
        // lock up front serializes the metadata writers instead.
        let tx = crate::unchecked_transaction_immediate(conn)?;

        // Persist-time metadata merge: read the row's CURRENT metadata
        // (not the producer's stale snapshot) and apply the patch. When
        // both the current value and the patch value are objects, merge
        // one level (so a `generation_stats` patch adds its doc-type key
        // without dropping sibling stats).
        let mut sets: Vec<String> = Vec::new();
        let mut params: Vec<Box<dyn rusqlite::types::ToSql>> = Vec::new();
        let mut next_idx = 1usize;

        if !update.metadata_patch.is_empty() || !update.metadata_remove.is_empty() {
            let current: Option<String> = tx
                .query_row(
                    "SELECT metadata FROM recordings WHERE id = ?1 AND deleted_at IS NULL",
                    [&id.to_string()],
                    |row| row.get(0),
                )
                .map_err(|e| match e {
                    rusqlite::Error::QueryReturnedNoRows => {
                        DbError::NotFound(format!("recording {id}"))
                    }
                    other => DbError::Sqlite(other),
                })?;
            let mut metadata: serde_json::Value = current
                .and_then(|s| serde_json::from_str(&s).ok())
                .unwrap_or(serde_json::Value::Null);
            if !metadata.is_object() {
                metadata = serde_json::json!({});
            }
            let obj = metadata.as_object_mut().expect("just made an object");
            for (key, value) in &update.metadata_patch {
                match (obj.get_mut(key), value) {
                    (
                        Some(serde_json::Value::Object(existing)),
                        serde_json::Value::Object(incoming),
                    ) => {
                        for (k, v) in incoming {
                            existing.insert(k.clone(), v.clone());
                        }
                    }
                    _ => {
                        obj.insert(key.clone(), value.clone());
                    }
                }
            }
            // Key removal (same transaction, applied after the patch so a
            // key listed in both disappears): for evidence keys that must
            // not outlive the transcript they described. Removal of an
            // absent key is a no-op, not an error.
            for key in &update.metadata_remove {
                obj.remove(key);
            }
            sets.push(format!("metadata = ?{next_idx}"));
            params.push(Box::new(metadata.to_string()));
            next_idx += 1;
        }

        if let Some(transcript) = &update.transcript {
            sets.push(format!("transcript = ?{next_idx}"));
            params.push(Box::new(transcript.clone()));
            next_idx += 1;
        }
        if let Some(soap_note) = &update.soap_note {
            sets.push(format!("soap_note = ?{next_idx}"));
            params.push(Box::new(soap_note.clone()));
            next_idx += 1;
        }
        if let Some(referral) = &update.referral {
            sets.push(format!("referral = ?{next_idx}"));
            params.push(Box::new(referral.clone()));
            next_idx += 1;
        }
        if let Some(letter) = &update.letter {
            sets.push(format!("letter = ?{next_idx}"));
            params.push(Box::new(letter.clone()));
            next_idx += 1;
        }
        if let Some(peer_discussion) = &update.peer_discussion {
            sets.push(format!("peer_discussion = ?{next_idx}"));
            params.push(Box::new(peer_discussion.clone()));
            next_idx += 1;
        }
        if let Some(stt_provider) = &update.stt_provider {
            sets.push(format!("stt_provider = ?{next_idx}"));
            params.push(Box::new(stt_provider.clone()));
            next_idx += 1;
        }
        if let Some(processing_status) = &update.processing_status {
            sets.push(format!("processing_status = ?{next_idx}"));
            params.push(Box::new(processing_status.clone()));
            next_idx += 1;
        }

        if sets.is_empty() && update.metadata_patch.is_empty() {
            return Ok(());
        }

        // Content change → row stamp moves (LWW rider dependency).
        let now_rfc3339 = Utc::now().to_rfc3339();
        sets.push(format!("updated_at = ?{next_idx}"));
        params.push(Box::new(now_rfc3339.clone()));
        next_idx += 1;

        params.push(Box::new(id.to_string()));
        let sql = format!(
            "UPDATE recordings SET {} WHERE id = ?{next_idx} AND deleted_at IS NULL",
            sets.join(", ")
        );

        let rows = tx.execute(
            sql.as_str(),
            rusqlite::params_from_iter(params.iter().map(|p| p.as_ref())),
        )?;
        // Rows == 0 → no such (active) recording: bail BEFORE stamping
        // revisions (dropping the tx rolls everything back) so a stale
        // producer persist can't leave orphan revision rows.
        if rows == 0 {
            return Err(DbError::NotFound(format!("recording {id}")));
        }

        // Field-revision coverage (2026-08-17 review item 8): every
        // syncable column this persist writes gets a precise per-field LWW
        // stamp, inside the same transaction so a crash can never land the
        // column write without its revision. Before this, producer paths
        // relied on the wire builder's max(revision, row) rider — which
        // works, but leaves the revision table stale and drops the origin
        // device for conflict display. Only the columns ACTUALLY written
        // are stamped, keeping the per-field clocks precise (an unrelated
        // field's revision must not move).
        let mut revision_fields: Vec<&str> = Vec::new();
        if update.transcript.is_some() {
            revision_fields.push("transcript");
        }
        if update.soap_note.is_some() {
            revision_fields.push("soap_note");
        }
        if update.referral.is_some() {
            revision_fields.push("referral");
        }
        if update.letter.is_some() {
            revision_fields.push("letter");
        }
        if update.peer_discussion.is_some() {
            revision_fields.push("peer_discussion");
        }
        if update.processing_status.is_some() {
            revision_fields.push("processing_status");
        }
        if !update.metadata_patch.is_empty() || !update.metadata_remove.is_empty() {
            revision_fields.push("metadata");
        }
        for field in revision_fields {
            crate::content_sync::ContentSyncRepo::upsert_revision(
                &tx,
                id,
                field,
                &now_rfc3339,
                None,
            )?;
        }

        // Stage14 E1a identity adoption — same transaction as the content
        // write and its LWW stamps: every text target this persist writes
        // advances exactly once (including same-value accepted writes).
        // The logical synopsis target advances only when the patch or the
        // removal list EXPLICITLY names `synopsis` — sibling metadata
        // (stats/format/context) never stamps a text identity. Status and
        // audio stay identity-neutral by design.
        for field in [
            (update.transcript.is_some(), ContentField::Transcript),
            (update.soap_note.is_some(), ContentField::SoapNote),
            (update.referral.is_some(), ContentField::Referral),
            (update.letter.is_some(), ContentField::Letter),
            (
                update.peer_discussion.is_some(),
                ContentField::PeerDiscussion,
            ),
        ] {
            if field.0 {
                ContentIdentityRepo::advance_in_tx(&tx, id, field.1)?;
            }
        }
        if update
            .metadata_patch
            .iter()
            .any(|(key, _)| key == "synopsis")
            || update.metadata_remove.iter().any(|key| key == "synopsis")
        {
            ContentIdentityRepo::advance_in_tx(&tx, id, ContentField::Synopsis)?;
        }

        tx.commit()?;
        Ok(())
    }

    /// Narrow status-only mutation for runtime status transitions
    /// (Stage14 E1a): writes `processing_status` (and the LWW-rider
    /// `updated_at` bump the whole-row path always made) WITHOUT touching
    /// any content column, and stamps the `processing_status` field
    /// revision STRICTLY — inside the same IMMEDIATE transaction, so a
    /// failed stamp fails the write instead of leaving committed status
    /// with stale sync metadata.
    ///
    /// Status is not content: no text identity advances here. This is the
    /// replacement for the whole-row [`Self::update`] the transcription
    /// path used to mark Processing — that stale snapshot write could
    /// revert a clinician's concurrent text edit column-by-column.
    ///
    /// # Errors
    ///
    /// Returns [`DbError::NotFound`] if the recording does not exist or is
    /// soft-deleted.
    pub fn set_processing_status(
        conn: &Connection,
        id: &Uuid,
        status: &ProcessingStatus,
    ) -> DbResult<()> {
        let status_json =
            serde_json::to_string(status).map_err(|e| DbError::Migration(e.to_string()))?;
        let tx = crate::unchecked_transaction_immediate(conn)?;
        let now_rfc3339 = Utc::now().to_rfc3339();
        let rows = tx.execute(
            "UPDATE recordings SET processing_status = ?1, updated_at = ?2
             WHERE id = ?3 AND deleted_at IS NULL",
            rusqlite::params![status_json, now_rfc3339, id.to_string()],
        )?;
        if rows == 0 {
            return Err(DbError::NotFound(format!("recording {id}")));
        }
        crate::content_sync::ContentSyncRepo::upsert_revision(
            &tx,
            id,
            "processing_status",
            &now_rfc3339,
            None,
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Delete a recording by ID (test-only helper; production code must use
    /// the soft-delete + ledgered/qualified purge pipeline).
    ///
    /// # Errors
    ///
    /// Returns [`DbError::NotFound`] if the recording does not exist.
    #[cfg(test)]
    pub fn delete(conn: &Connection, id: &Uuid) -> DbResult<()> {
        let id_str = id.to_string();
        let tx = crate::unchecked_transaction_immediate(conn)?;
        tx.execute(
            "INSERT INTO recordings_fts(rowid, id, filename, transcript, soap_note, referral, letter, patient_name)
             SELECT rowid, id, filename, transcript, soap_note, referral, letter, patient_name
             FROM recordings
             WHERE id = ?1
               AND NOT EXISTS (
                   SELECT 1 FROM recordings_fts_docsize d WHERE d.id = recordings.rowid
               )",
            [&id_str],
        )?;
        let rows = tx.execute("DELETE FROM recordings WHERE id = ?1", [&id_str])?;
        if rows == 0 {
            return Err(DbError::NotFound(format!("recording {id}")));
        }
        let chunks_deleted = crate::vectors::VectorsRepo::delete_by_document(&tx, &id_str)?;
        if graph_provenance_table_exists(&tx)? {
            prune_graph_provenance_in_tx(&tx, &id_str)?;
        }
        crate::audio_artifacts::AudioArtifactsRepo::purge_state(&tx, id)?;
        crate::audit::AuditRepo::append(
            &tx,
            crate::audit::actions::RECORDING_PURGE,
            "system",
            &format!("recording/{id_str}"),
            Some("mode=test_delete"),
        )?;
        optimize_fts_after_purge(&tx, chunks_deleted > 0)?;
        tx.commit()?;
        checkpoint_wal_truncate_best_effort(conn);
        Ok(())
    }

    /// Soft-delete: mark a recording as deleted without removing the row.
    ///
    /// The recording is hidden from all queries (via `deleted_at IS NULL`
    /// filtering). The frontend shows an Undo toast; if the user clicks Undo,
    /// [`restore`](Self::restore) clears the `deleted_at` field. A future purge
    /// sweeper will permanently delete soft-deleted recordings after 30 days.
    pub fn soft_delete(conn: &Connection, id: &Uuid) -> DbResult<()> {
        let now = chrono::Utc::now().to_rfc3339();
        // Single transaction: the row UPDATE and the FTS 'delete' must land
        // together. A crash between them leaves soft-deleted PHI still
        // searchable (disclosure), and a partial retry then fires the
        // trigger 'delete' against mismatched index state (SQLITE_CORRUPT).
        // `unchecked_transaction_immediate` takes the WAL write lock up front
        // so concurrent writers wait on `busy_timeout` instead of aborting
        // with `SQLITE_BUSY_SNAPSHOT`.
        let tx = crate::unchecked_transaction_immediate(conn)?;
        let rows = tx.execute(
            "UPDATE recordings SET deleted_at = ?1, updated_at = ?1 WHERE id = ?2 AND deleted_at IS NULL",
            rusqlite::params![now, id.to_string()],
        )?;
        if rows == 0 {
            return Err(DbError::NotFound(format!("recording {id}")));
        }
        // Remove from FTS so search doesn't surface the soft-deleted recording.
        // `recordings_fts` is an external-content FTS5 table: the 'delete'
        // command must be supplied the *currently indexed* column values.
        // Placeholder values ('') leave the index internally inconsistent,
        // and the next 'delete' for this rowid (e.g. the trigger fired by
        // `restore`'s UPDATE) then fails with SQLITE_CORRUPT.
        //
        // The error is propagated, not swallowed: warn-and-continue would
        // commit the row UPDATE with the row still indexed — the exact
        // inconsistent state the transaction exists to prevent. Failing
        // rolls both statements back, leaving the recording visible and
        // indexed, ready for a retry.
        tx.execute(
            "INSERT INTO recordings_fts(recordings_fts, rowid, id, filename, transcript, soap_note, referral, letter, patient_name)
             SELECT 'delete', rowid, id, filename, transcript, soap_note, referral, letter, patient_name
             FROM recordings WHERE id = ?1",
            [id.to_string()],
        )?;
        crate::audit::AuditRepo::append(
            &tx,
            crate::audit::actions::RECORDING_SOFT_DELETE,
            "user",
            &format!("recording/{id}"),
            None,
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Soft-delete every visible recording ("Move all to Trash").
    ///
    /// One transaction; per row the exact statement pair
    /// [`soft_delete`](Self::soft_delete) uses (row UPDATE + guarded FTS
    /// `'delete'` — see that method for why the pair must land together and
    /// why the `'delete'` needs the currently indexed column values).
    /// Returns the ids trashed, for the bulk tombstone push and the
    /// exact-set batch Undo (an Undo must never sweep in a recording
    /// deleted AFTER the move).
    ///
    /// Audio files and RAG vectors are preserved — undo owns them until the
    /// 30-day purge. Content-sync cursors are deliberately untouched:
    /// tombstones are the propagation mechanism (the periodic push
    /// re-travels them), and resetting the pull cursor would resurrect
    /// everything from a partner on the next pull.
    pub fn soft_delete_all(conn: &Connection) -> DbResult<Vec<Uuid>> {
        let now = chrono::Utc::now().to_rfc3339();
        let tx = crate::unchecked_transaction_immediate(conn)?;
        let id_strs: Vec<String> = {
            let mut stmt = tx.prepare("SELECT id FROM recordings WHERE deleted_at IS NULL")?;
            stmt.query_map([], |row| row.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?
        };
        let mut trashed = Vec::with_capacity(id_strs.len());
        {
            let mut update = tx.prepare(
                "UPDATE recordings SET deleted_at = ?1, updated_at = ?1 WHERE id = ?2 AND deleted_at IS NULL",
            )?;
            let mut fts_delete = tx.prepare(
                "INSERT INTO recordings_fts(recordings_fts, rowid, id, filename, transcript, soap_note, referral, letter, patient_name)
                 SELECT 'delete', rowid, id, filename, transcript, soap_note, referral, letter, patient_name
                 FROM recordings WHERE id = ?1",
            )?;
            for id_str in id_strs {
                let Ok(id) = Uuid::parse_str(&id_str) else {
                    continue;
                };
                let rows = update.execute(rusqlite::params![now, id_str])?;
                if rows == 0 {
                    // Defensive: unreachable under snapshot isolation (a
                    // concurrent writer yields SQLITE_BUSY, not zero rows);
                    // kept so a zero-row UPDATE can never fire the FTS
                    // 'delete' against an already-de-indexed row.
                    continue;
                }
                fts_delete.execute([&id_str])?;
                trashed.push(id);
            }
        }
        if !trashed.is_empty() {
            crate::audit::AuditRepo::append(
                &tx,
                crate::audit::actions::RECORDING_SOFT_DELETE_BULK,
                "user",
                "recordings/all",
                Some(&format!("count={}", trashed.len())),
            )?;
        }
        tx.commit()?;
        Ok(trashed)
    }

    /// The half-open `[start, end)` interval over `created_at` for ACTIVE
    /// rows, shared by [`soft_delete_created_between`](Self::soft_delete_created_between)
    /// and [`count_active_created_between`](Self::count_active_created_between).
    /// The `julianday()` comparison is copied VERBATIM from the
    /// `created_between` clause [`query`](Self::query) builds, so the date
    /// browser, the preview count, and the move can never disagree about a
    /// boundary or about the mixed-format `created_at` strings this table
    /// stores (see `query`'s timestamp-normalization notes). Callers
    /// validate the timestamps parse; the SQL is shared so the preview
    /// count and the move reference the same candidate set.
    const CREATED_ACTIVE_BETWEEN_WHERE: &'static str = "deleted_at IS NULL AND julianday(created_at) >= julianday(?1) AND julianday(created_at) < julianday(?2)";

    /// Soft-delete every ACTIVE recording created inside the half-open
    /// `[start, end)` window over `created_at` ("Move by date range to
    /// Trash"). One transaction; per row the exact statement pair
    /// [`soft_delete`](Self::soft_delete) uses (row UPDATE + guarded FTS
    /// `'delete'` — see that method for why the pair must land together),
    /// with candidate ids selected via
    /// [`CREATED_ACTIVE_BETWEEN_WHERE`](Self::CREATED_ACTIVE_BETWEEN_WHERE)
    /// and one shared `now` stamp (a single tombstone push batch, never
    /// per-row clock skew). Returns the ids trashed, for the bulk
    /// tombstone push and the exact-set batch Undo (an Undo must never
    /// sweep in a recording deleted AFTER the move).
    ///
    /// Rows already in Trash are neither re-stamped nor included in the
    /// returned set. Audio files and RAG vectors are preserved — undo owns
    /// them until the retention purge. Content-sync cursors are
    /// deliberately untouched: tombstones are the propagation mechanism
    /// (the periodic push re-travels them), and resetting the pull cursor
    /// would resurrect everything from a partner on the next pull.
    pub fn soft_delete_created_between(
        conn: &Connection,
        start_iso: &str,
        end_iso: &str,
    ) -> DbResult<Vec<Uuid>> {
        let now = chrono::Utc::now().to_rfc3339();
        let tx = crate::unchecked_transaction_immediate(conn)?;
        let id_strs: Vec<String> = {
            let mut stmt = tx.prepare(&format!(
                "SELECT id FROM recordings WHERE {}",
                Self::CREATED_ACTIVE_BETWEEN_WHERE
            ))?;
            stmt.query_map(rusqlite::params![start_iso, end_iso], |row| {
                row.get::<_, String>(0)
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?
        };
        let mut trashed = Vec::with_capacity(id_strs.len());
        {
            let mut update = tx.prepare(
                "UPDATE recordings SET deleted_at = ?1, updated_at = ?1 WHERE id = ?2 AND deleted_at IS NULL",
            )?;
            let mut fts_delete = tx.prepare(
                "INSERT INTO recordings_fts(recordings_fts, rowid, id, filename, transcript, soap_note, referral, letter, patient_name)
                 SELECT 'delete', rowid, id, filename, transcript, soap_note, referral, letter, patient_name
                 FROM recordings WHERE id = ?1",
            )?;
            for id_str in id_strs {
                let Ok(id) = Uuid::parse_str(&id_str) else {
                    continue;
                };
                let rows = update.execute(rusqlite::params![now, id_str])?;
                if rows == 0 {
                    // Defensive: unreachable under snapshot isolation (a
                    // concurrent writer yields SQLITE_BUSY, not zero rows);
                    // kept so a zero-row UPDATE can never fire the FTS
                    // 'delete' against an already-de-indexed row.
                    continue;
                }
                fts_delete.execute([&id_str])?;
                trashed.push(id);
            }
        }
        if !trashed.is_empty() {
            crate::audit::AuditRepo::append(
                &tx,
                crate::audit::actions::RECORDING_SOFT_DELETE_BULK,
                "user",
                "recordings/date_range",
                Some(&format!("count={}", trashed.len())),
            )?;
        }
        tx.commit()?;
        Ok(trashed)
    }

    /// Count ACTIVE recordings created inside the same half-open
    /// `[start, end)` window over `created_at` — the move-by-date-range
    /// preview-count surface. MUST use the same WHERE clause as
    /// [`soft_delete_created_between`](Self::soft_delete_created_between)
    /// so the preview and the execution reference the same candidate set.
    pub fn count_active_created_between(
        conn: &Connection,
        start_iso: &str,
        end_iso: &str,
    ) -> DbResult<u32> {
        let n: i64 = conn.query_row(
            &format!(
                "SELECT COUNT(*) FROM recordings WHERE {}",
                Self::CREATED_ACTIVE_BETWEEN_WHERE
            ),
            rusqlite::params![start_iso, end_iso],
            |r| r.get(0),
        )?;
        Ok(n as u32)
    }

    /// Whether the recording's row currently has an entry in the
    /// external-content FTS index.
    ///
    /// Plain SELECTs against `recordings_fts` (by rowid or column filter)
    /// read the CONTENT table and never observe de-indexing, and `id` is
    /// declared `UNINDEXED`, so no MATCH query can probe by id either. The
    /// `_docsize` shadow table is the membership oracle: FTS5 maintains
    /// exactly one row per indexed document (keyed by rowid), including
    /// documents whose indexed columns are all empty — no tokenization
    /// caveats. (The shadow table exists because the FTS5 table was not
    /// created with `columnsize=0`.)
    ///
    /// This is the membership probe the restore paths use to avoid
    /// double-indexing a tombstoned row that `set_encryption_done` already
    /// re-indexed (its insert is unconditional by design).
    pub(crate) fn fts_row_indexed(conn: &Connection, id: &str) -> DbResult<bool> {
        let indexed: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM recordings_fts_docsize
             WHERE rowid = (SELECT rowid FROM recordings WHERE id = ?1))",
            [id],
            |r| r.get(0),
        )?;
        Ok(indexed)
    }

    /// Restore a soft-deleted recording (undo).
    ///
    /// Clears `deleted_at` so the recording reappears in queries. Also
    /// re-inserts the FTS row so search finds it again.
    ///
    /// Before clearing `deleted_at`, the metadata is stamped with
    /// `retention_exempt: true` — a recording the user explicitly pulled
    /// back out of the trash must never be re-trashed by a later
    /// [`retention_soft_delete_older_than`](Self::retention_soft_delete_older_than)
    /// sweep.
    pub fn restore(conn: &Connection, id: &Uuid) -> DbResult<()> {
        // Single IMMEDIATE transaction for the read + FTS insert + UPDATE:
        // avoids WAL read-to-write snapshot upgrade failure and guarantees the
        // FTS re-insert and row UPDATE land together.
        let tx = crate::unchecked_transaction_immediate(conn)?;
        Self::restore_row_within_tx(&tx, id)?;
        tx.commit()?;
        Ok(())
    }

    /// Per-row restore logic inside a caller-owned transaction. Shared by
    /// [`restore`](Self::restore) (single) and the bulk restore paths
    /// ([`restore_many`](Self::restore_many),
    /// [`restore_all`](Self::restore_all),
    /// [`restore_deleted_between`](Self::restore_deleted_between)) so the
    /// `retention_exempt` stamp, the FTS membership probe, and the guarded
    /// re-index behave identically everywhere. The caller commits.
    ///
    /// Returns [`DbError::NotFound`] when the row is missing or not
    /// currently soft-deleted — bulk callers treat that as "skip", single
    /// restore propagates it.
    fn restore_row_within_tx(tx: &rusqlite::Transaction<'_>, id: &Uuid) -> DbResult<()> {
        // Read the current row (metadata + trash state) up front. A missing
        // row or one that isn't soft-deleted gets the same NotFound the
        // UPDATE-based check below has always produced — checked early so
        // no FTS mutation happens for non-restorable rows.
        let (metadata, deleted_at): (Option<String>, Option<String>) = tx
            .query_row(
                "SELECT metadata, deleted_at FROM recordings WHERE id = ?1",
                [&id.to_string()],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .map_err(|e| match e {
                rusqlite::Error::QueryReturnedNoRows => {
                    DbError::NotFound(format!("recording {id} (not deleted or not found)"))
                }
                other => DbError::Sqlite(other),
            })?;
        if deleted_at.is_none() {
            return Err(DbError::NotFound(format!(
                "recording {id} (not deleted or not found)"
            )));
        }
        // Stamp the exemption before clearing deleted_at. The metadata
        // column is JSON (`TEXT DEFAULT 'null'`); tolerate NULL, non-JSON,
        // and non-object values by falling back to `{}`.
        let mut meta: serde_json::Value = metadata
            .as_deref()
            .and_then(|s| serde_json::from_str(s).ok())
            .unwrap_or_else(|| serde_json::json!({}));
        if !meta.is_object() {
            meta = serde_json::json!({});
        }
        if let Some(obj) = meta.as_object_mut() {
            obj.insert("retention_exempt".to_string(), serde_json::json!(true));
        }
        let metadata_json = meta.to_string();
        // Re-add the FTS row BEFORE the UPDATE. `soft_delete` removed it,
        // and the `recordings_fts_update` trigger fires a 'delete' for the
        // old values on every UPDATE — for this external-content FTS table
        // that 'delete' must match the indexed state or the index corrupts
        // (SQLITE_CORRUPT).
        //
        // Membership probe: a tombstoned row can ALREADY be indexed —
        // `set_encryption_done` re-indexes trashed rows unconditionally
        // (trigger-corruption workaround), so an unconditional insert here
        // would DOUBLE-index it (duplicate search results, index drift).
        // A probe error falls back to inserting: that is the historical
        // behavior, and skipping on a failed probe could leave a restored
        // row unfindable.
        //
        // The error is propagated (`?`), not swallowed: warn-and-continue
        // would let the UPDATE below fire its trigger 'delete' against
        // absent index state — corrupting the index and wedging every
        // later FTS operation. Failing the restore leaves the row
        // consistently trashed + de-indexed, ready for a retry.
        match Self::fts_row_indexed(tx, &id.to_string()) {
            Ok(true) => {}
            probe => {
                if let Err(e) = probe {
                    tracing::warn!(
                        error_kind = e.phi_safe_category(),
                        "restore: FTS membership probe failed; re-indexing anyway"
                    );
                }
                tx.execute(
                    "INSERT INTO recordings_fts(rowid, id, filename, transcript, soap_note, referral, letter, patient_name)
                     SELECT rowid, id, filename, transcript, soap_note, referral, letter, patient_name
                     FROM recordings WHERE id = ?1",
                    [id.to_string()],
                )?;
            }
        }
        let now_rfc3339 = chrono::Utc::now().to_rfc3339();
        let rows = tx.execute(
            "UPDATE recordings SET deleted_at = NULL, local_deleted_at = NULL, updated_at = ?1, metadata = ?2 WHERE id = ?3 AND deleted_at IS NOT NULL",
            rusqlite::params![now_rfc3339, metadata_json, id.to_string()],
        )?;
        if rows == 0 {
            return Err(DbError::NotFound(format!(
                "recording {id} (not deleted or not found)"
            )));
        }
        // #6.10: Reconcile `purged_recordings` atomically with local restore.
        // If this tombstone originated from `apply_purged_refs`, leaving its
        // id in `purged_recordings` while active would create a contradictory
        // local state and broadcast stale `PurgedRef`s for an active recording.
        // Removing the local ledger entry preserves the local undo window
        // while peers that already hard-deleted the row retain their own
        // id-only resurrection fence (`purge_ledger_refuses`).
        tx.execute(
            "DELETE FROM purged_recordings WHERE id = ?1",
            [id.to_string()],
        )?;
        crate::content_sync::ContentSyncRepo::upsert_revision(
            tx,
            id,
            "metadata",
            &now_rfc3339,
            None,
        )?;
        crate::audit::AuditRepo::append(
            tx,
            crate::audit::actions::RECORDING_RESTORE,
            "user",
            &format!("recording/{id}"),
            None,
        )?;
        Ok(())
    }

    /// Restore the given soft-deleted recordings (batch Undo / bulk
    /// restore) in ONE transaction, with the same per-row semantics as
    /// [`restore`](Self::restore) (`retention_exempt` stamp, FTS membership
    /// probe, guarded re-index).
    ///
    /// Returns the ids ACTUALLY restored. An id that is not currently
    /// soft-deleted (already restored, active, purged, or never existed)
    /// is skipped, not an error — a batch Undo racing another restore or
    /// the purge sweeper must restore what it can. Any other DB error
    /// aborts the whole transaction (all-or-nothing).
    pub fn restore_many(conn: &Connection, ids: &[Uuid]) -> DbResult<Vec<Uuid>> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let tx = crate::unchecked_transaction_immediate(conn)?;
        let mut restored = Vec::with_capacity(ids.len());
        for id in ids {
            match Self::restore_row_within_tx(&tx, id) {
                Ok(()) => restored.push(*id),
                Err(DbError::NotFound(_)) => continue,
                Err(e) => return Err(e),
            }
        }
        tx.commit()?;
        Ok(restored)
    }

    /// Restore EVERY soft-deleted recording ("Restore all") in one
    /// transaction, with the same per-row semantics as
    /// [`restore`](Self::restore). Returns the ids actually restored.
    pub fn restore_all(conn: &Connection) -> DbResult<Vec<Uuid>> {
        let tx = crate::unchecked_transaction_immediate(conn)?;
        let id_strs: Vec<String> = {
            let mut stmt = tx.prepare("SELECT id FROM recordings WHERE deleted_at IS NOT NULL")?;
            stmt.query_map([], |row| row.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?
        };
        let mut restored = Vec::with_capacity(id_strs.len());
        for id_str in id_strs {
            let Ok(id) = Uuid::parse_str(&id_str) else {
                continue;
            };
            match Self::restore_row_within_tx(&tx, &id) {
                Ok(()) => restored.push(id),
                Err(DbError::NotFound(_)) => continue,
                Err(e) => return Err(e),
            }
        }
        tx.commit()?;
        Ok(restored)
    }

    /// The half-open `[start, end)` interval over `deleted_at` shared by
    /// [`restore_deleted_between`](Self::restore_deleted_between) and
    /// [`count_deleted_between`](Self::count_deleted_between). `datetime()`
    /// on both sides matches the retention sweep's comparison convention
    /// and correctly orders the RFC3339-with-offset strings this table
    /// stores. Callers validate the timestamps parse; the SQL is shared so
    /// the preview count and the restore can never disagree about the
    /// candidate set's boundaries.
    const DELETED_BETWEEN_WHERE: &'static str = "deleted_at IS NOT NULL AND datetime(COALESCE(local_deleted_at, deleted_at)) >= datetime(?1) AND datetime(COALESCE(local_deleted_at, deleted_at)) < datetime(?2)";

    /// Restore every recording moved to Trash inside the half-open
    /// `[start, end)` interval (exact local-calendar-day restore: the
    /// frontend sends `[local-midnight, next-local-midnight)` as UTC
    /// RFC3339). One transaction, per-row semantics identical to
    /// [`restore`](Self::restore). Returns the ids actually restored.
    pub fn restore_deleted_between(
        conn: &Connection,
        start_iso: &str,
        end_iso: &str,
    ) -> DbResult<Vec<Uuid>> {
        let tx = crate::unchecked_transaction_immediate(conn)?;
        let id_strs: Vec<String> = {
            let mut stmt = tx.prepare(&format!(
                "SELECT id FROM recordings WHERE {}",
                Self::DELETED_BETWEEN_WHERE
            ))?;
            stmt.query_map(rusqlite::params![start_iso, end_iso], |row| {
                row.get::<_, String>(0)
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?
        };
        let mut restored = Vec::with_capacity(id_strs.len());
        for id_str in id_strs {
            let Ok(id) = Uuid::parse_str(&id_str) else {
                continue;
            };
            match Self::restore_row_within_tx(&tx, &id) {
                Ok(()) => restored.push(id),
                Err(DbError::NotFound(_)) => continue,
                Err(e) => return Err(e),
            }
        }
        tx.commit()?;
        Ok(restored)
    }

    /// Count recordings moved to Trash inside the same half-open
    /// `[start, end)` interval — the D6 preview-count surface. MUST use
    /// the same WHERE clause as [`restore_deleted_between`](Self::restore_deleted_between)
    /// so the preview and the execution reference the same candidate set.
    pub fn count_deleted_between(
        conn: &Connection,
        start_iso: &str,
        end_iso: &str,
    ) -> DbResult<u32> {
        let n: i64 = conn.query_row(
            &format!(
                "SELECT COUNT(*) FROM recordings WHERE {}",
                Self::DELETED_BETWEEN_WHERE
            ),
            rusqlite::params![start_iso, end_iso],
            |r| r.get(0),
        )?;
        Ok(n as u32)
    }

    /// List soft-deleted recordings for the Trash view, newest deletion
    /// first. Returns `(page, total)` — the total is the authoritative
    /// trashed count (badge, "M in Trash" copy), independent of paging.
    ///
    /// The summary carries ONLY structural metadata (id, filename,
    /// patient_name, duration, created_at, deleted_at) — never
    /// transcript/SOAP content.
    pub fn list_trashed(
        conn: &Connection,
        limit: u32,
        offset: u32,
    ) -> DbResult<(Vec<TrashedRecordingSummary>, u32)> {
        // Read transaction keeps the total count and page query on the same
        // snapshot. Both queries include EVERY soft-deleted row (`deleted_at
        // IS NOT NULL`), aligned with `list_soft_deleted_snapshot` (L6c), so
        // an unparseable timestamp never hides a trashed row from `trashedTotal`
        // or disables Purge Now. Valid timestamps sort chronologically newest
        // first across mixed RFC3339 / SQLite formats; rows with unparseable
        // timestamps sort last and fall back to UNIX_EPOCH for display.
        let tx = conn.unchecked_transaction()?;
        let total: i64 = tx.query_row(
            "SELECT COUNT(*) FROM recordings
             WHERE deleted_at IS NOT NULL",
            [],
            |r| r.get(0),
        )?;
        let (rows, dropped) = {
            let mut stmt = tx.prepare(
                "SELECT id, filename, patient_name, duration_seconds, created_at, COALESCE(local_deleted_at, deleted_at)
                 FROM recordings
                 WHERE deleted_at IS NOT NULL
                 ORDER BY CASE WHEN datetime(COALESCE(local_deleted_at, deleted_at)) IS NULL THEN 1 ELSE 0 END ASC,
                          datetime(COALESCE(local_deleted_at, deleted_at)) DESC,
                          id ASC
                 LIMIT ?1 OFFSET ?2",
            )?;
            let mut rows = Vec::new();
            let mut dropped = 0u32;
            let iter = stmt.query_map(rusqlite::params![limit, offset], |row| {
                let id_str: String = row.get(0)?;
                let id = Uuid::parse_str(&id_str).map_err(|e| {
                    tracing::warn!(
                        error_kind = "uuid_parse",
                        "unparseable recording id in trash listing"
                    );
                    rusqlite::Error::FromSqlConversionFailure(
                        0,
                        rusqlite::types::Type::Text,
                        Box::new(e),
                    )
                })?;
                let created_at_str: String = row.get(4)?;
                let deleted_at_str: String = row.get(5)?;
                let created_at =
                    crate::parse_db_timestamp(4, &created_at_str, "recordings.created_at")
                        .unwrap_or(DateTime::<Utc>::UNIX_EPOCH);
                let deleted_at =
                    crate::parse_db_timestamp(5, &deleted_at_str, "recordings.deleted_at")
                        .unwrap_or(DateTime::<Utc>::UNIX_EPOCH);
                Ok(TrashedRecordingSummary {
                    id,
                    filename: row.get(1)?,
                    patient_name: row.get(2)?,
                    duration_seconds: row.get(3)?,
                    created_at,
                    deleted_at,
                })
            })?;
            for r in iter {
                match r {
                    Ok(item) => rows.push(item),
                    Err(e) => {
                        dropped += 1;
                        tracing::warn!(
                            error_kind = crate::sqlite_error_category(&e),
                            "dropping unreadable row in trash listing"
                        );
                    }
                }
            }
            (rows, dropped)
        };
        tx.commit()?;
        Ok((rows, (total.max(0) as u32).saturating_sub(dropped)))
    }

    /// Transactional retention soft-delete for a single candidate: rechecks
    /// active state (`deleted_at IS NULL`), creation cutoff, and
    /// `retention_exempt` inside the same `IMMEDIATE` transaction as the
    /// tombstone UPDATE, FTS `'delete'`, and audit record so a concurrent
    /// `restore()` or metadata exemption update cannot race with retention.
    fn retention_soft_delete_one(conn: &Connection, id: &Uuid, cutoff: &str) -> DbResult<bool> {
        use rusqlite::OptionalExtension;
        let id_str = id.to_string();
        let now = chrono::Utc::now().to_rfc3339();
        let tx = crate::unchecked_transaction_immediate(conn)?;
        let current_meta: Option<Option<String>> = tx
            .query_row(
                "SELECT metadata FROM recordings
                  WHERE id = ?1
                    AND deleted_at IS NULL
                    AND datetime(created_at) < datetime(?2)",
                rusqlite::params![&id_str, cutoff],
                |row| row.get(0),
            )
            .optional()?;
        let Some(metadata) = current_meta else {
            return Ok(false);
        };
        let exempt = metadata
            .as_deref()
            .and_then(|s| serde_json::from_str::<serde_json::Value>(s).ok())
            .and_then(|m| m.get("retention_exempt").and_then(|v| v.as_bool()))
            .unwrap_or(false);
        if exempt {
            return Ok(false);
        }
        let rows = tx.execute(
            "UPDATE recordings SET deleted_at = ?1, updated_at = ?1
              WHERE id = ?2 AND deleted_at IS NULL",
            rusqlite::params![now, &id_str],
        )?;
        if rows == 0 {
            return Ok(false);
        }
        tx.execute(
            "INSERT INTO recordings_fts(recordings_fts, rowid, id, filename, transcript, soap_note, referral, letter, patient_name)
             SELECT 'delete', rowid, id, filename, transcript, soap_note, referral, letter, patient_name
             FROM recordings WHERE id = ?1",
            [&id_str],
        )?;
        crate::audit::AuditRepo::append(
            &tx,
            crate::audit::actions::RECORDING_RETENTION_SOFT_DELETE,
            "system",
            &format!("recording/{id_str}"),
            None,
        )?;
        tx.commit()?;
        Ok(true)
    }

    /// Retention sweep: soft-delete every visible recording older than the
    /// cutoff whose metadata does not carry `retention_exempt`. Returns the
    /// ids trashed (for count-only logging — never content). Idempotent:
    /// rows already in trash are never touched.
    pub fn retention_soft_delete_older_than(
        conn: &Connection,
        days: u32,
        now: DateTime<Utc>,
    ) -> DbResult<Vec<Uuid>> {
        let cutoff = (now - chrono::TimeDelta::days(days as i64)).to_rfc3339();
        // `datetime(...) < datetime(?)` matches the tombstone sweeper's
        // convention (src-tauri state.rs) and correctly compares the
        // RFC3339-with-offset strings this table stores.
        let mut stmt = conn.prepare(
            "SELECT id, metadata FROM recordings
              WHERE deleted_at IS NULL AND datetime(created_at) < datetime(?1)",
        )?;
        let rows: Vec<(String, Option<String>)> = stmt
            .query_map(rusqlite::params![cutoff], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))
            })?
            .collect::<std::result::Result<_, _>>()?;

        let mut trashed = Vec::new();
        for (id_str, metadata) in rows {
            let Ok(id) = Uuid::parse_str(&id_str) else {
                continue;
            };
            let exempt = metadata
                .as_deref()
                .and_then(|s| serde_json::from_str::<serde_json::Value>(s).ok())
                .and_then(|m| m.get("retention_exempt").and_then(|v| v.as_bool()))
                .unwrap_or(false);
            if exempt {
                continue;
            }
            if Self::retention_soft_delete_one(conn, &id, &cutoff)? {
                trashed.push(id);
            }
        }
        Ok(trashed)
    }

    /// List soft-deleted recordings older than the cutoff (days), for callers
    /// that clean up external resources (RAG vectors, audio files) before
    /// purging rows. Returns (id, audio_path) pairs.
    ///
    /// # Errors
    ///
    /// Returns [`DbError::Sqlite`] if the query fails. Rows with an
    /// unparseable id are skipped (logged) rather than aborting the sweep.
    pub fn list_soft_deleted_older_than(
        conn: &Connection,
        days: u32,
        now: DateTime<Utc>,
    ) -> DbResult<Vec<(Uuid, String)>> {
        let cutoff = (now - chrono::TimeDelta::days(days as i64)).to_rfc3339();
        let mut stmt = conn.prepare(
            "SELECT id, audio_path FROM recordings
              WHERE deleted_at IS NOT NULL
                AND datetime(COALESCE(local_deleted_at, deleted_at)) < datetime(?1)
                AND (encryption_pending IS NULL OR encryption_pending = 0)",
        )?;
        let rows = stmt
            .query_map(rusqlite::params![cutoff], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))
            })?
            .filter_map(|r| {
                r.map_err(|e| {
                    tracing::warn!(
                        error_kind = crate::sqlite_error_category(&e),
                        "dropping unreadable row in tombstone listing"
                    )
                })
                .ok()
            })
            .filter_map(|(id_str, path)| match Uuid::parse_str(&id_str) {
                Ok(id) => Some((id, path.unwrap_or_default())),
                Err(_) => {
                    tracing::warn!(
                        error_kind = "uuid_parse",
                        "unparseable recording id in tombstone listing"
                    );
                    None
                }
            })
            .collect();
        Ok(rows)
    }

    /// Count soft-deleted recordings past the purge cutoff, without listing their
    /// audio paths.
    ///
    /// This backs the "shortening the undo window will delete N recordings"
    /// confirmation: it must answer the same question as
    /// [`RecordingsRepo::list_soft_deleted_older_than`] using the same predicate
    /// (including the mid-encryption exclusion), so the number shown to the user
    /// is the number the next sweep will actually purge.
    pub fn count_soft_deleted_older_than(
        conn: &Connection,
        days: u32,
        now: DateTime<Utc>,
    ) -> DbResult<u32> {
        let cutoff = (now - chrono::TimeDelta::days(days as i64)).to_rfc3339();
        let count: i64 = conn.query_row(
            "SELECT COUNT(*) FROM recordings
              WHERE deleted_at IS NOT NULL
                AND datetime(COALESCE(local_deleted_at, deleted_at)) < datetime(?1)
                AND (encryption_pending IS NULL OR encryption_pending = 0)",
            rusqlite::params![cutoff],
            |row| row.get(0),
        )?;
        Ok(count.max(0) as u32)
    }

    /// Hard-delete soft-deleted rows by id, keeping the FTS index consistent:
    /// re-inserts each row into the external-content index immediately before
    /// the DELETE so the delete-trigger's 'delete' command matches indexed
    /// state. Transactional — all rows or none. Skips ids that are not
    /// currently soft-deleted (safety). Returns the ids actually purged.
    ///
    /// `soft_delete` removed these rowids from `recordings_fts` when they
    /// were trashed; without the re-insert, the `recordings_fts_delete`
    /// trigger issues a 'delete' for a rowid the index no longer holds,
    /// which SQLite reports as `SQLITE_CORRUPT` ("database disk image is
    /// malformed") — the raw `DELETE` this replaces never succeeded.
    ///
    /// **Production callers should use
    /// [`RecordingsRepo::purge_soft_deleted_with_ledger`],
    /// [`RecordingsRepo::purge_soft_deleted_older_than_with_ledger_outcome_qualified`],
    /// or [`RecordingsRepo::purge_soft_deleted_snapshot_with_ledger_qualified`]**
    /// so every permanent deletion writes the `purged_recordings` ledger that
    /// prevents sync resurrection. This non-ledger variant is retained for
    /// non-ledgered test fixtures.
    ///
    /// # Errors
    ///
    /// Returns [`DbError::Sqlite`] on any failure; the transaction is rolled
    /// back and no rows are removed.
    pub fn purge_soft_deleted(conn: &Connection, ids: &[Uuid]) -> DbResult<Vec<Uuid>> {
        Self::purge_soft_deleted_core(
            conn,
            ids,
            false,
            None,
            &[],
            &std::collections::HashSet::new(),
        )
        .map(project_purged_ids)
    }

    /// [`RecordingsRepo::purge_soft_deleted`], plus a write to the
    /// `purged_recordings` ledger for every id actually purged — in the SAME
    /// transaction as the row deletion, so a durable deletion can never land
    /// without its resurrection block (or vice versa).
    ///
    /// The ledger is what lets `ContentSyncRepo::merge_incoming` refuse a
    /// stale live copy of the recording pushed later by a machine that
    /// missed the practice-wide deletion: same-UUID + ledger hit is always a
    /// stale copy, since genuinely re-created content gets a new UUID.
    ///
    /// **HIPAA note:** the ledger stores the recording id and a purge
    /// timestamp only — never filenames, transcripts, or any other content.
    ///
    /// Only ids whose rows were actually deleted are ledgered; a visible id
    /// passed by mistake is neither purged nor ledgered (a spurious ledger
    /// entry would over-block a later legitimate sync insert of that id).
    ///
    /// # Errors
    ///
    /// Returns [`DbError::Sqlite`] on any failure; the transaction is rolled
    /// back, no rows are removed, and no ledger entries are written.
    pub fn purge_soft_deleted_with_ledger(conn: &Connection, ids: &[Uuid]) -> DbResult<Vec<Uuid>> {
        Self::purge_soft_deleted_core(
            conn,
            ids,
            true,
            None,
            &[],
            &std::collections::HashSet::new(),
        )
        .map(project_purged_ids)
    }

    /// Retention-policy purge: recheck the age and encryption guards inside
    /// the deletion transaction, not just in the earlier candidate listing.
    /// Explicit/manual purges keep their separate, age-independent API.
    pub fn purge_soft_deleted_older_than_with_ledger(
        conn: &Connection,
        ids: &[Uuid],
        days: u32,
        now: DateTime<Utc>,
    ) -> DbResult<Vec<Uuid>> {
        let cutoff = (now - chrono::TimeDelta::days(days as i64)).to_rfc3339();
        Self::purge_soft_deleted_core(
            conn,
            ids,
            true,
            Some(&cutoff),
            &[],
            &std::collections::HashSet::new(),
        )
        .map(project_purged_ids)
    }

    /// Age-qualified richer adapter (Stage08 C1): the SAME transaction as
    /// [`RecordingsRepo::purge_soft_deleted_older_than_with_ledger`], but
    /// returning the shared [`SnapshotPurgeOutcome`] so the automatic
    /// retention caller consumes the CURRENT committed audio bindings and
    /// the durable cleanup intent — never a stale listing's paths.
    ///
    /// `protected`/`changed` stay empty: those distinctions belong to the
    /// manual snapshot contract; this API's eligibility (trash + strict
    /// age + encryption, all rechecked in-transaction) simply does not
    /// purge a row that fails the predicate.
    pub fn purge_soft_deleted_older_than_with_ledger_outcome(
        conn: &Connection,
        ids: &[Uuid],
        days: u32,
        now: DateTime<Utc>,
    ) -> DbResult<SnapshotPurgeOutcome> {
        let cutoff = (now - chrono::TimeDelta::days(days as i64)).to_rfc3339();
        Self::purge_soft_deleted_core(
            conn,
            ids,
            true,
            Some(&cutoff),
            &[],
            &std::collections::HashSet::new(),
        )
    }

    /// Age-qualified richer adapter WITH qualified cleanup proofs
    /// (Stage10 C2): the SAME transaction as
    /// [`RecordingsRepo::purge_soft_deleted_older_than_with_ledger`],
    /// but each purged row's immutable intent binds the file-object
    /// identity prepared by the caller under the artifact mutation guard
    /// — revalidated in this transaction against the row's CURRENT path
    /// and B generation. Unmatched rows get explicit unbound intents.
    pub fn purge_soft_deleted_older_than_with_ledger_outcome_qualified(
        conn: &Connection,
        ids: &[Uuid],
        days: u32,
        now: DateTime<Utc>,
        proofs: &[crate::cleanup_intent::PreparedCleanupProof],
    ) -> DbResult<SnapshotPurgeOutcome> {
        Self::purge_soft_deleted_older_than_with_ledger_outcome_qualified_excluding(
            conn,
            ids,
            days,
            now,
            proofs,
            &std::collections::HashSet::new(),
        )
    }

    /// [`Self::purge_soft_deleted_older_than_with_ledger_outcome_qualified`]
    /// with an optional `alias_owned_paths` exclusion set (L5a): raw
    /// `audio_path` strings whose canonical target was detected during guarded
    /// preflight as owned by a surviving recording via a lexical/canonical
    /// alias are skipped from cleanup-intent enqueueing instead of creating
    /// permanently `Blocked` queue entries.
    pub fn purge_soft_deleted_older_than_with_ledger_outcome_qualified_excluding(
        conn: &Connection,
        ids: &[Uuid],
        days: u32,
        now: DateTime<Utc>,
        proofs: &[crate::cleanup_intent::PreparedCleanupProof],
        alias_owned_paths: &std::collections::HashSet<String>,
    ) -> DbResult<SnapshotPurgeOutcome> {
        let cutoff = (now - chrono::TimeDelta::days(days as i64)).to_rfc3339();
        Self::purge_soft_deleted_core(conn, ids, true, Some(&cutoff), proofs, alias_owned_paths)
    }

    /// Snapshot of EVERY purge-eligible tombstone in the database for the
    /// manual "Purge Now" confirmation — all ages (including fresh and
    /// future-dated tombstones; the age-based retention windows do not
    /// apply), excluding rows still mid-encryption. Returns the candidates
    /// plus the count of protected (encryption-pending trashed) rows so the
    /// caller can report them honestly.
    pub fn list_soft_deleted_snapshot(
        conn: &Connection,
    ) -> DbResult<(Vec<TrashPurgeSnapshotCandidate>, u32)> {
        // Read transaction keeps the candidate list and protected count on
        // the exact same snapshot so concurrent `set_encryption_done` cannot
        // drop a row from both or double-count it.
        let tx = conn.unchecked_transaction()?;
        let candidates = {
            let mut stmt = tx.prepare(
                "SELECT id, deleted_at FROM recordings
                  WHERE deleted_at IS NOT NULL
                    AND (encryption_pending IS NULL OR encryption_pending = 0)",
            )?;
            let rows: Vec<TrashPurgeSnapshotCandidate> = stmt
                .query_map([], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                })?
                .filter_map(|r| {
                    r.map_err(|e| {
                        tracing::warn!(
                            error_kind = crate::sqlite_error_category(&e),
                            "dropping unreadable row in trash snapshot"
                        )
                    })
                    .ok()
                })
                .filter_map(|(id_str, deleted_at)| match Uuid::parse_str(&id_str) {
                    Ok(id) => Some(TrashPurgeSnapshotCandidate { id, deleted_at }),
                    Err(_) => {
                        tracing::warn!(
                            error_kind = "uuid_parse",
                            "unparseable recording id in trash snapshot"
                        );
                        None
                    }
                })
                .collect();
            rows
        };
        let protected: i64 = tx.query_row(
            "SELECT COUNT(*) FROM recordings
              WHERE deleted_at IS NOT NULL
                AND encryption_pending IS NOT NULL
                AND encryption_pending != 0",
            [],
            |r| r.get(0),
        )?;
        tx.commit()?;
        Ok((candidates, protected.max(0) as u32))
    }

    /// Manual, age-independent, EXACT-SET purge for the "Purge Now" flow.
    ///
    /// The snapshot comes from [`RecordingsRepo::list_soft_deleted_snapshot`]
    /// at preview time; every candidate is re-verified inside ONE deletion
    /// transaction against the reviewed tombstone identity
    /// (`id` + raw stored `deleted_at`) plus the `deleted_at IS NOT NULL`
    /// and mid-encryption guards. A row that stopped matching (restored,
    /// re-trashed with a new deletion, purged elsewhere) is reported as
    /// `changed`, never deleted, never ledgered — a same-count set swap or a
    /// record trashed while the dialog was open cannot silently join the
    /// destructive operation. FTS consistency and the
    /// `purged_recordings`-ledger discipline are identical to
    /// [`RecordingsRepo::purge_soft_deleted_with_ledger`]: the guarded
    /// re-index runs immediately before the DELETE, and only ids whose rows
    /// were actually deleted are ledgered.
    pub fn purge_soft_deleted_snapshot_with_ledger(
        conn: &Connection,
        snapshot: &[TrashPurgeSnapshotCandidate],
    ) -> DbResult<SnapshotPurgeOutcome> {
        Self::purge_soft_deleted_snapshot_with_ledger_qualified(conn, snapshot, &[])
    }

    /// The manual snapshot purge with QUALIFIED cleanup proofs (Stage10
    /// C2): `proofs` were prepared by the production orchestration while
    /// it held the artifact mutation guard, outside this transaction.
    /// Inside the transaction the CURRENT binding (path AND the B
    /// audio-artifact generation, captured BEFORE the destructive cascade
    /// deletes `audio_artifact_state`) must match the proof exactly
    /// before the proof's file identity binds to the immutable intent;
    /// unmatched rows get explicit unbound intents (no destructive
    /// authority) instead of stale file authority.
    pub fn purge_soft_deleted_snapshot_with_ledger_qualified(
        conn: &Connection,
        snapshot: &[TrashPurgeSnapshotCandidate],
        proofs: &[crate::cleanup_intent::PreparedCleanupProof],
    ) -> DbResult<SnapshotPurgeOutcome> {
        Self::purge_soft_deleted_snapshot_with_ledger_qualified_excluding(
            conn,
            snapshot,
            proofs,
            &std::collections::HashSet::new(),
        )
    }

    /// [`Self::purge_soft_deleted_snapshot_with_ledger_qualified`] with an
    /// optional `alias_owned_paths` exclusion set (L5a): raw `audio_path`
    /// strings whose canonical target was detected during guarded preflight as
    /// owned by a surviving recording via a lexical/canonical alias are
    /// skipped from cleanup-intent enqueueing instead of creating permanently
    /// `Blocked` queue entries.
    pub fn purge_soft_deleted_snapshot_with_ledger_qualified_excluding(
        conn: &Connection,
        snapshot: &[TrashPurgeSnapshotCandidate],
        proofs: &[crate::cleanup_intent::PreparedCleanupProof],
        alias_owned_paths: &std::collections::HashSet<String>,
    ) -> DbResult<SnapshotPurgeOutcome> {
        use rusqlite::OptionalExtension;

        let tx = crate::unchecked_transaction_immediate(conn)?;
        let purged_at = Utc::now().to_rfc3339();
        let has_graph_table = graph_provenance_table_exists(&tx)?;
        let mut outcome = SnapshotPurgeOutcome::default();
        let mut total_chunks_deleted: u32 = 0;
        // Captured bindings (path + generation + authorized finalized
        // evidence) for the outbox merge — the public `purged` pairs stay
        // (id, path) per the reviewed C1 interface; the generation and
        // evidence are internal capture-before-cascade.
        let mut captured: Vec<CapturedBinding> = Vec::new();
        let mut seen_ids = std::collections::HashSet::with_capacity(snapshot.len());
        for cand in snapshot {
            if !seen_ids.insert(cand.id) {
                continue;
            }
            let id_str = cand.id.to_string();
            // Classify under the reviewed identity, inside the transaction.
            // `deleted_at = ?2` string-compares the raw stored values, so
            // only the exact reviewed deletion matches. The generation and
            // the FINALIZED ciphertext evidence are captured HERE, before
            // the cascade deletes the evidence row.
            let classified: Option<ClassifiedSnapshotBinding> = {
                let mut classify_stmt = tx.prepare_cached(
                    "SELECT r.audio_path, a.generation, COALESCE(r.encryption_pending, 0),
                            a.lifecycle, a.ciphertext_sha256, a.ciphertext_len
                     FROM recordings r
                     LEFT JOIN audio_artifact_state a ON a.recording_id = r.id
                     WHERE r.id = ?1 AND r.deleted_at IS NOT NULL AND r.deleted_at = ?2",
                )?;
                classify_stmt
                    .query_row(rusqlite::params![id_str, cand.deleted_at], |row| {
                        Ok((
                            row.get(0)?,
                            row.get(1)?,
                            row.get(2)?,
                            row.get(3)?,
                            row.get(4)?,
                            row.get(5)?,
                        ))
                    })
                    .optional()?
            };
            let Some((audio_path, generation, encryption_pending, lifecycle, ct_sha, ct_len)) =
                classified
            else {
                outcome.changed.push(cand.id);
                continue;
            };
            if encryption_pending != 0 {
                outcome.protected.push(cand.id);
                continue;
            }
            // Same shared guarded re-index → DELETE → chunks → audio-state
            // → ledger sequence as the retention purge (one transaction
            // core for all four purge APIs — Stage08 C1), with the
            // identity predicate added: a row that stopped matching
            // mid-batch is neither de-indexed, deleted, nor ledgered.
            let eligibility = PurgeEligibility::Snapshot {
                deleted_at: &cand.deleted_at,
            };
            let (fragment, values) = eligibility.predicate(&id_str);
            let bound_path = audio_path.unwrap_or_default();
            if let Some(chunks) = purge_row_under_predicate(
                &tx,
                &fragment,
                values,
                true,
                &purged_at,
                has_graph_table,
            )? {
                total_chunks_deleted = total_chunks_deleted.saturating_add(chunks);
                captured.push(CapturedBinding {
                    id: cand.id,
                    evidence: captured_evidence(lifecycle, ct_sha, ct_len),
                    path: bound_path.clone(),
                    generation,
                });
                outcome.purged.push((cand.id, bound_path));
            } else {
                // Unreachable given the classification above ran in this
                // same transaction — defensive: never claim a purge on a
                // miss (the caller would delete artifacts for a live row).
                outcome.changed.push(cand.id);
            }
        }
        // M4: Count remaining soft-deleted rows still protected by
        // `encryption_pending != 0` inside this same transaction right after
        // the deletes (covers rows already encrypting at preview time as well
        // as rows that raced into encryption after preview).
        let remaining_protected: i64 = tx.query_row(
            "SELECT COUNT(*) FROM recordings
              WHERE deleted_at IS NOT NULL
                AND encryption_pending IS NOT NULL
                AND encryption_pending != 0",
            [],
            |r| r.get(0),
        )?;
        outcome.remaining_protected = remaining_protected.max(0) as u32;
        // ── Transactional outbox (durable recovery, owner round 3) ──────
        // Shared by ALL four purge APIs (Stage08 C1): record cleanup intent
        // for every purged row's CURRENT audio path IN THIS TRANSACTION,
        // BEFORE the commit.
        outcome.cleanup_enqueued = merge_cleanup_intent(&tx, &captured, proofs, alias_owned_paths)?;
        if !outcome.purged.is_empty() {
            optimize_fts_after_purge(&tx, total_chunks_deleted > 0)?;
        }
        tx.commit()?;
        if !outcome.purged.is_empty() {
            checkpoint_wal_truncate_best_effort(conn);
        }
        Ok(outcome)
    }

    /// Shared body of the purge entry points. See their docs; the flag
    /// selects whether purged ids are also written to the
    /// `purged_recordings` ledger.
    fn purge_soft_deleted_core(
        conn: &Connection,
        ids: &[Uuid],
        write_ledger: bool,
        cutoff: Option<&str>,
        proofs: &[crate::cleanup_intent::PreparedCleanupProof],
        alias_owned_paths: &std::collections::HashSet<String>,
    ) -> DbResult<SnapshotPurgeOutcome> {
        use rusqlite::OptionalExtension;
        // IMMEDIATE acquires the WAL write lock before the SELECT phase so
        // concurrent writers serialize cleanly instead of triggering
        // `SQLITE_BUSY_SNAPSHOT`. If any statement fails, Drop rolls back.
        let tx = crate::unchecked_transaction_immediate(conn)?;
        let purged_at = Utc::now().to_rfc3339();
        let has_graph_table = graph_provenance_table_exists(&tx)?;
        let mut outcome = SnapshotPurgeOutcome::default();
        let mut total_chunks_deleted: u32 = 0;
        // Captured bindings (path + generation + authorized finalized
        // evidence) for the outbox merge — generation/evidence are
        // captured BEFORE the destructive cascade deletes the
        // audio_artifact_state row (Stage10 C2: the intent must outlive
        // the row with its publication generation and, when FINALIZED,
        // its authorized ciphertext evidence).
        let mut captured: Vec<CapturedBinding> = Vec::new();
        let mut seen_ids = std::collections::HashSet::with_capacity(ids.len());
        for id in ids {
            if !seen_ids.insert(*id) {
                continue;
            }
            let id_str = id.to_string();
            let eligibility = PurgeEligibility::Trashed { cutoff };
            // Read the CURRENT audio binding, B generation, and FINALIZED
            // evidence under the SAME eligibility predicate used for the
            // deletion, BEFORE the row goes away (Stage08 C1/DB-02 +
            // Stage10 C2): the committed binding — never a stale listing's
            // path — is the cleanup authority. A row that fails the
            // predicate here (restored, re-deleted fresh, encrypting, too
            // young, visible) is simply not purged.
            let (fragment, values) = eligibility.predicate(&id_str);
            let current: Option<CurrentEligibleBinding> = {
                let mut current_stmt = tx.prepare_cached(&format!(
                    "SELECT r.audio_path, a.generation,
                            a.ciphertext_sha256, a.ciphertext_len, a.lifecycle
                     FROM recordings r
                     LEFT JOIN audio_artifact_state a ON a.recording_id = r.id
                     WHERE {fragment}"
                ))?;
                current_stmt
                    .query_row(rusqlite::params_from_iter(values.iter()), |row| {
                        Ok((
                            row.get(0)?,
                            row.get(1)?,
                            row.get(2)?,
                            row.get(3)?,
                            row.get(4)?,
                        ))
                    })
                    .optional()?
            };
            let Some((current_path, generation, ct_sha, ct_len, lifecycle)) = current else {
                continue;
            };
            // Guarded re-index with currently stored values, then the hard
            // DELETE de-indexes cleanly instead of corrupting FTS; chunks,
            // audio-state and (optionally) the ledger commit with the row.
            if let Some(chunks) = purge_row_under_predicate(
                &tx,
                &fragment,
                values,
                write_ledger,
                &purged_at,
                has_graph_table,
            )? {
                total_chunks_deleted = total_chunks_deleted.saturating_add(chunks);
                let bound_path = current_path.unwrap_or_default();
                captured.push(CapturedBinding {
                    id: *id,
                    evidence: captured_evidence(lifecycle, ct_sha, ct_len),
                    path: bound_path.clone(),
                    generation,
                });
                outcome.purged.push((*id, bound_path));
            }
        }
        let remaining_protected: i64 = tx.query_row(
            "SELECT COUNT(*) FROM recordings
              WHERE deleted_at IS NOT NULL
                AND encryption_pending IS NOT NULL
                AND encryption_pending != 0",
            [],
            |r| r.get(0),
        )?;
        outcome.remaining_protected = remaining_protected.max(0) as u32;
        // Transactional outbox, shared by all four purge APIs (Stage08
        // C1, typed Stage10 C2): durable immutable cleanup intent for
        // every purged row's CURRENT path+generation merges BEFORE the
        // commit; any queue read/parse/write failure rolls the whole
        // purge back and no artifact is ever touched.
        outcome.cleanup_enqueued = merge_cleanup_intent(&tx, &captured, proofs, alias_owned_paths)?;
        if !outcome.purged.is_empty() {
            optimize_fts_after_purge(&tx, total_chunks_deleted > 0)?;
        }
        tx.commit()?;
        if !outcome.purged.is_empty() {
            checkpoint_wal_truncate_best_effort(conn);
        }
        Ok(outcome)
    }

    /// Total number of recordings in the table.
    ///
    /// Useful for pagination UI without fetching full rows.
    pub fn count(conn: &Connection) -> DbResult<u32> {
        let n: i64 = conn.query_row(
            "SELECT COUNT(*) FROM recordings WHERE deleted_at IS NULL",
            [],
            |r| r.get(0),
        )?;
        Ok(n as u32)
    }

    /// Flip any recordings stuck in `Processing` state to `Failed` with the
    /// given reason.
    ///
    /// Recover any active recordings stuck in `Processing` from a prior
    /// session crash or hard quit.
    ///
    /// Runs inside an `IMMEDIATE` transaction so every updated row:
    /// - restores `Completed` when a non-empty transcript already exists
    ///   (crash mid-re-transcription) and marks `Failed` otherwise;
    /// - bumps `updated_at` so `changed_since` delta sync propagates the
    ///   recovery to paired peers;
    /// - upserts the `"processing_status"` LWW revision row in
    ///   `recording_field_revisions`.
    ///
    /// Returns the number of rows updated.
    pub fn fail_stuck_processing(conn: &Connection, reason: &str) -> DbResult<u32> {
        // Status is stored as serialized JSON tagged with `"status":"processing"`.
        // Match the tag as a stable substring — cheaper than deserialising every row.
        let now = Utc::now();
        let now_rfc3339 = now.to_rfc3339();
        let failed = ProcessingStatus::Failed {
            error: reason.to_string(),
            retry_count: 0,
        };
        let failed_json =
            serde_json::to_string(&failed).map_err(|e| DbError::Migration(e.to_string()))?;
        let completed = ProcessingStatus::Completed { completed_at: now };
        let completed_json =
            serde_json::to_string(&completed).map_err(|e| DbError::Migration(e.to_string()))?;

        let tx = crate::unchecked_transaction_immediate(conn)?;
        let stuck_rows: Vec<(String, Option<String>)> = {
            let mut stmt = tx.prepare(
                "SELECT id, transcript FROM recordings
                 WHERE processing_status LIKE '%\"status\":\"processing\"%'
                 AND deleted_at IS NULL",
            )?;
            let mapped = stmt.query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))
            })?;
            mapped.collect::<rusqlite::Result<Vec<_>>>()?
        };

        if stuck_rows.is_empty() {
            tx.commit()?;
            return Ok(0);
        }

        let mut updated = 0u32;
        for (id_str, transcript_opt) in stuck_rows {
            let has_transcript = transcript_opt
                .as_deref()
                .is_some_and(|t| !t.trim().is_empty());
            let next_status = if has_transcript {
                &completed_json
            } else {
                &failed_json
            };
            let affected = tx.execute(
                "UPDATE recordings
                 SET processing_status = ?1, updated_at = ?2
                 WHERE id = ?3
                   AND processing_status LIKE '%\"status\":\"processing\"%'
                   AND deleted_at IS NULL",
                rusqlite::params![next_status, &now_rfc3339, &id_str],
            )?;
            if affected == 1 {
                if let Ok(uuid) = Uuid::parse_str(&id_str) {
                    crate::content_sync::ContentSyncRepo::upsert_revision(
                        &tx,
                        &uuid,
                        "processing_status",
                        &now_rfc3339,
                        None,
                    )?;
                }
                updated += 1;
            }
        }
        tx.commit()?;
        Ok(updated)
    }

    /// Mark a recording's background encryption as complete (clears the
    /// `encryption_pending` flag set by `stop_recording`).
    ///
    /// Called from the `spawn_blocking` task that encrypts the WAV file, on
    /// both success and failure — the flag is "encryption attempt finished",
    /// not "encryption succeeded". On failure the recording is left as
    /// plaintext at rest, which the reader (`open_recording_wav`) handles
    /// transparently.
    pub fn set_encryption_done(conn: &Connection, id: &Uuid) -> DbResult<()> {
        // FTS guard: `soft_delete` de-indexes trashed rows from the
        // external-content `recordings_fts` table, but the UPDATE below
        // fires `recordings_fts_update` even though `encryption_pending`
        // isn't an indexed column — its 'delete' command would run against
        // absent index state and fail with SQLITE_CORRUPT.
        //
        // Inside ONE IMMEDIATE transaction:
        // 1. Temporarily re-index a trashed row ONLY if it is not already in
        //    `recordings_fts_docsize` (guards against double-insert / BM25
        //    averages drift).
        // 2. Run `UPDATE recordings SET encryption_pending = 0 WHERE id = ?1`.
        // 3. Immediately de-index the trashed row again so trashed PHI is
        //    NEVER left indexed in `recordings_fts`.
        let id_str = id.to_string();
        let tx = crate::unchecked_transaction_immediate(conn)?;
        tx.execute(
            "INSERT INTO recordings_fts(rowid, id, filename, transcript, soap_note, referral, letter, patient_name)
             SELECT rowid, id, filename, transcript, soap_note, referral, letter, patient_name
             FROM recordings
             WHERE id = ?1
               AND deleted_at IS NOT NULL
               AND NOT EXISTS (
                   SELECT 1 FROM recordings_fts_docsize d WHERE d.id = recordings.rowid
               )",
            [&id_str],
        )?;
        tx.execute(
            "UPDATE recordings SET encryption_pending = 0 WHERE id = ?1",
            [&id_str],
        )?;
        tx.execute(
            "INSERT INTO recordings_fts(recordings_fts, rowid, id, filename, transcript, soap_note, referral, letter, patient_name)
             SELECT 'delete', rowid, id, filename, transcript, soap_note, referral, letter, patient_name
             FROM recordings
             WHERE id = ?1
               AND deleted_at IS NOT NULL
               AND EXISTS (
                   SELECT 1 FROM recordings_fts_docsize d WHERE d.id = recordings.rowid
               )",
            [&id_str],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Return the `(id, audio_path)` of every recording still flagged
    /// `encryption_pending != 0`.
    ///
    /// Used by the startup sweep to encrypt WAVs left plaintext by a crash
    /// or hard-quit mid-encryption. Rows with a missing/unparseable id or
    /// path are dropped (they can't be encrypted by name).
    pub fn list_encryption_pending(conn: &Connection) -> DbResult<Vec<(Uuid, PathBuf)>> {
        let mut stmt = conn.prepare(
            "SELECT id, audio_path FROM recordings
             WHERE encryption_pending IS NOT NULL AND encryption_pending != 0",
        )?;
        let rows = stmt
            .query_map([], |row| {
                let id_str: String = row.get(0)?;
                let path: String = row.get(1)?;
                let id = Uuid::parse_str(&id_str).map_err(|e| {
                    tracing::error!(
                        error_kind = "uuid_parse",
                        "corrupt recording id in encryption_pending"
                    );
                    rusqlite::Error::FromSqlConversionFailure(
                        0,
                        rusqlite::types::Type::Text,
                        Box::new(e),
                    )
                })?;
                Ok((id, PathBuf::from(path)))
            })?
            .filter_map(|r| r.ok())
            .collect();
        Ok(rows)
    }

    /// Fetch multiple recordings by ID in a single query.
    ///
    /// Order is not guaranteed; sort the result on the caller side if needed.
    /// An empty `ids` slice returns an empty `Vec` without hitting the database.
    pub fn get_many(conn: &Connection, ids: &[uuid::Uuid]) -> DbResult<Vec<Recording>> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let placeholders = vec!["?"; ids.len()].join(",");
        let sql = format!(
            "SELECT id, filename, transcript, soap_note, referral, letter, peer_discussion, chat, \
                     patient_name, audio_path, duration_seconds, file_size_bytes, \
                     stt_provider, ai_provider, tags, processing_status, created_at, metadata, \
                     updated_at \
             FROM recordings WHERE id IN ({placeholders}) AND deleted_at IS NULL"
        );
        let id_strings: Vec<String> = ids.iter().map(|u| u.to_string()).collect();
        let params: Vec<&dyn rusqlite::ToSql> = id_strings
            .iter()
            .map(|s| s as &dyn rusqlite::ToSql)
            .collect();
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt
            .query_map(params.as_slice(), Self::row_to_recording)?
            .filter_map(|r| {
                r.map_err(|e| {
                    tracing::warn!(
                        error_kind = crate::sqlite_error_category(&e),
                        "dropping unreadable row"
                    )
                })
                .ok()
            })
            .collect();
        Ok(rows)
    }

    // -----------------------------------------------------------------------
    // Private helpers
    // -----------------------------------------------------------------------

    /// Convert a [`Self::query`] projection row into a `RecordingSummary`.
    /// Mirrors the `From<&Recording>` derivation: document columns arrive as
    /// `IS NOT NULL` existence flags (content never leaves the DB), metadata
    /// drives the sync badge and generation-speed fields, and JSON columns
    /// fall back to the same safe defaults as [`Self::row_to_recording`].
    fn row_to_summary(row: &Row) -> rusqlite::Result<RecordingSummary> {
        let id_str: String = row.get(0)?;
        let id = Uuid::parse_str(&id_str).map_err(|e| {
            tracing::error!(error_kind = "uuid_parse", "corrupt recording id in DB");
            rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, Box::new(e))
        })?;
        let filename: String = row.get(1)?;
        let patient_name: Option<String> = row.get(2)?;
        let duration_seconds: Option<f64> = row.get(3)?;
        let created_at_str: String = row.get(4)?;
        let created_at = crate::parse_db_timestamp(4, &created_at_str, "recordings.created_at")?;
        let tags_json: Option<String> = row.get(5)?;
        let tags: Vec<String> = tags_json
            .as_deref()
            .and_then(|s| serde_json::from_str(s).ok())
            .unwrap_or_default();
        let status_json: Option<String> = row.get(6)?;
        let status: ProcessingStatus = status_json
            .as_deref()
            .and_then(|s| serde_json::from_str(s).ok())
            .unwrap_or(ProcessingStatus::Pending);
        let metadata_str: Option<String> = row.get(7)?;
        let metadata: serde_json::Value = metadata_str
            .as_deref()
            .and_then(|s| serde_json::from_str(s).ok())
            .unwrap_or(serde_json::Value::Null);
        Ok(RecordingSummary {
            id,
            filename,
            patient_name,
            status,
            duration_seconds,
            created_at,
            tags,
            has_transcript: row.get(8)?,
            has_soap_note: row.get(9)?,
            has_referral: row.get(10)?,
            has_letter: row.get(11)?,
            has_peer_discussion: row.get(12)?,
            is_remote: metadata.get("synced_from").is_some(),
            tokens_per_second: latest_tokens_per_second(&metadata),
        })
    }

    /// Convert a SQLite row into a `Recording`.  JSON fields fall back to
    /// safe defaults on parse failure rather than propagating an error.
    pub fn row_to_recording(row: &Row) -> rusqlite::Result<Recording> {
        let id_str: String = row.get(0)?;
        let id = Uuid::parse_str(&id_str).map_err(|e| {
            tracing::error!(error_kind = "uuid_parse", "corrupt recording id in DB");
            rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, Box::new(e))
        })?;

        let filename: String = row.get(1)?;
        let transcript: Option<String> = row.get(2)?;
        let soap_note: Option<String> = row.get(3)?;
        let referral: Option<String> = row.get(4)?;
        let letter: Option<String> = row.get(5)?;
        let peer_discussion: Option<String> = row.get(6)?;
        let chat: Option<String> = row.get(7)?;
        let patient_name: Option<String> = row.get(8)?;
        let audio_path_str: Option<String> = row.get(9)?;
        let duration_seconds: Option<f64> = row.get(10)?;
        let file_size_bytes: Option<i64> = row.get(11)?;
        let stt_provider: Option<String> = row.get(12)?;
        let ai_provider: Option<String> = row.get(13)?;

        let tags_json: Option<String> = row.get(14)?;
        let tags: Vec<String> = tags_json
            .as_deref()
            .and_then(|s| serde_json::from_str(s).ok())
            .unwrap_or_default();

        let status_json: Option<String> = row.get(15)?;
        let status: ProcessingStatus = status_json
            .as_deref()
            .and_then(|s| serde_json::from_str(s).ok())
            .unwrap_or(ProcessingStatus::Pending);

        let created_at_str: String = row.get(16)?;
        let created_at: DateTime<Utc> =
            crate::parse_db_timestamp(16, &created_at_str, "recordings.created_at")?;

        let metadata_str: Option<String> = row.get(17)?;
        let metadata: serde_json::Value = metadata_str
            .as_deref()
            .and_then(|s| serde_json::from_str(s).ok())
            .unwrap_or(serde_json::Value::Null);

        // `updated_at` is read by column name (robust to position) and falls
        // back to `None` if the column is missing/NULL.
        let updated_at: Option<DateTime<Utc>> = row
            .get::<_, Option<String>>("updated_at")
            .ok()
            .flatten()
            .and_then(|s| DateTime::parse_from_rfc3339(&s).ok())
            .map(|dt| dt.with_timezone(&Utc));

        Ok(Recording {
            id,
            filename,
            transcript,
            soap_note,
            referral,
            letter,
            peer_discussion,
            chat,
            patient_name,
            audio_path: PathBuf::from(audio_path_str.unwrap_or_default()),
            duration_seconds,
            file_size_bytes: file_size_bytes.map(|n| n as u64),
            stt_provider,
            ai_provider,
            tags,
            status,
            created_at,
            metadata,
            updated_at,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::migrations::MigrationEngine;
    use rusqlite::Connection;

    fn migrated_conn() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("PRAGMA foreign_keys = ON;").unwrap();
        MigrationEngine::migrate(&conn).unwrap();
        conn
    }

    fn new_rec() -> Recording {
        Recording::new("test.wav", PathBuf::from("/audio/test.wav"))
    }

    /// MATCH-count by filename stem — duplicate FTS index entries for one
    /// row surface as COUNT > 1 (`id` is UNINDEXED, so it cannot probe).
    fn fts_match_count_by_stem(conn: &Connection, stem: &str) -> i64 {
        conn.query_row(
            "SELECT COUNT(*) FROM recordings_fts WHERE recordings_fts MATCH ?1",
            [format!("filename:{stem}")],
            |r| r.get(0),
        )
        .unwrap()
    }

    /// `set_encryption_done` on a trashed row must NOT leave it indexed in
    /// `recordings_fts`, and a subsequent `restore` (including on a legacy
    /// pre-indexed trashed row) must produce exactly one FTS entry.
    #[test]
    fn restore_after_set_encryption_done_does_not_double_index() {
        let conn = migrated_conn();
        let rec = new_rec();
        RecordingsRepo::insert(&conn, &rec).unwrap();
        RecordingsRepo::soft_delete(&conn, &rec.id).unwrap();
        // Encryption finishes after the trash: row must STAY de-indexed.
        RecordingsRepo::set_encryption_done(&conn, &rec.id).unwrap();
        assert!(
            !RecordingsRepo::fts_row_indexed(&conn, &rec.id.to_string()).unwrap(),
            "set_encryption_done must leave trashed rows de-indexed in FTS"
        );
        assert_eq!(fts_match_count_by_stem(&conn, "test"), 0);
        // Calling set_encryption_done a second time is idempotent and stays de-indexed.
        RecordingsRepo::set_encryption_done(&conn, &rec.id).unwrap();
        assert!(!RecordingsRepo::fts_row_indexed(&conn, &rec.id.to_string()).unwrap());

        RecordingsRepo::restore(&conn, &rec.id).unwrap();
        assert_eq!(fts_match_count_by_stem(&conn, "test"), 1);
        RecordingsRepo::soft_delete(&conn, &rec.id).unwrap();
        assert_eq!(
            fts_match_count_by_stem(&conn, "test"),
            0,
            "a later soft-delete must fully de-index the restored row"
        );
        assert!(!RecordingsRepo::fts_row_indexed(&conn, &rec.id.to_string()).unwrap());

        // Legacy compatibility: if a trashed row was ALREADY indexed (e.g. from
        // an older app version), restore's membership probe still avoids
        // double-indexing.
        conn.execute(
            "INSERT INTO recordings_fts(rowid, id, filename, transcript, soap_note, referral, letter, patient_name)
             SELECT rowid, id, filename, transcript, soap_note, referral, letter, patient_name
             FROM recordings WHERE id = ?1",
            [rec.id.to_string()],
        )
        .unwrap();
        assert!(RecordingsRepo::fts_row_indexed(&conn, &rec.id.to_string()).unwrap());
        RecordingsRepo::restore(&conn, &rec.id).unwrap();
        assert_eq!(fts_match_count_by_stem(&conn, "test"), 1);
        RecordingsRepo::soft_delete(&conn, &rec.id).unwrap();
        assert_eq!(fts_match_count_by_stem(&conn, "test"), 0);
        assert!(!RecordingsRepo::fts_row_indexed(&conn, &rec.id.to_string()).unwrap());
    }

    #[test]
    fn insert_and_retrieve() {
        let conn = migrated_conn();
        let rec = new_rec();
        RecordingsRepo::insert(&conn, &rec).unwrap();
        let fetched = RecordingsRepo::get_by_id(&conn, &rec.id).unwrap();
        assert_eq!(fetched.id, rec.id);
        assert_eq!(fetched.filename, rec.filename);
    }

    #[test]
    fn get_nonexistent_not_found() {
        let conn = migrated_conn();
        let id = Uuid::new_v4();
        let result = RecordingsRepo::get_by_id(&conn, &id);
        assert!(matches!(result, Err(DbError::NotFound(_))));
    }

    // Stage02 B1a: a whole-row update must never silently rebind a
    // managed audio binding. Path changes on rows with a PENDING or
    // FINALIZED audio_artifact_state are refused with a typed constraint
    // error; unchanged paths and unmanaged rows keep working.
    #[test]
    fn update_refuses_silent_rebind_of_managed_binding() {
        use crate::audio_artifacts::{
            AudioArtifactsRepo, AudioObligation, AudioPlacement, EvidenceCategory,
        };
        let conn = migrated_conn();

        // Managed row: insert + reserve + publish → PENDING binding.
        let mut rec = new_rec();
        rec.audio_path = std::path::PathBuf::from("/rec/managed.enc");
        RecordingsRepo::insert(&conn, &rec).unwrap();
        let reservation = AudioArtifactsRepo::reserve(
            &conn,
            &rec.id,
            AudioObligation::Required,
            AudioPlacement::RequiredHere,
            EvidenceCategory::Download,
            None,
        )
        .unwrap();
        AudioArtifactsRepo::publish_binding(
            &conn,
            &rec.id,
            &rec.audio_path,
            Some(42),
            &reservation.generation,
            EvidenceCategory::Download,
            None,
        )
        .unwrap();

        // Same path + edited transcript: allowed (metadata-only update).
        let mut edited = RecordingsRepo::get_by_id(&conn, &rec.id).unwrap();
        edited.transcript = Some("edited".to_string());
        RecordingsRepo::update(&conn, &edited).expect("unchanged path must update");

        // Stale in-memory copy pointing elsewhere: refused, typed.
        let mut stale = edited.clone();
        stale.audio_path = std::path::PathBuf::from("/rec/other-location.enc");
        let err = RecordingsRepo::update(&conn, &stale)
            .expect_err("silent rebind of a managed binding must be refused");
        assert!(
            matches!(err, DbError::Constraint(_)),
            "expected Constraint refusal, got: {err}"
        );
        // The binding's path is untouched.
        let after = RecordingsRepo::get_by_id(&conn, &rec.id).unwrap();
        assert_eq!(
            after.audio_path,
            std::path::PathBuf::from("/rec/managed.enc"),
            "refused update must not change audio_path"
        );

        // Unmanaged row (no audio_artifact_state): a path change via
        // whole-row update stays allowed (legacy/UNKNOWN rows are not
        // blocked — no filesystem guessing, only managed bindings).
        let mut legacy = new_rec();
        legacy.audio_path = std::path::PathBuf::from("/rec/legacy.wav");
        RecordingsRepo::insert(&conn, &legacy).unwrap();
        let mut moved = RecordingsRepo::get_by_id(&conn, &legacy.id).unwrap();
        moved.audio_path = std::path::PathBuf::from("/rec/legacy-moved.wav");
        RecordingsRepo::update(&conn, &moved).expect("unmanaged rows are not guarded");
    }

    // Regression (2026-09-04 SOAP pipeline review): producer paths must
    // fail fast on soft-deleted rows instead of spending the whole LLM call
    // and failing the persist afterwards.
    #[test]
    fn get_by_id_active_rejects_soft_deleted_with_distinct_message() {
        let conn = migrated_conn();
        let rec = new_rec();
        RecordingsRepo::insert(&conn, &rec).unwrap();
        RecordingsRepo::soft_delete(&conn, &rec.id).unwrap();

        // The plain lookup still sees the trashed row (restore flows).
        assert!(RecordingsRepo::get_by_id(&conn, &rec.id).is_ok());
        // The active-only lookup rejects it, saying why.
        let err = RecordingsRepo::get_by_id_active(&conn, &rec.id)
            .expect_err("soft-deleted row must be rejected");
        let msg = format!("{err}");
        assert!(matches!(err, DbError::NotFound(_)));
        assert!(
            msg.contains("deleted"),
            "expected 'is deleted' message: {msg}"
        );
    }

    #[test]
    fn get_by_id_active_returns_live_rows_and_names_missing_ones() {
        let conn = migrated_conn();
        let rec = new_rec();
        RecordingsRepo::insert(&conn, &rec).unwrap();
        let fetched = RecordingsRepo::get_by_id_active(&conn, &rec.id).unwrap();
        assert_eq!(fetched.id, rec.id);

        let err = RecordingsRepo::get_by_id_active(&conn, &Uuid::new_v4())
            .expect_err("missing row must be NotFound");
        let msg = format!("{err}");
        assert!(matches!(err, DbError::NotFound(_)));
        assert!(!msg.contains("deleted"), "missing is not deleted: {msg}");
    }

    // Regression (2026-09-02 bug review): audio-location writes must NOT
    // bump `updated_at`. The wire builder stamps every syncable field with
    // max(revision, row); an audio arrival bumping the row inflated those
    // stamps and let a later pull overwrite a concurrent field edit on
    // another machine with the older stored value — silent data loss.
    #[test]
    fn update_audio_location_preserves_updated_at_and_content() {
        let conn = migrated_conn();
        let mut rec = new_rec();
        rec.transcript = Some("v1".into());
        RecordingsRepo::insert(&conn, &rec).unwrap();
        RecordingsRepo::update(&conn, &rec).unwrap(); // stamps updated_at = now
        let before = RecordingsRepo::get_by_id(&conn, &rec.id)
            .unwrap()
            .updated_at
            .expect("row stamp set");

        std::thread::sleep(std::time::Duration::from_millis(10));
        RecordingsRepo::update_audio_location(
            &conn,
            &rec.id,
            std::path::Path::new("/audio/remote.enc"),
            Some(42),
        )
        .unwrap();

        let after = RecordingsRepo::get_by_id(&conn, &rec.id).unwrap();
        assert_eq!(after.updated_at, Some(before), "row stamp must not move");
        assert_eq!(after.audio_path, PathBuf::from("/audio/remote.enc"));
        assert_eq!(after.file_size_bytes, Some(42));
        assert_eq!(after.transcript.as_deref(), Some("v1"), "content untouched");
    }

    #[test]
    fn update_audio_location_missing_row_is_not_found() {
        let conn = migrated_conn();
        let result = RecordingsRepo::update_audio_location(
            &conn,
            &Uuid::new_v4(),
            std::path::Path::new("/x"),
            None,
        );
        assert!(matches!(result, Err(DbError::NotFound(_))));
    }

    // Regression (2026-09-02 bug review): transcription/SOAP hold a
    // minutes-stale snapshot; a whole-row update reverted concurrent
    // column edits. The producer persist must touch ONLY its columns.
    #[test]
    fn persist_producer_update_does_not_revert_concurrent_column_edits() {
        let conn = migrated_conn();
        let mut rec = new_rec();
        rec.transcript = Some("stale".into());
        rec.referral = Some("old referral".into());
        RecordingsRepo::insert(&conn, &rec).unwrap();

        // While the "producer" was running, the editor saved a new referral.
        let mut edited = RecordingsRepo::get_by_id(&conn, &rec.id).unwrap();
        edited.referral = Some("edited referral".into());
        RecordingsRepo::update(&conn, &edited).unwrap();

        // The producer finishes and persists only its own columns.
        RecordingsRepo::persist_producer_update(
            &conn,
            &rec.id,
            &ProducerPersist {
                transcript: Some("fresh transcript".into()),
                ..Default::default()
            },
        )
        .unwrap();

        let after = RecordingsRepo::get_by_id(&conn, &rec.id).unwrap();
        assert_eq!(after.transcript.as_deref(), Some("fresh transcript"));
        assert_eq!(
            after.referral.as_deref(),
            Some("edited referral"),
            "concurrent column edit must survive the producer persist"
        );
    }

    /// Field-revision coverage (2026-08-17 review item 8): a producer
    /// persist stamps a revision for exactly the columns it writes — the
    /// per-field LWW clock no longer depends on the row-stamp rider, and
    /// columns the persist did NOT touch keep their old revision.
    #[test]
    fn persist_producer_update_stamps_revisions_for_written_columns_only() {
        use crate::content_sync::ContentSyncRepo;

        let conn = migrated_conn();
        let rec = new_rec();
        RecordingsRepo::insert(&conn, &rec).unwrap();

        // A pre-existing revision on a field this persist won't touch.
        let old_stamp = "2020-01-01T00:00:00Z".to_string();
        ContentSyncRepo::upsert_revision(&conn, &rec.id, "referral", &old_stamp, None).unwrap();

        let before = chrono::Utc::now();
        std::thread::sleep(std::time::Duration::from_millis(20));
        RecordingsRepo::persist_producer_update(
            &conn,
            &rec.id,
            &ProducerPersist {
                transcript: Some("fresh transcript".into()),
                soap_note: Some("S: new note".into()),
                metadata_patch: vec![(
                    "icd_codes".to_string(),
                    serde_json::json!([{"code": "789.0"}]),
                )],
                ..Default::default()
            },
        )
        .unwrap();

        let revisions = ContentSyncRepo::revisions_for(&conn, &rec.id).unwrap();
        let stamp = |field: &str| {
            revisions
                .iter()
                .find(|r| r.field == field)
                .map(|r| r.updated_at.clone())
        };

        for field in ["transcript", "soap_note", "metadata"] {
            let ts = stamp(field).unwrap_or_else(|| panic!("{field} revision stamped"));
            assert!(
                crate::content_sync::cmp_lww_timestamps(&ts, &before.to_rfc3339())
                    != std::cmp::Ordering::Less,
                "{field} stamp must be fresh, got {ts}"
            );
        }
        // The untouched field keeps its old stamp — precision is the point.
        assert_eq!(stamp("referral").as_deref(), Some(old_stamp.as_str()));

        // A persist against a missing recording leaves no orphan revisions.
        let ghost = uuid::Uuid::new_v4();
        assert!(
            RecordingsRepo::persist_producer_update(
                &conn,
                &ghost,
                &ProducerPersist {
                    transcript: Some("x".into()),
                    ..Default::default()
                }
            )
            .is_err()
        );
        assert!(
            ContentSyncRepo::revisions_for(&conn, &ghost)
                .unwrap()
                .is_empty(),
            "no revision rows for a recording that never existed"
        );
    }

    #[test]
    fn persist_producer_update_writes_doc_columns_without_touching_siblings() {
        let conn = migrated_conn();
        let mut rec = new_rec();
        rec.soap_note = Some("S: stable SOAP".into());
        RecordingsRepo::insert(&conn, &rec).unwrap();

        // Each of the three document columns persists, and none disturbs
        // the SOAP column or the other doc columns (each writes only its own).
        let columns = [
            (
                "referral",
                ProducerPersist {
                    referral: Some("referral text".into()),
                    ..Default::default()
                },
            ),
            (
                "letter",
                ProducerPersist {
                    letter: Some("letter text".into()),
                    ..Default::default()
                },
            ),
            (
                "peer",
                ProducerPersist {
                    peer_discussion: Some("peer discussion text".into()),
                    ..Default::default()
                },
            ),
        ];
        for (_label, update) in &columns {
            RecordingsRepo::persist_producer_update(&conn, &rec.id, update).unwrap();
            let after = RecordingsRepo::get_by_id(&conn, &rec.id).unwrap();
            assert_eq!(after.soap_note.as_deref(), Some("S: stable SOAP"));
        }
        // After all three producers ran, each column carries its own text —
        // no whole-row revert, no sibling disturbance.
        let after = RecordingsRepo::get_by_id(&conn, &rec.id).unwrap();
        assert_eq!(after.soap_note.as_deref(), Some("S: stable SOAP"));
        assert_eq!(after.referral.as_deref(), Some("referral text"));
        assert_eq!(after.letter.as_deref(), Some("letter text"));
        assert_eq!(
            after.peer_discussion.as_deref(),
            Some("peer discussion text")
        );
    }

    #[test]
    fn persist_producer_update_merges_metadata_patch_into_current_row() {
        let conn = migrated_conn();
        let mut rec = new_rec();
        rec.metadata = serde_json::json!({
            "context": "visit notes",
            "generation_stats": { "referral": { "model": "m1" } }
        });
        RecordingsRepo::insert(&conn, &rec).unwrap();

        RecordingsRepo::persist_producer_update(
            &conn,
            &rec.id,
            &ProducerPersist {
                soap_note: Some("S: cough".into()),
                metadata_patch: vec![
                    ("icd_codes".into(), serde_json::json!([{"code": "786.2"}])),
                    (
                        "generation_stats".into(),
                        serde_json::json!({ "soap": { "model": "m2" } }),
                    ),
                ],
                ..Default::default()
            },
        )
        .unwrap();

        let after = RecordingsRepo::get_by_id(&conn, &rec.id).unwrap();
        assert_eq!(after.soap_note.as_deref(), Some("S: cough"));
        let meta = after.metadata;
        assert_eq!(meta["context"], "visit notes", "unrelated keys preserved");
        assert_eq!(meta["icd_codes"][0]["code"], "786.2");
        assert_eq!(
            meta["generation_stats"]["referral"]["model"], "m1",
            "sibling stats preserved (one-level merge)"
        );
        assert_eq!(meta["generation_stats"]["soap"]["model"], "m2");
    }

    /// `metadata_remove` (retranscription binding, 2026-09-13 contract):
    /// evidence keys must be removable in the SAME transaction as the patch
    /// — a successful re-transcription replaces the transcript and clears a
    /// stale fold verdict from an earlier segment-clear atomically.
    #[test]
    fn persist_producer_update_removes_metadata_keys_atomically_with_patch() {
        let conn = migrated_conn();
        let mut rec = new_rec();
        rec.metadata = serde_json::json!({
        "context": "visit notes",
        "diarization_fold_evidence": "fold_possible"
        });
        RecordingsRepo::insert(&conn, &rec).unwrap();

        RecordingsRepo::persist_producer_update(
            &conn,
            &rec.id,
            &ProducerPersist {
                transcript: Some("[Speaker 1] fresh".into()),
                metadata_patch: vec![("transcript_format_version".into(), serde_json::json!(2))],
                metadata_remove: vec!["diarization_fold_evidence".into()],
                ..Default::default()
            },
        )
        .unwrap();

        let after = RecordingsRepo::get_by_id(&conn, &rec.id).unwrap();
        assert_eq!(after.transcript.as_deref(), Some("[Speaker 1] fresh"));
        let meta = after.metadata;
        assert_eq!(meta["context"], "visit notes", "unrelated keys preserved");
        assert_eq!(meta["transcript_format_version"], 2, "patch applied");
        assert!(
            meta.get("diarization_fold_evidence").is_none(),
            "stale fold evidence must not outlive the transcript it described"
        );
    }

    /// Removal-only persist (no patch keys) still rewrites metadata, and
    /// removing an absent key is a no-op, not an error.
    #[test]
    fn persist_producer_update_removal_only_persists_and_absent_key_is_noop() {
        let conn = migrated_conn();
        let mut rec = new_rec();
        rec.metadata = serde_json::json!({ "context": "visit notes" });
        RecordingsRepo::insert(&conn, &rec).unwrap();

        RecordingsRepo::persist_producer_update(
            &conn,
            &rec.id,
            &ProducerPersist {
                metadata_remove: vec!["diarization_fold_evidence".into()],
                ..Default::default()
            },
        )
        .unwrap();

        let after = RecordingsRepo::get_by_id(&conn, &rec.id).unwrap();
        assert_eq!(
            after.metadata["context"], "visit notes",
            "removal leaves sibling keys intact"
        );
        assert!(after.metadata.get("diarization_fold_evidence").is_none());
    }

    #[test]
    fn persist_producer_update_bumps_updated_at() {
        let conn = migrated_conn();
        let rec = new_rec();
        RecordingsRepo::insert(&conn, &rec).unwrap();
        let before = RecordingsRepo::get_by_id(&conn, &rec.id)
            .unwrap()
            .updated_at
            .expect("stamp");

        std::thread::sleep(std::time::Duration::from_millis(10));
        RecordingsRepo::persist_producer_update(
            &conn,
            &rec.id,
            &ProducerPersist {
                transcript: Some("t".into()),
                ..Default::default()
            },
        )
        .unwrap();

        let after = RecordingsRepo::get_by_id(&conn, &rec.id).unwrap();
        assert!(
            after.updated_at.unwrap() > before,
            "content change bumps the row stamp"
        );
    }

    #[test]
    fn update_recording() {
        let conn = migrated_conn();
        let mut rec = new_rec();
        RecordingsRepo::insert(&conn, &rec).unwrap();
        rec.patient_name = Some("Dr. House".into());
        rec.transcript = Some("Hello world".into());
        RecordingsRepo::update(&conn, &rec).unwrap();
        let fetched = RecordingsRepo::get_by_id(&conn, &rec.id).unwrap();
        assert_eq!(fetched.patient_name.as_deref(), Some("Dr. House"));
        assert_eq!(fetched.transcript.as_deref(), Some("Hello world"));
    }

    #[test]
    fn delete_recording() {
        let conn = migrated_conn();
        let rec = new_rec();
        RecordingsRepo::insert(&conn, &rec).unwrap();
        RecordingsRepo::delete(&conn, &rec.id).unwrap();
        assert!(matches!(
            RecordingsRepo::get_by_id(&conn, &rec.id),
            Err(DbError::NotFound(_))
        ));
    }

    #[test]
    fn list_with_pagination() {
        let conn = migrated_conn();
        for _ in 0..5 {
            RecordingsRepo::insert(&conn, &new_rec()).unwrap();
        }
        let page1 = RecordingsRepo::list_all(&conn, 3, 0).unwrap();
        let page2 = RecordingsRepo::list_all(&conn, 3, 3).unwrap();
        assert_eq!(page1.len(), 3);
        assert_eq!(page2.len(), 2);
    }

    #[test]
    fn count() {
        let conn = migrated_conn();
        assert_eq!(RecordingsRepo::count(&conn).unwrap(), 0);
        RecordingsRepo::insert(&conn, &new_rec()).unwrap();
        RecordingsRepo::insert(&conn, &new_rec()).unwrap();
        assert_eq!(RecordingsRepo::count(&conn).unwrap(), 2);
    }

    /// Move-all-to-Trash (D1): every visible row tombstoned in ONE
    /// transaction, FTS de-indexed per row, ids returned for the bulk
    /// tombstone push + exact-set Undo. Pre-existing tombstones are neither
    /// re-stamped nor included in the returned set.
    #[test]
    fn soft_delete_all_tombstones_every_row_and_deindexes_fts() {
        let conn = migrated_conn();
        let r1 = new_rec();
        let mut r2 = new_rec();
        r2.filename = "second.wav".into();
        let mut r3 = new_rec();
        r3.filename = "third.wav".into();
        RecordingsRepo::insert(&conn, &r1).unwrap();
        RecordingsRepo::insert(&conn, &r2).unwrap();
        RecordingsRepo::insert(&conn, &r3).unwrap();
        // A row already in trash before the move — must stay out of the set.
        RecordingsRepo::soft_delete(&conn, &r3.id).unwrap();
        let pre_delete_stamp: Option<String> = conn
            .query_row(
                "SELECT updated_at FROM recordings WHERE id = ?1",
                [r3.id.to_string()],
                |row| row.get(0),
            )
            .unwrap();

        let trashed = RecordingsRepo::soft_delete_all(&conn).unwrap();

        assert_eq!(trashed.len(), 2, "only the two visible rows move");
        assert!(trashed.contains(&r1.id));
        assert!(trashed.contains(&r2.id));
        assert!(
            !trashed.contains(&r3.id),
            "already-trashed row not re-stamped"
        );
        assert_eq!(RecordingsRepo::count(&conn).unwrap(), 0);
        for rec in [&r1, &r2, &r3] {
            assert!(
                !RecordingsRepo::fts_row_indexed(&conn, &rec.id.to_string()).unwrap(),
                "every trashed row must be de-indexed"
            );
        }
        assert_eq!(fts_match_count_by_stem(&conn, "test"), 0);
        assert_eq!(fts_match_count_by_stem(&conn, "second"), 0);
        assert_eq!(fts_match_count_by_stem(&conn, "third"), 0);
        // The pre-existing tombstone's stamp is untouched.
        let stamp_now: Option<String> = conn
            .query_row(
                "SELECT updated_at FROM recordings WHERE id = ?1",
                [r3.id.to_string()],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(stamp_now, pre_delete_stamp);

        // Round-trip: restoring a moved row works and re-indexes exactly once.
        RecordingsRepo::restore(&conn, &r1.id).unwrap();
        assert_eq!(fts_match_count_by_stem(&conn, "test"), 1);
        assert!(RecordingsRepo::get_by_id_active(&conn, &r1.id).is_ok());
    }

    /// Move-all-to-Trash must NEVER touch the content-sync cursors: with
    /// tombstones as the propagation mechanism, a cursor reset would
    /// resurrect everything from a partner on the next pull.
    #[test]
    fn soft_delete_all_preserves_sync_cursors() {
        use crate::content_sync::ContentSyncRepo;

        let conn = migrated_conn();
        RecordingsRepo::insert(&conn, &new_rec()).unwrap();
        ContentSyncRepo::set_cursor(&conn, Some("2026-01-01T00:00:00Z")).unwrap();
        ContentSyncRepo::set_push_cursor(&conn, "2026-01-02T00:00:00Z").unwrap();

        RecordingsRepo::soft_delete_all(&conn).unwrap();

        let cursor = ContentSyncRepo::get_cursor(&conn).unwrap();
        assert_eq!(
            cursor.cursor.as_deref(),
            Some("2026-01-01T00:00:00Z"),
            "pull cursor survives the move"
        );
        // Read the raw sync_state rows (get_push_cursor would first run its
        // one-time v3 reset on this fresh DB — unrelated to the property
        // under test, which is that soft_delete_all never writes here).
        let push: Option<String> = conn
            .query_row(
                "SELECT value FROM sync_state WHERE key = 'content_sync_push_cursor'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            push.as_deref(),
            Some("2026-01-02T00:00:00Z"),
            "push cursor survives the move"
        );
    }

    #[test]
    fn soft_delete_all_on_empty_library_is_noop() {
        let conn = migrated_conn();
        assert!(RecordingsRepo::soft_delete_all(&conn).unwrap().is_empty());
    }

    /// Batch Undo / bulk restore (D3): restores exactly the requested
    /// TRASHED ids in one transaction; ids that aren't currently trashed
    /// (active, already-restored, purged, missing) are skipped, not errors.
    /// Exemption stamped, FTS re-indexed exactly once per restored row.
    #[test]
    fn restore_many_restores_exactly_trashed_ids_and_stamps_exemption() {
        let conn = migrated_conn();
        let mut t1 = new_rec();
        t1.filename = "undoa.wav".into();
        let mut t2 = new_rec();
        t2.filename = "undob.wav".into();
        let mut live = new_rec();
        live.filename = "stilllive.wav".into();
        RecordingsRepo::insert(&conn, &t1).unwrap();
        RecordingsRepo::insert(&conn, &t2).unwrap();
        RecordingsRepo::insert(&conn, &live).unwrap();
        RecordingsRepo::soft_delete(&conn, &t1.id).unwrap();
        RecordingsRepo::soft_delete(&conn, &t2.id).unwrap();
        let ghost = Uuid::new_v4();

        let restored =
            RecordingsRepo::restore_many(&conn, &[t1.id, t2.id, live.id, ghost]).unwrap();

        assert_eq!(restored, vec![t1.id, t2.id], "only the trashed ids return");
        for rec in [&t1, &t2] {
            let row = RecordingsRepo::get_by_id(&conn, &rec.id).unwrap();
            assert_eq!(
                row.metadata["retention_exempt"], true,
                "exemption stamped on every restored row"
            );
            assert!(RecordingsRepo::fts_row_indexed(&conn, &rec.id.to_string()).unwrap());
        }
        assert_eq!(fts_match_count_by_stem(&conn, "undoa"), 1);
        assert_eq!(fts_match_count_by_stem(&conn, "undob"), 1);
        // The live row was never trashed — unchanged and still active.
        let live_row = RecordingsRepo::get_by_id(&conn, &live.id).unwrap();
        assert!(live_row.metadata.get("retention_exempt").is_none());
        // Re-running the batch is idempotent-ish: everything is now active,
        // so nothing is restored a second time.
        assert!(
            RecordingsRepo::restore_many(&conn, &[t1.id, t2.id])
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn restore_many_empty_input_is_noop() {
        let conn = migrated_conn();
        assert!(RecordingsRepo::restore_many(&conn, &[]).unwrap().is_empty());
    }

    /// Seed a row that is already trashed with an EXACT `deleted_at`
    /// (day-scoped restore fixtures). Raw UPDATE on a still-visible row —
    /// the same statement shape the sweeper test uses; updating
    /// `deleted_at` again AFTER soft_delete would fire the FTS trigger
    /// against a de-indexed row (SQLITE_CORRUPT).
    fn seed_trashed_at(conn: &Connection, filename: &str, deleted_at: &str) -> Recording {
        let mut rec = new_rec();
        rec.filename = filename.into();
        RecordingsRepo::insert(conn, &rec).expect("insert fixture");
        conn.execute(
            "UPDATE recordings SET deleted_at = ?1, updated_at = ?1 WHERE id = ?2",
            rusqlite::params![deleted_at, rec.id.to_string()],
        )
        .expect("seed deleted_at");
        rec
    }

    #[test]
    fn list_trashed_pages_newest_deletion_first_with_authoritative_total() {
        let conn = migrated_conn();
        let oldest = seed_trashed_at(&conn, "old-trash.wav", "2026-10-01T09:00:00+00:00");
        let newest = seed_trashed_at(&conn, "new-trash.wav", "2026-10-03T09:00:00+00:00");
        let middle = seed_trashed_at(&conn, "mid-trash.wav", "2026-10-02T09:00:00+00:00");
        // An active row must never appear.
        let live = new_rec();
        RecordingsRepo::insert(&conn, &live).unwrap();

        let (page1, total) = RecordingsRepo::list_trashed(&conn, 2, 0).unwrap();
        assert_eq!(total, 3, "total is the authoritative trashed count");
        assert_eq!(page1.len(), 2);
        assert_eq!(page1[0].id, newest.id, "newest deletion first");
        assert_eq!(page1[1].id, middle.id);

        let (page2, total) = RecordingsRepo::list_trashed(&conn, 2, 2).unwrap();
        assert_eq!(total, 3);
        assert_eq!(page2.len(), 1);
        assert_eq!(page2[0].id, oldest.id);
        assert!(page1.iter().all(|s| s.id != live.id));

        // Summary carries the structural fields the row display needs.
        let s = &page1[0];
        assert_eq!(s.filename, "new-trash.wav");
        assert!(s.deleted_at.to_rfc3339().starts_with("2026-10-03T09:00:00"));
    }

    #[test]
    fn restore_all_revives_every_trashed_row_with_exemption() {
        let conn = migrated_conn();
        let a = seed_trashed_at(&conn, "all-a.wav", "2026-10-01T09:00:00+00:00");
        let b = seed_trashed_at(&conn, "all-b.wav", "2026-10-05T09:00:00+00:00");
        let live = new_rec();
        RecordingsRepo::insert(&conn, &live).unwrap();

        let restored = RecordingsRepo::restore_all(&conn).unwrap();

        assert_eq!(restored.len(), 2);
        for rec in [&a, &b] {
            let row = RecordingsRepo::get_by_id_active(&conn, &rec.id).unwrap();
            assert_eq!(row.metadata["retention_exempt"], true);
        }
        assert!(RecordingsRepo::restore_all(&conn).unwrap().is_empty());
    }

    /// D6 acceptance: a recording deleted on day B is NOT restored when
    /// restoring day A; boundaries are exact (start inclusive, end
    /// exclusive — half-open interval, matching the sweep convention).
    #[test]
    fn restore_deleted_between_is_day_exact_and_count_agrees() {
        let conn = migrated_conn();
        // Day A = 2026-10-01 (UTC window [00:00, next 00:00)).
        let at_start = seed_trashed_at(&conn, "at-start.wav", "2026-10-01T00:00:00+00:00");
        let mid_day = seed_trashed_at(&conn, "mid-day.wav", "2026-10-01T12:30:00+00:00");
        let at_end = seed_trashed_at(&conn, "at-end.wav", "2026-10-02T00:00:00+00:00");
        let day_b = seed_trashed_at(&conn, "day-b.wav", "2026-10-02T12:30:00+00:00");
        let live = new_rec();
        RecordingsRepo::insert(&conn, &live).unwrap();

        let (start, end) = ("2026-10-01T00:00:00+00:00", "2026-10-02T00:00:00+00:00");

        // Preview count and restore reference the same candidate set.
        assert_eq!(
            RecordingsRepo::count_deleted_between(&conn, start, end).unwrap(),
            2
        );

        let restored = RecordingsRepo::restore_deleted_between(&conn, start, end).unwrap();

        let restored_ids: std::collections::HashSet<Uuid> = restored.into_iter().collect();
        assert!(
            restored_ids.contains(&at_start.id),
            "start boundary inclusive"
        );
        assert!(restored_ids.contains(&mid_day.id));
        assert!(
            !restored_ids.contains(&at_end.id),
            "end boundary exclusive (half-open)"
        );
        assert!(!restored_ids.contains(&day_b.id), "day-B row untouched");
        for rec in [&at_start, &mid_day] {
            let row = RecordingsRepo::get_by_id_active(&conn, &rec.id).unwrap();
            assert_eq!(row.metadata["retention_exempt"], true);
        }
        // Day-B row stays trashed; the live row stays live.
        assert!(
            RecordingsRepo::get_by_id_active(&conn, &day_b.id).is_err(),
            "day-B row still trashed"
        );
        assert!(RecordingsRepo::get_by_id_active(&conn, &live.id).is_ok());

        // After the restore the preview count for the same window is 0.
        assert_eq!(
            RecordingsRepo::count_deleted_between(&conn, start, end).unwrap(),
            0
        );
    }

    #[test]
    fn deleted_between_empty_window_counts_zero() {
        let conn = migrated_conn();
        seed_trashed_at(&conn, "far-away.wav", "2026-01-01T00:00:00+00:00");
        assert_eq!(
            RecordingsRepo::count_deleted_between(
                &conn,
                "2026-10-01T00:00:00+00:00",
                "2026-10-02T00:00:00+00:00"
            )
            .unwrap(),
            0
        );
        assert!(
            RecordingsRepo::restore_deleted_between(
                &conn,
                "2026-10-01T00:00:00+00:00",
                "2026-10-02T00:00:00+00:00"
            )
            .unwrap()
            .is_empty()
        );
    }

    /// Seed an ACTIVE row with an EXACT `created_at`
    /// (move-by-date-range fixtures). Raw UPDATE on a fresh inserted row —
    /// same statement shape as `seed_trashed_at`; the FTS update trigger
    /// re-indexes with unchanged content columns, so the index stays
    /// consistent.
    fn seed_created_at(conn: &Connection, filename: &str, created_at: &str) -> Recording {
        let mut rec = new_rec();
        rec.filename = filename.into();
        RecordingsRepo::insert(conn, &rec).expect("insert fixture");
        conn.execute(
            "UPDATE recordings SET created_at = ?1 WHERE id = ?2",
            rusqlite::params![created_at, rec.id.to_string()],
        )
        .expect("seed created_at");
        rec
    }

    /// Move-by-date-range: exactly the ACTIVE rows created inside the
    /// half-open `[start, end)` window are tombstoned in ONE transaction,
    /// FTS de-indexed per row, ids returned for the bulk tombstone push +
    /// exact-set Undo. Rows outside the window, an already-trashed row
    /// created INSIDE the window, and the content-sync cursors are all
    /// untouched — mirroring soft_delete_all's contract, windowed.
    #[test]
    fn soft_delete_created_between_trashes_exactly_in_window_rows_and_deindexes_fts() {
        use crate::content_sync::ContentSyncRepo;

        let conn = migrated_conn();
        // Window = [2026-10-01T00:00Z, 2026-10-03T00:00Z).
        let at_start = seed_created_at(&conn, "startboundary.wav", "2026-10-01T00:00:00+00:00");
        let mid = seed_created_at(&conn, "midwindow.wav", "2026-10-02T12:30:00+00:00");
        let at_end = seed_created_at(&conn, "endboundary.wav", "2026-10-03T00:00:00+00:00");
        let before = seed_created_at(&conn, "beforewindow.wav", "2026-09-30T23:59:59+00:00");
        // Created inside the window but ALREADY in Trash — must stay out of
        // the set and keep its original stamp.
        let already = seed_created_at(&conn, "alreadytrashed.wav", "2026-10-01T09:00:00+00:00");
        RecordingsRepo::soft_delete(&conn, &already.id).unwrap();
        let pre_stamp: Option<String> = conn
            .query_row(
                "SELECT updated_at FROM recordings WHERE id = ?1",
                [already.id.to_string()],
                |row| row.get(0),
            )
            .unwrap();

        // Cursors must survive the move (tombstones are the propagation
        // path — a reset would resurrect everything from a partner).
        ContentSyncRepo::set_cursor(&conn, Some("2026-01-01T00:00:00Z")).unwrap();
        ContentSyncRepo::set_push_cursor(&conn, "2026-01-02T00:00:00Z").unwrap();

        let (start, end) = ("2026-10-01T00:00:00+00:00", "2026-10-03T00:00:00+00:00");

        // Preview count and the move reference the same candidate set.
        assert_eq!(
            RecordingsRepo::count_active_created_between(&conn, start, end).unwrap(),
            2
        );

        let trashed = RecordingsRepo::soft_delete_created_between(&conn, start, end).unwrap();

        let ids: std::collections::HashSet<Uuid> = trashed.into_iter().collect();
        assert_eq!(ids.len(), 2, "only the two in-window active rows move");
        assert!(ids.contains(&at_start.id), "start boundary inclusive");
        assert!(ids.contains(&mid.id));
        assert!(
            !ids.contains(&at_end.id),
            "end boundary exclusive (half-open)"
        );
        assert!(!ids.contains(&before.id), "outside-window row untouched");
        assert!(
            !ids.contains(&already.id),
            "already-trashed row not re-stamped"
        );

        // FTS de-indexed for EXACTLY the in-window rows; outsiders stay
        // indexed; the pre-existing tombstone stays de-indexed.
        for rec in [&at_start, &mid] {
            assert!(
                !RecordingsRepo::fts_row_indexed(&conn, &rec.id.to_string()).unwrap(),
                "every moved row must be de-indexed"
            );
        }
        for rec in [&at_end, &before] {
            assert!(
                RecordingsRepo::fts_row_indexed(&conn, &rec.id.to_string()).unwrap(),
                "outside-window row keeps its index entry"
            );
        }
        assert_eq!(fts_match_count_by_stem(&conn, "startboundary"), 0);
        assert_eq!(fts_match_count_by_stem(&conn, "midwindow"), 0);
        assert_eq!(fts_match_count_by_stem(&conn, "endboundary"), 1);
        assert_eq!(fts_match_count_by_stem(&conn, "beforewindow"), 1);
        assert_eq!(fts_match_count_by_stem(&conn, "alreadytrashed"), 0);

        // The pre-existing tombstone's stamp is untouched.
        let stamp_now: Option<String> = conn
            .query_row(
                "SELECT updated_at FROM recordings WHERE id = ?1",
                [already.id.to_string()],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(stamp_now, pre_stamp);

        // After the move the preview count for the same window is 0.
        assert_eq!(
            RecordingsRepo::count_active_created_between(&conn, start, end).unwrap(),
            0
        );

        // Round-trip: undo-style restore of a moved row works.
        RecordingsRepo::restore(&conn, &at_start.id).unwrap();
        assert!(RecordingsRepo::get_by_id_active(&conn, &at_start.id).is_ok());
        assert_eq!(fts_match_count_by_stem(&conn, "startboundary"), 1);

        // The sync cursors survive the whole sequence.
        assert_eq!(
            ContentSyncRepo::get_cursor(&conn)
                .unwrap()
                .cursor
                .as_deref(),
            Some("2026-01-01T00:00:00Z"),
            "pull cursor survives the move"
        );
        let push: Option<String> = conn
            .query_row(
                "SELECT value FROM sync_state WHERE key = 'content_sync_push_cursor'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            push.as_deref(),
            Some("2026-01-02T00:00:00Z"),
            "push cursor survives the move"
        );
    }

    #[test]
    fn soft_delete_created_between_empty_window_is_noop() {
        let conn = migrated_conn();
        seed_created_at(&conn, "far-away.wav", "2026-01-01T00:00:00+00:00");
        assert!(
            RecordingsRepo::soft_delete_created_between(
                &conn,
                "2026-10-01T00:00:00+00:00",
                "2026-10-02T00:00:00+00:00"
            )
            .unwrap()
            .is_empty()
        );
        assert_eq!(
            RecordingsRepo::count_active_created_between(
                &conn,
                "2026-10-01T00:00:00+00:00",
                "2026-10-02T00:00:00+00:00"
            )
            .unwrap(),
            0
        );
    }

    #[test]
    fn tags_round_trip() {
        let conn = migrated_conn();
        let mut rec = new_rec();
        rec.tags = vec!["urgent".into(), "follow-up".into()];
        RecordingsRepo::insert(&conn, &rec).unwrap();
        let fetched = RecordingsRepo::get_by_id(&conn, &rec.id).unwrap();
        assert_eq!(fetched.tags, vec!["urgent", "follow-up"]);
    }

    #[test]
    fn get_many_returns_matching_recordings() {
        let conn = migrated_conn();
        let r1 = {
            let r = Recording::new("first.wav", PathBuf::from("/audio/first.wav"));
            RecordingsRepo::insert(&conn, &r).unwrap();
            r
        };
        let r2 = {
            let r = Recording::new("second.wav", PathBuf::from("/audio/second.wav"));
            RecordingsRepo::insert(&conn, &r).unwrap();
            r
        };
        let _r3 = {
            let r = Recording::new("third.wav", PathBuf::from("/audio/third.wav"));
            RecordingsRepo::insert(&conn, &r).unwrap();
            r
        };

        let results = RecordingsRepo::get_many(&conn, &[r1.id, r2.id]).unwrap();
        assert_eq!(results.len(), 2);
        let ids: std::collections::HashSet<_> = results.iter().map(|r| r.id).collect();
        assert!(ids.contains(&r1.id));
        assert!(ids.contains(&r2.id));
    }

    #[test]
    fn get_many_empty_ids_returns_empty() {
        let conn = migrated_conn();
        let _r1 = {
            let r = Recording::new("first.wav", PathBuf::from("/audio/first.wav"));
            RecordingsRepo::insert(&conn, &r).unwrap();
            r
        };
        let results = RecordingsRepo::get_many(&conn, &[]).unwrap();
        assert!(results.is_empty());
    }

    #[test]
    fn fail_stuck_processing_flips_matching_rows() {
        let conn = migrated_conn();

        // One Processing, one Pending, one already Completed.
        let mut stuck = new_rec();
        stuck.status = ProcessingStatus::Processing {
            started_at: Utc::now(),
        };
        let pending = new_rec();
        let mut done = new_rec();
        done.status = ProcessingStatus::Completed {
            completed_at: Utc::now(),
        };

        RecordingsRepo::insert(&conn, &stuck).unwrap();
        RecordingsRepo::insert(&conn, &pending).unwrap();
        RecordingsRepo::insert(&conn, &done).unwrap();

        let n = RecordingsRepo::fail_stuck_processing(&conn, "app restarted").unwrap();
        assert_eq!(n, 1);

        let after = RecordingsRepo::get_by_id(&conn, &stuck.id).unwrap();
        assert!(matches!(after.status, ProcessingStatus::Failed { .. }));

        // Others untouched.
        let p = RecordingsRepo::get_by_id(&conn, &pending.id).unwrap();
        assert!(matches!(p.status, ProcessingStatus::Pending));
        let c = RecordingsRepo::get_by_id(&conn, &done.id).unwrap();
        assert!(matches!(c.status, ProcessingStatus::Completed { .. }));
    }

    // ── Diarization outcome persistence (Slice 2c) ─────────────────────────
    //
    // These exercise the REAL persistence path (`persist_producer_update`
    // against migrated in-memory SQLite), not enum-to-string mapping. The
    // producer side (inner.rs) writes `diarization_outcome` and
    // `diarization_reason` as metadata keys in the SAME persist call as the
    // transcript; the failure path (`mark_recording_failed_db_only`) persists
    // ONLY `processing_status` with an empty metadata patch, so a failed
    // attempt can never overwrite the outcome describing the saved text.
    //
    // Contract values: off | skipped | failed | completed |
    // completed-with-unassigned. The backend never writes "unknown" — that is
    // a frontend-only sentinel for legacy rows with absent metadata.

    /// (a) Transcript and diarization_outcome land together in ONE atomic
    /// persist: a single `persist_producer_update` carrying both the
    /// transcript column and the metadata keys.
    #[test]
    fn transcript_and_diarization_outcome_persist_atomically_together() {
        let conn = migrated_conn();
        let rec = new_rec();
        RecordingsRepo::insert(&conn, &rec).unwrap();

        // One persist call, exactly as inner.rs issues it: transcript +
        // segments + outcome + reason in the same ProducerPersist.
        RecordingsRepo::persist_producer_update(
            &conn,
            &rec.id,
            &ProducerPersist {
                transcript: Some("synthetic transcript alpha".into()),
                stt_provider: Some("synthetic-provider".into()),
                processing_status: Some(
                    serde_json::to_string(&ProcessingStatus::Completed {
                        completed_at: Utc::now(),
                    })
                    .unwrap(),
                ),
                metadata_patch: vec![
                    (
                        "transcript_segments".into(),
                        serde_json::json!([
                            {"speaker": "Speaker 1", "text": "synthetic alpha", "start": 0.0, "end": 1.0}
                        ]),
                    ),
                    ("diarization_outcome".into(), serde_json::json!("completed")),
                    ("diarization_reason".into(), serde_json::Value::Null),
                ],
                ..Default::default()
            },
        )
        .unwrap();

        let after = RecordingsRepo::get_by_id(&conn, &rec.id).unwrap();
        assert_eq!(
            after.transcript.as_deref(),
            Some("synthetic transcript alpha")
        );
        assert_eq!(
            after.metadata["diarization_outcome"], "completed",
            "outcome must land in the same write as the transcript"
        );
        assert!(
            after.metadata["diarization_reason"].is_null(),
            "no reason for a self-explanatory outcome"
        );
        assert!(after.metadata["transcript_segments"].is_array());
    }

    /// (b) Retranscription REPLACES the prior outcome alongside the new
    /// transcript — the old value must not coexist. Includes the reason-key
    /// replacement: a skipped run's reason must not outlive the retranscript.
    #[test]
    fn retranscription_replaces_prior_diarization_outcome_and_reason() {
        let conn = migrated_conn();
        let rec = new_rec();
        RecordingsRepo::insert(&conn, &rec).unwrap();

        // First run: diarization requested but models absent → skipped.
        RecordingsRepo::persist_producer_update(
            &conn,
            &rec.id,
            &ProducerPersist {
                transcript: Some("synthetic transcript beta".into()),
                metadata_patch: vec![
                    ("diarization_outcome".into(), serde_json::json!("skipped")),
                    (
                        "diarization_reason".into(),
                        serde_json::json!("models_unavailable"),
                    ),
                ],
                ..Default::default()
            },
        )
        .unwrap();

        let first = RecordingsRepo::get_by_id(&conn, &rec.id).unwrap();
        assert_eq!(first.metadata["diarization_outcome"], "skipped");

        // Retranscription (models now installed, diarization on): completed.
        // The producer always writes diarization_reason — null here — so the
        // stale models_unavailable cannot survive next to "completed".
        RecordingsRepo::persist_producer_update(
            &conn,
            &rec.id,
            &ProducerPersist {
                transcript: Some("synthetic transcript beta v2".into()),
                metadata_patch: vec![
                    ("diarization_outcome".into(), serde_json::json!("completed")),
                    ("diarization_reason".into(), serde_json::Value::Null),
                ],
                ..Default::default()
            },
        )
        .unwrap();

        let second = RecordingsRepo::get_by_id(&conn, &rec.id).unwrap();
        assert_eq!(
            second.transcript.as_deref(),
            Some("synthetic transcript beta v2"),
            "new transcript replaced the old"
        );
        assert_eq!(
            second.metadata["diarization_outcome"], "completed",
            "outcome replaced — 'skipped' must not coexist with 'completed'"
        );
        assert!(
            second.metadata["diarization_reason"].is_null(),
            "stale reason must not survive the retranscription that resolved it"
        );
    }

    /// (c) A FAILED retranscription that retains the previous transcript does
    /// NOT overwrite that saved transcript's outcome with the failed
    /// attempt's status. Attempt-level errors stay separate from metadata
    /// describing saved text: the failure path persists processing_status
    /// ONLY, with an empty metadata patch.
    #[test]
    fn failed_retranscription_does_not_overwrite_saved_transcript_outcome() {
        let conn = migrated_conn();
        let rec = new_rec();
        RecordingsRepo::insert(&conn, &rec).unwrap();

        // Successful first run.
        RecordingsRepo::persist_producer_update(
            &conn,
            &rec.id,
            &ProducerPersist {
                transcript: Some("synthetic transcript gamma".into()),
                metadata_patch: vec![
                    ("diarization_outcome".into(), serde_json::json!("completed")),
                    ("diarization_reason".into(), serde_json::Value::Null),
                ],
                ..Default::default()
            },
        )
        .unwrap();

        // Failed retranscription: mirrors mark_recording_failed_db_only —
        // processing_status set, metadata_patch EMPTY. The synthetic error
        // text lives in the status column, never in metadata.
        let failed_status = serde_json::to_string(&ProcessingStatus::Failed {
            error: "synthetic failure".into(),
            retry_count: 0,
        })
        .unwrap();
        RecordingsRepo::persist_producer_update(
            &conn,
            &rec.id,
            &ProducerPersist {
                processing_status: Some(failed_status),
                ..Default::default()
            },
        )
        .unwrap();

        let after = RecordingsRepo::get_by_id(&conn, &rec.id).unwrap();
        assert_eq!(
            after.transcript.as_deref(),
            Some("synthetic transcript gamma"),
            "failed attempt must not erase the saved transcript"
        );
        assert_eq!(
            after.metadata["diarization_outcome"], "completed",
            "failed attempt must not overwrite the saved transcript's outcome"
        );
        assert!(
            !after.metadata.to_string().contains("synthetic failure"),
            "attempt error text must stay out of metadata"
        );
    }

    /// All five backend-writable values round-trip through the metadata patch
    /// path. "unknown" is excluded — the backend never writes it.
    #[test]
    fn all_five_backend_outcome_values_round_trip_through_metadata() {
        let conn = migrated_conn();
        for value in [
            "off",
            "skipped",
            "failed",
            "completed",
            "completed-with-unassigned",
        ] {
            let rec = new_rec();
            RecordingsRepo::insert(&conn, &rec).unwrap();
            RecordingsRepo::persist_producer_update(
                &conn,
                &rec.id,
                &ProducerPersist {
                    transcript: Some(format!("synthetic transcript for {value}")),
                    metadata_patch: vec![("diarization_outcome".into(), serde_json::json!(value))],
                    ..Default::default()
                },
            )
            .unwrap();
            let after = RecordingsRepo::get_by_id(&conn, &rec.id).unwrap();
            assert_eq!(
                after.metadata["diarization_outcome"].as_str(),
                Some(value),
                "value {value} must round-trip"
            );
        }
    }

    /// A historical outcome survives unrelated metadata writes: installing the
    /// diarization models later (or any other producer patching other keys)
    /// must not rewrite a past recording's saved outcome.
    #[test]
    fn historical_outcome_survives_unrelated_metadata_patches() {
        let conn = migrated_conn();
        let rec = new_rec();
        RecordingsRepo::insert(&conn, &rec).unwrap();

        // Historical run: skipped because models were absent at the time.
        RecordingsRepo::persist_producer_update(
            &conn,
            &rec.id,
            &ProducerPersist {
                transcript: Some("synthetic transcript delta".into()),
                metadata_patch: vec![
                    ("diarization_outcome".into(), serde_json::json!("skipped")),
                    (
                        "diarization_reason".into(),
                        serde_json::json!("models_unavailable"),
                    ),
                ],
                ..Default::default()
            },
        )
        .unwrap();

        // Later, an unrelated producer patches a different metadata key
        // (models are installed; nothing rewrites the historical outcome).
        RecordingsRepo::persist_producer_update(
            &conn,
            &rec.id,
            &ProducerPersist {
                metadata_patch: vec![(
                    "generation_stats".into(),
                    serde_json::json!({"note_count": 1}),
                )],
                ..Default::default()
            },
        )
        .unwrap();

        let after = RecordingsRepo::get_by_id(&conn, &rec.id).unwrap();
        assert_eq!(
            after.metadata["diarization_outcome"], "skipped",
            "historical outcome must survive unrelated metadata writes"
        );
        assert_eq!(
            after.metadata["diarization_reason"], "models_unavailable",
            "historical reason must survive too"
        );
        assert_eq!(after.metadata["generation_stats"]["note_count"], 1);
    }

    // -----------------------------------------------------------------
    // Timestamp-only availability projection + composite query
    // (recording-date-calendar, batch 1)
    // -----------------------------------------------------------------

    /// A recording at a specific instant (synthetic fixture).
    fn rec_at(rfc3339: &str) -> Recording {
        let mut rec = new_rec();
        rec.created_at = chrono::DateTime::parse_from_rfc3339(rfc3339)
            .expect("test fixture timestamp")
            .with_timezone(&chrono::Utc);
        rec
    }

    /// Rewrite a row's stored `created_at` to a raw string, so tests can
    /// plant the two legitimate on-disk formats (RFC3339 with a non-UTC
    /// offset, and SQLite's legacy `datetime('now')` UTC text) that real
    /// databases carry.
    fn set_raw_created_at(conn: &Connection, id: &Uuid, raw: &str) {
        conn.execute(
            "UPDATE recordings SET created_at = ?1 WHERE id = ?2",
            rusqlite::params![raw, id.to_string()],
        )
        .expect("rewrite created_at");
    }

    #[test]
    fn creation_times_return_active_only_with_duplicates_retained() {
        let conn = migrated_conn();
        let shared = "2026-10-01T09:00:00Z";
        let a = rec_at(shared);
        let b = rec_at(shared); // same instant — duplicates must be retained
        let c = rec_at("2026-10-02T10:30:00Z");
        let trashed = rec_at("2026-10-03T11:00:00Z");
        for rec in [&a, &b, &c, &trashed] {
            RecordingsRepo::insert(&conn, rec).unwrap();
        }
        RecordingsRepo::soft_delete(&conn, &trashed.id).unwrap();

        let mut times = RecordingsRepo::list_creation_times(&conn).unwrap();
        times.sort();
        let mut expected = vec![a.created_at, b.created_at, c.created_at];
        expected.sort();
        assert_eq!(
            times, expected,
            "availability carries one instant per ACTIVE recording (duplicates kept, tombstones excluded)"
        );
    }

    #[test]
    fn creation_times_normalize_offset_and_legacy_formats() {
        let conn = migrated_conn();
        let offset_row = rec_at("2026-10-01T00:00:00Z");
        let legacy_row = rec_at("2026-10-01T00:00:00Z");
        RecordingsRepo::insert(&conn, &offset_row).unwrap();
        RecordingsRepo::insert(&conn, &legacy_row).unwrap();
        // RFC3339 with a +02:00 offset (legacy sync writer shape) and the
        // SQLite `datetime('now')` UTC text (DEFAULT-written rows).
        set_raw_created_at(&conn, &offset_row.id, "2026-10-01T12:00:00+02:00");
        set_raw_created_at(&conn, &legacy_row.id, "2026-10-01 10:00:00");

        let mut times = RecordingsRepo::list_creation_times(&conn).unwrap();
        times.sort();
        assert_eq!(
            times,
            vec![
                chrono::DateTime::parse_from_rfc3339("2026-10-01T10:00:00Z")
                    .unwrap()
                    .with_timezone(&chrono::Utc),
                chrono::DateTime::parse_from_rfc3339("2026-10-01T12:00:00+02:00")
                    .unwrap()
                    .with_timezone(&chrono::Utc),
            ],
            "both stored formats must parse to their actual UTC instants"
        );
    }

    #[test]
    fn creation_times_propagate_corrupt_timestamp() {
        let conn = migrated_conn();
        let rec = rec_at("2026-10-01T09:00:00Z");
        RecordingsRepo::insert(&conn, &rec).unwrap();
        set_raw_created_at(&conn, &rec.id, "not-a-timestamp");

        let result = RecordingsRepo::list_creation_times(&conn);
        assert!(
            result.is_err(),
            "a corrupt timestamp must surface as an error, never silently empty availability"
        );
    }

    #[test]
    fn query_date_only_beyond_fifty_rows_pages_completely() {
        let conn = migrated_conn();
        // 55 recordings on 2026-10-05, one second apart (distinct instants).
        let base = chrono::DateTime::parse_from_rfc3339("2026-10-05T08:00:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        let mut ids_on_day = Vec::new();
        for i in 0..55i64 {
            let mut rec = new_rec();
            rec.created_at = base + chrono::TimeDelta::seconds(i);
            ids_on_day.push(rec.id);
            RecordingsRepo::insert(&conn, &rec).unwrap();
        }
        // Neighbouring days must not leak into the selected day's results.
        for ts in ["2026-10-04T23:59:59Z", "2026-10-06T00:00:00Z"] {
            RecordingsRepo::insert(&conn, &rec_at(ts)).unwrap();
        }

        let day = ("2026-10-05T00:00:00Z", "2026-10-06T00:00:00Z");
        let page1 = RecordingsRepo::query(&conn, None, Some(day), 50, 0).unwrap();
        let page2 = RecordingsRepo::query(&conn, None, Some(day), 50, 50).unwrap();
        assert_eq!(page1.len(), 50, "first page is full");
        assert_eq!(page2.len(), 5, "second page drains the day — no top-50 cap");
        let got: Vec<Uuid> = page1.iter().chain(page2.iter()).map(|s| s.id).collect();
        let mut expected = ids_on_day;
        expected.sort();
        let mut got_sorted = got.clone();
        got_sorted.sort();
        assert_eq!(got_sorted, expected, "all 55 day rows across both pages");

        // Newest-first: the first row of page 1 is the latest instant.
        let latest = base + chrono::TimeDelta::seconds(54);
        assert_eq!(page1[0].created_at, latest, "newest first");
    }

    #[test]
    fn query_finds_fts_hit_beyond_old_top_twenty_cap() {
        let conn = migrated_conn();
        // 25 search matches on successive days. The old store path called
        // SearchRepo::search(.., 20) and then get_many — a target outside
        // that top-20 was unreachable. The composite query intersects FTS
        // membership with the date bounds in SQL, so the OLDEST match (Sep
        // 1) must still be found.
        let mut oldest = None;
        for day in 1..=25i64 {
            let mut rec = rec_at(&format!("2026-09-{day:02}T10:00:00Z"));
            rec.transcript = Some("zebra marker transcript".into());
            rec.filename = format!("visit-{day:02}.wav");
            if day == 1 {
                oldest = Some(rec.id);
            }
            RecordingsRepo::insert(&conn, &rec).unwrap();
        }

        let bounds = ("2026-09-01T00:00:00Z", "2026-09-02T00:00:00Z");
        let results = RecordingsRepo::query(&conn, Some("zebra"), Some(bounds), 50, 0).unwrap();
        assert_eq!(
            results.len(),
            1,
            "the Sep-1 match is found even with 24 newer matches"
        );
        assert_eq!(results[0].id, oldest.expect("Sep-1 fixture"));
    }

    #[test]
    fn query_paginated_date_and_search() {
        let conn = migrated_conn();
        let base = chrono::DateTime::parse_from_rfc3339("2026-10-05T08:00:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        for i in 0..60i64 {
            let mut rec = new_rec();
            rec.created_at = base + chrono::TimeDelta::seconds(i);
            rec.transcript = Some("sharedsalt marker".into());
            RecordingsRepo::insert(&conn, &rec).unwrap();
        }
        // Same day, no match — excluded by the search half.
        let mut other = rec_at("2026-10-05T12:00:00Z");
        other.transcript = Some("unrelated".into());
        RecordingsRepo::insert(&conn, &other).unwrap();

        let day = ("2026-10-05T00:00:00Z", "2026-10-06T00:00:00Z");
        let page1 = RecordingsRepo::query(&conn, Some("sharedsalt"), Some(day), 50, 0).unwrap();
        let page2 = RecordingsRepo::query(&conn, Some("sharedsalt"), Some(day), 50, 50).unwrap();
        assert_eq!(page1.len(), 50);
        assert_eq!(page2.len(), 10, "60 date+search hits page completely");
        assert!(
            !page1.iter().chain(page2.iter()).any(|s| s.id == other.id),
            "non-matching same-day row excluded"
        );
    }

    #[test]
    fn query_excludes_tombstones() {
        let conn = migrated_conn();
        let mut a = rec_at("2026-10-05T09:00:00Z");
        a.transcript = Some("giraffe marker".into());
        let mut b = rec_at("2026-10-05T10:00:00Z");
        b.transcript = Some("giraffe marker".into());
        RecordingsRepo::insert(&conn, &a).unwrap();
        RecordingsRepo::insert(&conn, &b).unwrap();
        RecordingsRepo::soft_delete(&conn, &a.id).unwrap();

        let day = ("2026-10-05T00:00:00Z", "2026-10-06T00:00:00Z");
        let results = RecordingsRepo::query(&conn, Some("giraffe"), Some(day), 50, 0).unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].id, b.id, "only the active row returns");
    }

    #[test]
    fn query_bounds_half_open_across_mixed_stored_formats() {
        let conn = migrated_conn();
        // Row exactly AT the start instant, stored with a +02:00 offset.
        let at_start = rec_at("2026-10-01T00:00:00Z");
        // Row exactly AT the end instant, stored in legacy SQLite UTC text.
        let at_end = rec_at("2026-10-02T00:00:00Z");
        // Rows inside the window in both stored formats.
        let mid_offset = rec_at("2026-10-01T12:00:00Z");
        let mid_legacy = rec_at("2026-10-01T06:00:00Z");
        for rec in [&at_start, &at_end, &mid_offset, &mid_legacy] {
            RecordingsRepo::insert(&conn, rec).unwrap();
        }
        set_raw_created_at(&conn, &at_start.id, "2026-10-01T02:00:00+02:00");
        set_raw_created_at(&conn, &mid_offset.id, "2026-10-01T16:00:00+02:00");
        set_raw_created_at(&conn, &at_end.id, "2026-10-02 00:00:00");
        set_raw_created_at(&conn, &mid_legacy.id, "2026-10-01 06:00:00");

        let day = ("2026-10-01T00:00:00Z", "2026-10-02T00:00:00Z");
        let results = RecordingsRepo::query(&conn, None, Some(day), 50, 0).unwrap();
        let ids: Vec<Uuid> = results.iter().map(|s| s.id).collect();
        assert!(ids.contains(&at_start.id), "start bound is inclusive");
        assert!(
            !ids.contains(&at_end.id),
            "end bound is exclusive even in legacy format"
        );
        assert!(
            ids.contains(&mid_offset.id),
            "offset-stored row classified by actual instant"
        );
        assert!(
            ids.contains(&mid_legacy.id),
            "legacy-stored row classified by actual instant"
        );
    }

    #[test]
    fn query_equal_timestamps_have_stable_id_tiebreak() {
        let conn = migrated_conn();
        let ts = "2026-10-05T09:00:00Z";
        let first = rec_at(ts);
        let second = rec_at(ts);
        RecordingsRepo::insert(&conn, &first).unwrap();
        RecordingsRepo::insert(&conn, &second).unwrap();
        let (older_first, newer_first) = if first.id > second.id {
            (second, first)
        } else {
            (first, second)
        };

        // Two identical queries agree, and pagination walks the same total
        // order (id DESC within the equal timestamp).
        let run1 = RecordingsRepo::query(&conn, None, None, 2, 0).unwrap();
        let run2 = RecordingsRepo::query(&conn, None, None, 2, 0).unwrap();
        assert_eq!(
            run1.iter().map(|s| s.id).collect::<Vec<_>>(),
            run2.iter().map(|s| s.id).collect::<Vec<_>>()
        );
        assert_eq!(
            run1[0].id, newer_first.id,
            "greater id first at equal instants"
        );
        assert_eq!(run1[1].id, older_first.id);

        let page_a = RecordingsRepo::query(&conn, None, None, 1, 0).unwrap();
        let page_b = RecordingsRepo::query(&conn, None, None, 1, 1).unwrap();
        assert_eq!(
            page_a[0].id, newer_first.id,
            "page 1 keeps the tie-break order"
        );
        assert_eq!(page_b[0].id, older_first.id, "page 2 continues it");
    }

    #[test]
    fn query_projects_summary_flags_and_metadata_semantics() {
        let conn = migrated_conn();
        let mut rich = rec_at("2026-10-05T09:00:00Z");
        rich.transcript = Some("transcript text".into());
        rich.soap_note = Some("S: cough".into());
        rich.tags = vec!["followup".into()];
        rich.metadata = serde_json::json!({
            "synced_from": "office-server",
            "generation_stats": {
                "soap": {
                    "provider": "ollama",
                    "model": "m",
                    "prompt_tokens": 10,
                    "completion_tokens": 20,
                    "duration_ms": 1000,
                    "tokens_per_second": 20.0,
                    "generated_at": "2026-10-05T09:01:00Z"
                }
            }
        });
        let plain = rec_at("2026-10-05T10:00:00Z");
        RecordingsRepo::insert(&conn, &rich).unwrap();
        RecordingsRepo::insert(&conn, &plain).unwrap();

        let results = RecordingsRepo::query(&conn, None, None, 50, 0).unwrap();
        let rich_summary = results.iter().find(|s| s.id == rich.id).unwrap();
        assert!(rich_summary.has_transcript);
        assert!(rich_summary.has_soap_note);
        assert!(!rich_summary.has_referral);
        assert!(!rich_summary.has_letter);
        assert!(!rich_summary.has_peer_discussion);
        assert!(
            rich_summary.is_remote,
            "sync badge from metadata.synced_from"
        );
        assert_eq!(
            rich_summary.tokens_per_second,
            Some(20.0),
            "generation speed from metadata.generation_stats"
        );
        assert_eq!(rich_summary.tags, vec!["followup".to_string()]);

        let plain_summary = results.iter().find(|s| s.id == plain.id).unwrap();
        assert!(!plain_summary.has_transcript);
        assert!(!plain_summary.is_remote);
        assert_eq!(plain_summary.tokens_per_second, None);
    }

    #[test]
    fn query_quotes_only_search_returns_empty_not_unfiltered() {
        let conn = migrated_conn();
        let rec = rec_at("2026-10-05T09:00:00Z");
        RecordingsRepo::insert(&conn, &rec).unwrap();

        // Mirrors SearchRepo::search: a query whose terms all strip to empty
        // can match nothing — it must NEVER fall back to "no filter".
        let results = RecordingsRepo::query(&conn, Some("\"\""), None, 50, 0).unwrap();
        assert!(results.is_empty());
    }

    #[test]
    fn query_hyphenated_terms_stay_literal() {
        let conn = migrated_conn();
        let mut rec = rec_at("2026-10-05T09:00:00Z");
        rec.filename = "Recording_2026-10-05_09-00-00.wav".into();
        rec.transcript = Some("discussed covid-19".into());
        RecordingsRepo::insert(&conn, &rec).unwrap();

        let by_filename = RecordingsRepo::query(
            &conn,
            Some("Recording_2026-10-05_09-00-00.wav"),
            None,
            50,
            0,
        )
        .unwrap();
        assert_eq!(
            by_filename.len(),
            1,
            "hyphenated filename searched literally"
        );
        assert_eq!(by_filename[0].id, rec.id);

        let by_term = RecordingsRepo::query(&conn, Some("covid-19"), None, 50, 0).unwrap();
        assert_eq!(
            by_term.len(),
            1,
            "hyphenated clinical term searched literally"
        );
        assert_eq!(by_term[0].id, rec.id);
    }

    /// Batch-2 seam fix: `query` used to drop row-conversion failures via
    /// `filter_map`, so one unreadable row silently shortened the page —
    /// which the caller reads as "end of results" and stops paging. A
    /// conversion failure must PROPAGATE instead (an error is retryable
    /// and diagnosable; a silent short page is data loss in a list view).
    #[test]
    fn query_propagates_row_conversion_failures_instead_of_short_pages() {
        let conn = migrated_conn();
        let good = rec_at("2026-10-05T10:00:00Z");
        let bad = rec_at("2026-10-05T09:00:00Z");
        RecordingsRepo::insert(&conn, &good).unwrap();
        RecordingsRepo::insert(&conn, &bad).unwrap();
        // Corrupt the id on disk so row_to_summary's UUID parse fails.
        // Stage14 E1a: identity rows are children of recordings(id), so a
        // parent-key rewrite is now (correctly) an FK violation — drop FK
        // enforcement for this deliberate on-disk corruption step only.
        conn.execute_batch("PRAGMA foreign_keys=OFF").unwrap();
        conn.execute(
            "UPDATE recordings SET id = 'not-a-uuid' WHERE id = ?1",
            rusqlite::params![bad.id.to_string()],
        )
        .unwrap();
        conn.execute_batch("PRAGMA foreign_keys=ON").unwrap();

        let result = RecordingsRepo::query(&conn, None, None, 50, 0);
        assert!(
            result.is_err(),
            "a row-conversion failure must fail the query — dropping the row \
             would fake a 1-row 'end of results' page"
        );

        // Same contract for an unparseable created_at (the other
        // conversion that can fail inside row_to_summary).
        let conn = migrated_conn();
        let rec = rec_at("2026-10-05T09:00:00Z");
        RecordingsRepo::insert(&conn, &rec).unwrap();
        set_raw_created_at(&conn, &rec.id, "not-a-timestamp");
        let result = RecordingsRepo::query(&conn, None, None, 50, 0);
        assert!(result.is_err(), "corrupt created_at must fail the query");
    }

    // ── Manual "Purge Now": snapshot preview + exact-set purge ───────────
    //
    // Fixtures: seed a trashed row with a single raw UPDATE (the statement
    // shape `soft_delete` uses — re-updating after soft_delete would fire
    // the FTS trigger against a de-indexed row). `days` may be negative to
    // plant a FUTURE tombstone (clock skew / migrated data).

    fn deleted_at_is_null(conn: &Connection, id: Uuid) -> bool {
        conn.query_row(
            "SELECT deleted_at IS NULL FROM recordings WHERE id = ?1",
            rusqlite::params![id.to_string()],
            |r| r.get(0),
        )
        .expect("query deleted_at nullity")
    }

    fn seed_snapshot_row(
        conn: &Connection,
        filename: &str,
        audio_path: &str,
        deleted_days_ago: i64,
    ) -> (Recording, String) {
        let rec = Recording::new(filename, PathBuf::from(audio_path));
        RecordingsRepo::insert(conn, &rec).unwrap();
        let stamp = (Utc::now() - chrono::TimeDelta::days(deleted_days_ago)).to_rfc3339();
        conn.execute(
            "UPDATE recordings SET deleted_at = ?1, updated_at = ?1
              WHERE id = ?2 AND deleted_at IS NULL",
            rusqlite::params![stamp, rec.id.to_string()],
        )
        .expect("seed tombstone");
        (rec, stamp)
    }

    #[test]
    fn snapshot_lists_all_trashed_ages_and_excludes_active_and_encrypting() {
        let conn = migrated_conn();
        let (fresh, fresh_stamp) = seed_snapshot_row(&conn, "fresh.wav", "/a/fresh.wav", 0);
        let (aged, aged_stamp) = seed_snapshot_row(&conn, "aged.wav", "/a/aged.wav", 40);
        let (future, future_stamp) = seed_snapshot_row(&conn, "future.wav", "/a/future.wav", -5);
        let (pending, _) = seed_snapshot_row(&conn, "pending.wav", "/a/pending.wav", 3);
        conn.execute(
            "UPDATE recordings SET encryption_pending = 1 WHERE id = ?1",
            rusqlite::params![pending.id.to_string()],
        )
        .unwrap();
        // A never-trashed active row.
        let active = new_rec();
        RecordingsRepo::insert(&conn, &active).unwrap();

        let (candidates, protected_count) =
            RecordingsRepo::list_soft_deleted_snapshot(&conn).unwrap();

        let by_id: std::collections::HashMap<Uuid, String> = candidates
            .iter()
            .map(|c| (c.id, c.deleted_at.clone()))
            .collect();
        assert_eq!(by_id.len(), 3, "fresh + aged + future tombstones only");
        // Tombstone identity is the EXACT raw stored string (byte equality
        // is the recheck contract), for every age — including future.
        assert_eq!(by_id[&fresh.id], fresh_stamp);
        assert_eq!(by_id[&aged.id], aged_stamp);
        assert_eq!(by_id[&future.id], future_stamp);
        assert!(!by_id.contains_key(&pending.id), "encrypting rows excluded");
        assert!(!by_id.contains_key(&active.id), "active rows excluded");
        assert_eq!(protected_count, 1, "encrypting trashed row is protected");
    }

    #[test]
    fn snapshot_purge_deletes_exact_candidates_with_ledger_and_consistent_fts() {
        let conn = migrated_conn();
        let (purged, _) = seed_snapshot_row(&conn, "gone.wav", "/a/gone.wav", 3);
        let (kept, _) = seed_snapshot_row(&conn, "kept.wav", "/a/kept.wav", 40);

        let (candidates, _) = RecordingsRepo::list_soft_deleted_snapshot(&conn).unwrap();
        // Purge ONLY the first candidate — an exact subset, not "all trash".
        let subset: Vec<_> = candidates.iter().take(1).cloned().collect();
        let outcome =
            RecordingsRepo::purge_soft_deleted_snapshot_with_ledger(&conn, &subset).unwrap();

        assert_eq!(outcome.purged.len(), 1);
        assert_eq!(outcome.purged[0].0, purged.id);
        assert_eq!(
            outcome.purged[0].1, "/a/gone.wav",
            "audio path is read from the live row inside the transaction"
        );
        assert!(outcome.protected.is_empty());
        assert!(outcome.changed.is_empty());

        // Row gone + ledgered; the untargeted trashed row survives unledgered.
        let gone: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM recordings WHERE id = ?1",
                rusqlite::params![purged.id.to_string()],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(gone, 0, "targeted row hard-deleted");
        let ledgered: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM purged_recordings WHERE id = ?1",
                rusqlite::params![purged.id.to_string()],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(ledgered, 1, "purged id is ledgered");
        let kept_ledgered: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM purged_recordings WHERE id = ?1",
                rusqlite::params![kept.id.to_string()],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(kept_ledgered, 0, "unpurged row never ledgered");

        // FTS consistency: the surviving tombstone can still be restored
        // (SQLITE_CORRUPT here would mean a broken index), and the purged
        // row leaves no searchable residue.
        RecordingsRepo::restore(&conn, &kept.id).unwrap();
        assert_eq!(fts_match_count_by_stem(&conn, "gone"), 0);
        assert_eq!(fts_match_count_by_stem(&conn, "kept"), 1);
    }

    #[test]
    fn snapshot_purge_skips_candidate_restored_after_preview() {
        let conn = migrated_conn();
        let (rec, _) = seed_snapshot_row(&conn, "raced.wav", "/a/raced.wav", 3);
        let (candidates, _) = RecordingsRepo::list_soft_deleted_snapshot(&conn).unwrap();
        RecordingsRepo::restore(&conn, &rec.id).unwrap();

        let outcome =
            RecordingsRepo::purge_soft_deleted_snapshot_with_ledger(&conn, &candidates).unwrap();

        assert!(outcome.purged.is_empty(), "restored row must not be purged");
        assert!(outcome.protected.is_empty());
        assert_eq!(
            outcome.changed,
            vec![rec.id],
            "reported as changed, not purged"
        );
        let exists: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM recordings WHERE id = ?1",
                rusqlite::params![rec.id.to_string()],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(exists, 1, "restored row survives the stale purge");
        let still_active = deleted_at_is_null(&conn, rec.id);
        assert!(still_active, "row is ACTIVE, not trashed");
    }

    #[test]
    fn snapshot_purge_retrash_after_preview_requires_new_consent() {
        let conn = migrated_conn();
        let (rec, _) = seed_snapshot_row(&conn, "retrashed.wav", "/a/retrashed.wav", 3);
        let (candidates, _) = RecordingsRepo::list_soft_deleted_snapshot(&conn).unwrap();
        // Restore, then the user trashes it AGAIN — same id, NEW tombstone.
        RecordingsRepo::restore(&conn, &rec.id).unwrap();
        RecordingsRepo::soft_delete(&conn, &rec.id).unwrap();

        let outcome =
            RecordingsRepo::purge_soft_deleted_snapshot_with_ledger(&conn, &candidates).unwrap();

        assert!(
            outcome.purged.is_empty(),
            "new deletion is not the reviewed one"
        );
        assert_eq!(outcome.changed, vec![rec.id]);
        let exists: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM recordings WHERE id = ?1",
                rusqlite::params![rec.id.to_string()],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(exists, 1, "re-trashed row survives the stale purge");
        let ledgered: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM purged_recordings WHERE id = ?1",
                rusqlite::params![rec.id.to_string()],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(ledgered, 0, "never ledgered — it was never purged");
    }

    #[test]
    fn snapshot_purge_protects_encryption_pending_raced_after_preview() {
        let conn = migrated_conn();
        let (rec, _) = seed_snapshot_row(&conn, "encrypting.wav", "/a/encrypting.wav", 3);
        let (candidates, _) = RecordingsRepo::list_soft_deleted_snapshot(&conn).unwrap();
        // Encryption flips on AFTER the preview (a raced capture/import).
        conn.execute(
            "UPDATE recordings SET encryption_pending = 1 WHERE id = ?1",
            rusqlite::params![rec.id.to_string()],
        )
        .unwrap();

        let outcome =
            RecordingsRepo::purge_soft_deleted_snapshot_with_ledger(&conn, &candidates).unwrap();

        assert!(outcome.purged.is_empty());
        assert_eq!(
            outcome.protected,
            vec![rec.id],
            "mid-encryption row is protected"
        );
        assert!(outcome.changed.is_empty());
        let exists: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM recordings WHERE id = ?1",
                rusqlite::params![rec.id.to_string()],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(exists, 1, "protected row survives");
    }

    #[test]
    fn snapshot_purge_ignores_active_id_passed_by_mistake() {
        let conn = migrated_conn();
        let active = new_rec();
        RecordingsRepo::insert(&conn, &active).unwrap();
        let snapshot = vec![TrashPurgeSnapshotCandidate {
            id: active.id,
            deleted_at: "2026-01-01T00:00:00+00:00".to_string(),
        }];

        let outcome =
            RecordingsRepo::purge_soft_deleted_snapshot_with_ledger(&conn, &snapshot).unwrap();

        assert!(outcome.purged.is_empty(), "an active row is never purged");
        assert_eq!(outcome.changed, vec![active.id]);
        let ledgered: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM purged_recordings WHERE id = ?1",
                rusqlite::params![active.id.to_string()],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(ledgered, 0, "no spurious ledger entry");
    }

    #[test]
    fn snapshot_purge_is_idempotent_on_replay() {
        let conn = migrated_conn();
        let (rec, _) = seed_snapshot_row(&conn, "once.wav", "/a/once.wav", 3);
        let (candidates, _) = RecordingsRepo::list_soft_deleted_snapshot(&conn).unwrap();

        let first =
            RecordingsRepo::purge_soft_deleted_snapshot_with_ledger(&conn, &candidates).unwrap();
        assert_eq!(first.purged.len(), 1);

        // Double invocation (double-click / retry of the same payload).
        let second =
            RecordingsRepo::purge_soft_deleted_snapshot_with_ledger(&conn, &candidates).unwrap();
        assert!(second.purged.is_empty(), "no fabricated counts on replay");
        assert_eq!(second.changed, vec![rec.id]);
    }

    #[test]
    fn snapshot_purge_empty_trash_is_noop() {
        let conn = migrated_conn();
        let (candidates, protected) = RecordingsRepo::list_soft_deleted_snapshot(&conn).unwrap();
        assert!(candidates.is_empty());
        assert_eq!(protected, 0);
        let outcome = RecordingsRepo::purge_soft_deleted_snapshot_with_ledger(&conn, &[]).unwrap();
        assert!(outcome.purged.is_empty());
        assert!(outcome.protected.is_empty());
        assert!(outcome.changed.is_empty());
    }

    #[test]
    fn restore_stamps_metadata_revision_to_protect_retention_exempt_from_older_sync() {
        let conn = migrated_conn();
        let mut rec = new_rec();
        rec.metadata = serde_json::json!({"context": "initial"});
        RecordingsRepo::insert(&conn, &rec).unwrap();

        // Stamp an older metadata revision T1, then soft-delete and restore (T3).
        let t1 = "2020-01-01T00:00:00Z";
        crate::content_sync::ContentSyncRepo::upsert_revision(&conn, &rec.id, "metadata", t1, None)
            .unwrap();
        RecordingsRepo::soft_delete(&conn, &rec.id).unwrap();
        RecordingsRepo::restore(&conn, &rec.id).unwrap();

        let rev_ts: String = conn
            .query_row(
                "SELECT updated_at FROM recording_field_revisions WHERE recording_id = ?1 AND field = 'metadata'",
                [rec.id.to_string()],
                |r| r.get(0),
            )
            .unwrap();
        assert!(
            rev_ts.as_str() > t1,
            "restore must advance metadata revision past prior T1 ({rev_ts} <= {t1})"
        );
        let restored = RecordingsRepo::get_by_id(&conn, &rec.id).unwrap();
        assert_eq!(
            restored
                .metadata
                .get("retention_exempt")
                .and_then(|v| v.as_bool()),
            Some(true)
        );
    }

    #[test]
    fn persist_producer_update_removal_only_stamps_metadata_and_missing_returns_not_found() {
        let conn = migrated_conn();
        let mut rec = new_rec();
        rec.metadata = serde_json::json!({"stale_key": "remove_me", "keep": 1});
        RecordingsRepo::insert(&conn, &rec).unwrap();

        // Removal-only write must stamp `metadata` in recording_field_revisions.
        let remove_only = ProducerPersist {
            metadata_remove: vec!["stale_key".to_string()],
            ..Default::default()
        };
        RecordingsRepo::persist_producer_update(&conn, &rec.id, &remove_only).unwrap();

        let rev_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM recording_field_revisions WHERE recording_id = ?1 AND field = 'metadata'",
                [rec.id.to_string()],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            rev_count, 1,
            "removal-only metadata update must stamp 'metadata' revision"
        );
        let updated = RecordingsRepo::get_by_id(&conn, &rec.id).unwrap();
        assert!(updated.metadata.get("stale_key").is_none());

        // Missing or soft-deleted recording with metadata patch/remove must return DbError::NotFound.
        let missing_id = Uuid::new_v4();
        let err = RecordingsRepo::persist_producer_update(&conn, &missing_id, &remove_only)
            .expect_err("missing recording must fail");
        assert!(
            matches!(err, DbError::NotFound(_)),
            "expected DbError::NotFound, got: {err:?}"
        );

        RecordingsRepo::soft_delete(&conn, &rec.id).unwrap();
        let patch = ProducerPersist {
            metadata_patch: vec![("k".to_string(), serde_json::json!("v"))],
            ..Default::default()
        };
        let err_deleted = RecordingsRepo::persist_producer_update(&conn, &rec.id, &patch)
            .expect_err("soft-deleted recording must fail");
        assert!(
            matches!(err_deleted, DbError::NotFound(_)),
            "expected DbError::NotFound for trashed recording, got: {err_deleted:?}"
        );
    }

    #[test]
    fn insert_and_update_commit_failure_do_not_poison_connection() {
        let mut conn = migrated_conn();
        let rec = new_rec();

        // Fail COMMIT via commit_hook on insert: must roll back cleanly so
        // conn stays in autocommit mode (never poisoning a pooled connection).
        conn.commit_hook(Some(|| true)).unwrap();
        assert!(RecordingsRepo::insert(&conn, &rec).is_err());
        assert!(
            conn.is_autocommit(),
            "failed insert commit must not leave an open transaction"
        );

        // Clear hook and retry insert on the same connection.
        conn.commit_hook(None::<fn() -> bool>).unwrap();
        RecordingsRepo::insert(&conn, &rec).expect("insert after rollback must succeed");

        // Now fail COMMIT on update: must also leave conn in autocommit mode.
        let mut updated = rec.clone();
        updated.transcript = Some("updated".to_string());
        conn.commit_hook(Some(|| true)).unwrap();
        assert!(RecordingsRepo::update(&conn, &updated).is_err());
        assert!(
            conn.is_autocommit(),
            "failed update commit must not leave an open transaction"
        );

        // Clear hook and retry update.
        conn.commit_hook(None::<fn() -> bool>).unwrap();
        RecordingsRepo::update(&conn, &updated).expect("update after rollback must succeed");
        let loaded = RecordingsRepo::get_by_id(&conn, &rec.id).unwrap();
        assert_eq!(loaded.transcript.as_deref(), Some("updated"));
    }

    #[test]
    fn insert_and_update_nested_savepoint_rollback_preserves_outer_transaction() {
        let conn = migrated_conn();
        let first = new_rec();
        let missing = new_rec();

        let tx = crate::unchecked_transaction_immediate(&conn).unwrap();
        RecordingsRepo::insert(&tx, &first).unwrap();

        // Duplicate insert inside the outer tx fails and rolls back only its savepoint.
        assert!(RecordingsRepo::insert(&tx, &first).is_err());
        assert!(!tx.is_autocommit(), "outer tx must remain active");

        // Update of a missing recording inside the outer tx rolls back only its savepoint.
        let err = RecordingsRepo::update(&tx, &missing).expect_err("missing row must fail");
        assert!(matches!(err, DbError::NotFound(_)));
        assert!(!tx.is_autocommit(), "outer tx must remain active");

        tx.commit().expect("outer tx must still commit cleanly");
        assert!(conn.is_autocommit());
        assert_eq!(RecordingsRepo::count(&conn).unwrap(), 1);
    }

    /// #9.5: `fail_stuck_processing` restores `Completed` when a non-empty
    /// transcript already exists (crash mid-re-transcription), marks `Failed`
    /// when no transcript exists, bumps `updated_at`, and upserts the
    /// `"processing_status"` LWW revision row for every updated recording.
    #[test]
    fn fail_stuck_processing_preserves_completed_with_transcript_bumps_updated_at_and_revisions() {
        let conn = migrated_conn();
        let old_ts = "2020-01-01T00:00:00Z";

        let mut retranscribing = new_rec();
        retranscribing.transcript = Some("Prior completed transcript.".into());
        retranscribing.status = ProcessingStatus::Processing {
            started_at: Utc::now(),
        };
        RecordingsRepo::insert(&conn, &retranscribing).unwrap();
        conn.execute(
            "UPDATE recordings SET updated_at = ?1 WHERE id = ?2",
            rusqlite::params![old_ts, retranscribing.id.to_string()],
        )
        .unwrap();

        let mut fresh_stuck = new_rec();
        fresh_stuck.transcript = None;
        fresh_stuck.status = ProcessingStatus::Processing {
            started_at: Utc::now(),
        };
        RecordingsRepo::insert(&conn, &fresh_stuck).unwrap();
        conn.execute(
            "UPDATE recordings SET updated_at = ?1 WHERE id = ?2",
            rusqlite::params![old_ts, fresh_stuck.id.to_string()],
        )
        .unwrap();

        let count = RecordingsRepo::fail_stuck_processing(&conn, "app crashed").unwrap();
        assert_eq!(count, 2);

        let loaded_re = RecordingsRepo::get_by_id(&conn, &retranscribing.id).unwrap();
        assert!(
            matches!(loaded_re.status, ProcessingStatus::Completed { .. }),
            "stuck re-transcription with existing transcript must restore Completed, got {:?}",
            loaded_re.status
        );
        let loaded_fresh = RecordingsRepo::get_by_id(&conn, &fresh_stuck.id).unwrap();
        assert!(
            matches!(loaded_fresh.status, ProcessingStatus::Failed { .. }),
            "stuck fresh recording without transcript must flip to Failed, got {:?}",
            loaded_fresh.status
        );

        for id in [retranscribing.id, fresh_stuck.id] {
            let updated_at: String = conn
                .query_row(
                    "SELECT updated_at FROM recordings WHERE id = ?1",
                    [id.to_string()],
                    |r| r.get(0),
                )
                .unwrap();
            assert_ne!(updated_at, old_ts, "updated_at must be bumped for {id}");
            let rev_count: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM recording_field_revisions
                     WHERE recording_id = ?1 AND field = 'processing_status'",
                    [id.to_string()],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(
                rev_count, 1,
                "processing_status LWW revision must be upserted for {id}"
            );
        }
    }
}
