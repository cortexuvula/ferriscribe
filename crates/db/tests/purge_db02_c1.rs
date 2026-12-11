//! Stage08 C1 (DB-02) — shared transactional purge guarantees for ALL FOUR
//! purge APIs (`purge_soft_deleted`, `purge_soft_deleted_with_ledger`,
//! `purge_soft_deleted_older_than_with_ledger`,
//! `purge_soft_deleted_snapshot_with_ledger`).
//!
//! Every test here uses ONLY public Stage07 APIs (no C1-only adapter), so
//! the same file compiles and runs against the sealed Stage07-approved
//! baseline: that run is the L1 DB02 baseline RED (chunks survive,
//! cleanup intent absent, post-commit warn-only cleanup, failed-unlink-only
//! enqueue). On the candidate the same file is GREEN.
//!
//! Contract under test, per API, all inside ONE deletion transaction:
//! - guarded recordings-FTS reindex + hard DELETE,
//! - RAG `document_chunks` deletion via the existing repair helper,
//! - audio-artifact state/reservation purge,
//! - ledger only where the API's contract has one,
//! - durable cleanup intent for the CURRENT committed audio binding merged
//!   into `pending_file_removals` BEFORE commit,
//! - ANY chunk/FTS/dependent/ledger/queue read-parse-write/commit failure
//!   rolls back the COMPLETE operation, with the same connection usable
//!   for a successful retry afterwards.
//!
//! **HIPAA note:** synthetic fixtures, ids/counts only — no real pages.

use std::path::PathBuf;

use medical_core::types::recording::Recording;
use medical_db::Database;
use medical_db::content_sync::ContentSyncRepo;
use medical_db::recordings::RecordingsRepo;
use uuid::Uuid;

fn seed(conn: &rusqlite::Connection, filename: &str, audio: PathBuf) -> Recording {
    let mut rec = Recording::new(filename, audio);
    rec.created_at = chrono::Utc::now() - chrono::TimeDelta::days(100);
    RecordingsRepo::insert(conn, &rec).expect("seed");
    rec
}

fn soft_delete_at(conn: &rusqlite::Connection, id: Uuid, deleted_at: &str) {
    conn.execute(
        "UPDATE recordings SET deleted_at = ?1 WHERE id = ?2",
        rusqlite::params![deleted_at, id.to_string()],
    )
    .expect("soft delete at");
}

fn tombstone_aged(conn: &rusqlite::Connection, id: Uuid, days: i64) {
    // soft_delete properly de-indexes from FTS (one transaction: UPDATE +
    // FTS 'delete'), then backdate deleted_at without corrupting FTS:
    // re-index the row first so the UPDATE trigger fires against valid
    // state, then de-index again — all in one transaction.
    RecordingsRepo::soft_delete(conn, &id).expect("soft delete");
    let deleted = (chrono::Utc::now() - chrono::TimeDelta::days(days)).to_rfc3339();
    let tx = conn.unchecked_transaction().expect("tx for backdate");
    tx.execute(
        "INSERT INTO recordings_fts(rowid, id, filename, transcript, soap_note, referral, letter, patient_name)
         SELECT rowid, id, filename, transcript, soap_note, referral, letter, patient_name
         FROM recordings WHERE id = ?1",
        [id.to_string()],
    )
    .expect("re-index for UPDATE trigger");
    tx.execute(
        "UPDATE recordings SET deleted_at = ?1 WHERE id = ?2",
        rusqlite::params![deleted, id.to_string()],
    )
    .expect("backdate deleted_at");
    tx.execute(
        "INSERT INTO recordings_fts(recordings_fts, rowid, id, filename, transcript, soap_note, referral, letter, patient_name)
         SELECT 'delete', rowid, id, filename, transcript, soap_note, referral, letter, patient_name
         FROM recordings WHERE id = ?1",
        [id.to_string()],
    )
    .expect("de-index from FTS");
    tx.commit().expect("commit backdate");
}

fn reindex_fts_for_trashed(conn: &rusqlite::Connection, id: Uuid) {
    // Re-insert the row into the external-content FTS index so that any
    // subsequent UPDATE (e.g. changing audio_path) fires the FTS trigger
    // against valid state instead of corrupting the index. This mirrors
    // what set_encryption_done and purge_row_under_predicate do.
    conn.execute(
        "INSERT INTO recordings_fts(rowid, id, filename, transcript, soap_note, referral, letter, patient_name)
         SELECT rowid, id, filename, transcript, soap_note, referral, letter, patient_name
         FROM recordings WHERE id = ?1",
        [id.to_string()],
    )
    .expect("re-index for FTS update trigger");
}

fn row_gone(conn: &rusqlite::Connection, id: Uuid) -> bool {
    conn.query_row(
        "SELECT COUNT(*) FROM recordings WHERE id = ?1",
        [id.to_string()],
        |r| r.get::<_, i64>(0),
    )
    .expect("count row")
        == 0
}

fn ledger_count(conn: &rusqlite::Connection, id: Uuid) -> i64 {
    conn.query_row(
        "SELECT COUNT(*) FROM purged_recordings WHERE id = ?1",
        [id.to_string()],
        |r| r.get(0),
    )
    .expect("count ledger")
}

fn chunk_count(conn: &rusqlite::Connection, doc: &str) -> i64 {
    conn.query_row(
        "SELECT COUNT(*) FROM document_chunks WHERE document_id = ?1",
        [doc.to_string()],
        |r| r.get(0),
    )
    .expect("count chunks")
}

fn seed_chunks(conn: &rusqlite::Connection, doc: &str, n: usize) {
    use medical_db::vectors::VectorsRepo;
    for i in 0..n {
        VectorsRepo::insert_chunk(
            conn,
            &format!("{doc}-c{i}"),
            doc,
            "phi chunk",
            None,
            i as i64,
            "{}",
        )
        .expect("seed chunk");
    }
}

fn queue(conn: &rusqlite::Connection) -> Vec<String> {
    // Typed queue (Stage10 C2): compare by bound path strings.
    ContentSyncRepo::get_pending_file_removals(conn)
        .expect("queue")
        .into_iter()
        .map(|i| i.path)
        .collect()
}

fn assert_fts_healthy(conn: &rusqlite::Connection) {
    // Use `recordings_fts_docsize` (the FTS5 membership oracle) — querying
    // external-content `recordings_fts` without MATCH reads `recordings`
    // directly and can never detect missing or stray FTS entries.
    let broken: i64 = conn
        .query_row(
            "SELECT (SELECT COUNT(*) FROM recordings r
                       LEFT JOIN recordings_fts_docsize d ON d.id = r.rowid
                      WHERE r.deleted_at IS NULL AND d.id IS NULL)
                  + (SELECT COUNT(*) FROM recordings r
                       JOIN recordings_fts_docsize d ON d.id = r.rowid
                      WHERE r.deleted_at IS NOT NULL)
                  + (SELECT COUNT(*) FROM recordings_fts_docsize d
                       LEFT JOIN recordings r ON r.rowid = d.id
                      WHERE r.rowid IS NULL)",
            [],
            |r| r.get(0),
        )
        .expect("fts health");
    assert_eq!(broken, 0, "recordings FTS index inconsistent");
    conn.execute(
        "INSERT INTO recordings_fts(recordings_fts) VALUES('integrity-check')",
        [],
    )
    .expect("recordings_fts integrity-check must pass");
}

// -------------------------------------------------------------------------
// L1/L2/L3 — the shared core on ALL FOUR APIs
// -------------------------------------------------------------------------

/// The heart of DB-02 for the FIRST THREE APIs: chunks are deleted and the
/// CURRENT audio binding is durably enqueued IN THE SAME TRANSACTION as the
/// row DELETE. On the Stage07 baseline both are absent (chunks deleted
/// post-commit warn-only at best, intent only after a failed unlink) — this
/// test is RED there.
#[test]
fn first_three_apis_delete_chunks_and_persist_durable_intent_transactionally() {
    for api in ["plain", "ledger", "age"] {
        let db = Database::open_in_memory().unwrap();
        let conn = db.conn().unwrap();
        let rec = seed(&conn, "c1-core.wav", PathBuf::from("/audio/c1-core.wav"));
        tombstone_aged(&conn, rec.id, 40);
        seed_chunks(&conn, &rec.id.to_string(), 2);

        let purged = match api {
            "plain" => RecordingsRepo::purge_soft_deleted(&conn, &[rec.id]).unwrap(),
            "ledger" => RecordingsRepo::purge_soft_deleted_with_ledger(&conn, &[rec.id]).unwrap(),
            _ => RecordingsRepo::purge_soft_deleted_older_than_with_ledger(
                &conn,
                &[rec.id],
                30,
                chrono::Utc::now(),
            )
            .unwrap(),
        };
        assert_eq!(purged, vec![rec.id], "{api}: purged reported");
        assert!(row_gone(&conn, rec.id), "{api}: row hard-deleted");
        assert_eq!(
            chunk_count(&conn, &rec.id.to_string()),
            0,
            "{api}: RAG chunks deleted in the same transaction"
        );
        assert_eq!(
            queue(&conn),
            vec!["/audio/c1-core.wav".to_string()],
            "{api}: CURRENT binding durably enqueued before commit"
        );
        let want_ledger = api != "plain";
        assert_eq!(
            ledger_count(&conn, rec.id),
            if want_ledger { 1 } else { 0 },
            "{api}: ledger follows the API contract"
        );
        assert_fts_healthy(&conn);
    }
}

/// GREEN control on the baseline (manual/snapshot path already had the
/// transactional core at Stage07): proves the fixture/assertions themselves
/// are sound, so the first-three RED above is attributable to the DB-02 gap.
#[test]
fn snapshot_api_deletes_chunks_and_persists_durable_intent_transactionally() {
    let db = Database::open_in_memory().unwrap();
    let conn = db.conn().unwrap();
    let rec = seed(&conn, "c1-snap.wav", PathBuf::from("/audio/c1-snap.wav"));
    tombstone_aged(&conn, rec.id, 40);
    seed_chunks(&conn, &rec.id.to_string(), 2);
    let (snapshot, _protected) = RecordingsRepo::list_soft_deleted_snapshot(&conn).unwrap();
    let outcome =
        RecordingsRepo::purge_soft_deleted_snapshot_with_ledger(&conn, &snapshot).unwrap();
    assert_eq!(outcome.purged.len(), 1);
    assert_eq!(
        outcome.purged[0].1, "/audio/c1-snap.wav",
        "current binding captured in-tx"
    );
    assert!(row_gone(&conn, rec.id));
    assert_eq!(chunk_count(&conn, &rec.id.to_string()), 0);
    // The intent is durable; the snapshot outcome reports it.
    assert_eq!(queue(&conn), vec!["/audio/c1-snap.wav".to_string()]);
    assert_eq!(
        outcome
            .cleanup_enqueued
            .iter()
            .map(|i| i.path.as_str())
            .collect::<Vec<_>>(),
        vec!["/audio/c1-snap.wav"]
    );
    assert_eq!(ledger_count(&conn, rec.id), 1);
    assert_fts_healthy(&conn);
}

// -------------------------------------------------------------------------
// L1/L3 — fault matrix on the shared body
// -------------------------------------------------------------------------

/// Automatic-chunk-deletion fault: a failure INSIDE the shared transaction
/// (here: an injected trigger aborting every `document_chunks` DELETE) must
/// roll back the WHOLE operation — row, history, chunks, ledger, queue — and
/// leave the same connection usable for a successful retry. On the Stage07
/// baseline the age purge never touches chunks in-transaction, so the purge
/// SUCCEEDS and the row is gone → RED (row survived is the control).
#[test]
fn chunk_failure_rolls_back_complete_purge_and_same_connection_recovers() {
    let db = Database::open_in_memory().unwrap();
    let conn = db.conn().unwrap();
    let rec = seed(&conn, "c1-fault.wav", PathBuf::from("/audio/c1-fault.wav"));
    tombstone_aged(&conn, rec.id, 40);
    seed_chunks(&conn, &rec.id.to_string(), 2);
    conn.execute(
        "CREATE TRIGGER inject_chunk_failure
         BEFORE DELETE ON document_chunks
         BEGIN SELECT RAISE(ABORT, 'injected chunk failure'); END",
        [],
    )
    .unwrap();

    let before = queue(&conn);
    let result = RecordingsRepo::purge_soft_deleted_older_than_with_ledger(
        &conn,
        &[rec.id],
        30,
        chrono::Utc::now(),
    );
    assert!(result.is_err(), "chunk failure must fail the whole purge");
    assert!(!row_gone(&conn, rec.id), "row rolled back with the fault");
    assert_eq!(
        chunk_count(&conn, &rec.id.to_string()),
        2,
        "PHI chunks rolled back"
    );
    assert_eq!(
        ledger_count(&conn, rec.id),
        0,
        "no ledger without a committed purge"
    );
    assert_eq!(queue(&conn), before, "queue unchanged by the failed purge");

    // Same-process recovery: drop the fault, retry the SAME connection.
    conn.execute("DROP TRIGGER inject_chunk_failure", [])
        .unwrap();
    let purged = RecordingsRepo::purge_soft_deleted_older_than_with_ledger(
        &conn,
        &[rec.id],
        30,
        chrono::Utc::now(),
    )
    .expect("retry on the same connection succeeds");
    assert_eq!(purged, vec![rec.id]);
    assert!(row_gone(&conn, rec.id));
    assert_eq!(chunk_count(&conn, &rec.id.to_string()), 0);
    assert_eq!(queue(&conn), vec!["/audio/c1-fault.wav".to_string()]);
    assert_fts_healthy(&conn);
}

/// Queue-write/parse failure with a NONEMPTY audio intent required: a
/// corrupt `pending_file_removals` must abort the whole purge (rows,
/// chunks, FTS, ledger, queue roll back together) and preserve the corrupt
/// bytes; afterwards a valid retry on the same connection succeeds. On the
/// baseline the age purge never reads/writes the queue, so it succeeds and
/// the row is gone with NO durable intent → RED (row survived is the
/// control; the raw corrupt bytes preserved).
#[test]
fn corrupt_queue_aborts_purge_with_audio_intent_and_recovers() {
    let db = Database::open_in_memory().unwrap();
    let conn = db.conn().unwrap();
    let rec = seed(&conn, "c1-badq.wav", PathBuf::from("/audio/c1-badq.wav"));
    tombstone_aged(&conn, rec.id, 40);
    seed_chunks(&conn, &rec.id.to_string(), 1);
    conn.execute(
        "INSERT OR REPLACE INTO sync_state (key, value)
         VALUES ('pending_file_removals', '{not json')",
        [],
    )
    .unwrap();

    let result = RecordingsRepo::purge_soft_deleted_older_than_with_ledger(
        &conn,
        &[rec.id],
        30,
        chrono::Utc::now(),
    );
    assert!(
        result.is_err(),
        "required durable intent must fail the whole purge on a corrupt queue"
    );
    assert!(
        !row_gone(&conn, rec.id),
        "row rolled back with the queue fault"
    );
    assert_eq!(
        chunk_count(&conn, &rec.id.to_string()),
        1,
        "chunks rolled back"
    );
    assert_eq!(ledger_count(&conn, rec.id), 0);
    let raw: String = conn
        .query_row(
            "SELECT value FROM sync_state WHERE key = 'pending_file_removals'",
            [],
            |r| r.get(0),
        )
        .expect("queue row survives");
    assert_eq!(raw, "{not json", "corrupt queue preserved byte-for-byte");

    // Same-process recovery: repair the queue, retry the SAME connection.
    ContentSyncRepo::set_pending_file_removals(&conn, &[]).unwrap();
    let purged = RecordingsRepo::purge_soft_deleted_older_than_with_ledger(
        &conn,
        &[rec.id],
        30,
        chrono::Utc::now(),
    )
    .expect("retry succeeds after the queue is repaired");
    assert_eq!(purged, vec![rec.id]);
    assert!(row_gone(&conn, rec.id));
    assert_eq!(queue(&conn), vec!["/audio/c1-badq.wav".to_string()]);
    assert_fts_healthy(&conn);
}

/// No-audio true no-op must NOT parse an unrelated corrupt queue: an empty
/// binding needs no cleanup intent, so the purge succeeds and the corrupt
/// queue is left byte-identical (existing semantic preserved).
#[test]
fn no_audio_purge_succeeds_without_touching_unrelated_corrupt_queue() {
    let db = Database::open_in_memory().unwrap();
    let conn = db.conn().unwrap();
    let rec = seed(
        &conn,
        "c1-noaudio.wav",
        PathBuf::from("/audio/placeholder.wav"),
    );
    // Empty the binding the way the row's NULL/empty path reads (a synced
    // recording awaiting its audio fetch has no local path).
    conn.execute(
        "UPDATE recordings SET audio_path = '' WHERE id = ?1",
        [rec.id.to_string()],
    )
    .unwrap();
    tombstone_aged(&conn, rec.id, 40);
    conn.execute(
        "INSERT OR REPLACE INTO sync_state (key, value)
         VALUES ('pending_file_removals', '{also not json')",
        [],
    )
    .unwrap();

    let purged = RecordingsRepo::purge_soft_deleted_older_than_with_ledger(
        &conn,
        &[rec.id],
        30,
        chrono::Utc::now(),
    )
    .expect("no-audio purge needs no queue read");
    assert_eq!(purged, vec![rec.id]);
    assert!(row_gone(&conn, rec.id));
    let raw: String = conn
        .query_row(
            "SELECT value FROM sync_state WHERE key = 'pending_file_removals'",
            [],
            |r| r.get(0),
        )
        .expect("queue row survives");
    assert_eq!(raw, "{also not json", "unrelated corrupt queue untouched");
    assert_fts_healthy(&conn);
}

// -------------------------------------------------------------------------
// L2 — duplicate ids / replay / eligibility surface
// -------------------------------------------------------------------------

#[test]
fn duplicate_ids_and_replay_are_idempotent() {
    let db = Database::open_in_memory().unwrap();
    let conn = db.conn().unwrap();
    let rec = seed(&conn, "c1-dup.wav", PathBuf::from("/audio/c1-dup.wav"));
    tombstone_aged(&conn, rec.id, 40);
    seed_chunks(&conn, &rec.id.to_string(), 1);

    // One durable intent and one ledger row even with the id passed twice.
    let purged = RecordingsRepo::purge_soft_deleted_with_ledger(&conn, &[rec.id, rec.id]).unwrap();
    assert_eq!(purged, vec![rec.id], "duplicate input reports once");
    assert!(row_gone(&conn, rec.id));
    assert_eq!(
        queue(&conn),
        vec!["/audio/c1-dup.wav".to_string()],
        "one queue entry"
    );
    assert_eq!(ledger_count(&conn, rec.id), 1, "one ledger row");

    // Replay on the already-purged id is a harmless no-op.
    let again = RecordingsRepo::purge_soft_deleted_with_ledger(&conn, &[rec.id]).unwrap();
    assert!(again.is_empty(), "replay reports nothing");
    assert_eq!(
        queue(&conn),
        vec!["/audio/c1-dup.wav".to_string()],
        "no duplicate intent"
    );
    assert_fts_healthy(&conn);
}

#[test]
fn eligibility_guards_preserved_across_all_four_apis() {
    let db = Database::open_in_memory().unwrap();
    let conn = db.conn().unwrap();
    let now = chrono::Utc::now();

    // visible row: never purged by any API.
    let visible = seed(&conn, "c1-vis.wav", PathBuf::from("/audio/c1-vis.wav"));
    // fresh tombstone (1 day): age API skips; explicit APIs purge.
    let fresh = seed(&conn, "c1-fresh.wav", PathBuf::from("/audio/c1-fresh.wav"));
    tombstone_aged(&conn, fresh.id, 1);
    // encryption-pending tombstone (40 days): every API skips; the
    // snapshot REPORTS it as protected only when the reviewed preview
    // captured it before the mid-encryption flag landed.
    let enc = seed(&conn, "c1-enc.wav", PathBuf::from("/audio/c1-enc.wav"));
    tombstone_aged(&conn, enc.id, 40);
    seed_chunks(&conn, &enc.id.to_string(), 1);

    // Preview BEFORE the flag: fresh + enc are both reviewed candidates.
    let (snapshot, protected_preview) = RecordingsRepo::list_soft_deleted_snapshot(&conn).unwrap();
    assert_eq!(protected_preview, 0, "no protectable rows at preview");
    assert_eq!(snapshot.len(), 2, "fresh + enc are candidates");

    // Mid-encryption lands after the preview — re-index FTS first because
    // the trashed row was de-indexed, and the UPDATE trigger on
    // encryption_pending would corrupt FTS otherwise.
    reindex_fts_for_trashed(&conn, enc.id);
    conn.execute(
        "UPDATE recordings SET encryption_pending = 1 WHERE id = ?1",
        [enc.id.to_string()],
    )
    .unwrap();
    // De-index from FTS again: a trashed row should not be in the index.
    conn.execute(
        "INSERT INTO recordings_fts(recordings_fts, rowid, id, filename, transcript, soap_note, referral, letter, patient_name)
         SELECT 'delete', rowid, id, filename, transcript, soap_note, referral, letter, patient_name
         FROM recordings WHERE id = ?1",
        [enc.id.to_string()],
    )
    .unwrap();

    // …so the exact-set purge protects the encrypting row and purges only
    // the still-valid fresh tombstone.
    let outcome =
        RecordingsRepo::purge_soft_deleted_snapshot_with_ledger(&conn, &snapshot).unwrap();
    assert_eq!(
        outcome.protected,
        vec![enc.id],
        "snapshot protects the encrypting row (reviewed identity matched)"
    );
    assert!(outcome.changed.is_empty());
    assert_eq!(
        outcome.purged.iter().map(|(id, _)| *id).collect::<Vec<_>>(),
        vec![fresh.id],
        "only the fresh tombstone purges"
    );
    assert!(row_gone(&conn, fresh.id));
    assert!(!row_gone(&conn, enc.id), "encrypting row survives");
    assert_eq!(
        chunk_count(&conn, &enc.id.to_string()),
        1,
        "kept row keeps chunks"
    );
    assert_eq!(
        queue(&conn),
        vec!["/audio/c1-fresh.wav".to_string()],
        "intent only for the actually purged row"
    );
    assert!(ledger_count(&conn, fresh.id) == 1);
    assert!(ledger_count(&conn, enc.id) == 0);

    // Age purge feeds ALL ids: visible, already-purged fresh, encrypting —
    // nothing more is eligible.
    let all_ids = vec![visible.id, fresh.id, enc.id];
    let purged =
        RecordingsRepo::purge_soft_deleted_older_than_with_ledger(&conn, &all_ids, 30, now)
            .unwrap();
    assert_eq!(
        purged,
        Vec::<Uuid>::new(),
        "age purge skips visible, fresh (gone) and encrypting rows"
    );

    // Explicit purge is also guarded against encryption-pending rows.
    let purged = RecordingsRepo::purge_soft_deleted(&conn, &[enc.id]).unwrap();
    assert!(
        purged.is_empty(),
        "explicit purge also skips encryption-pending"
    );
    assert_eq!(
        chunk_count(&conn, &enc.id.to_string()),
        1,
        "kept row keeps chunks"
    );
    assert!(ledger_count(&conn, enc.id) == 0);
    // The visible row must be in FTS (visible rows are indexed).
    let visible_fts: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM recordings_fts f
              JOIN recordings r ON r.rowid = f.rowid
             WHERE r.id = ?1",
            [visible.id.to_string()],
            |r| r.get(0),
        )
        .expect("visible FTS check");
    assert_eq!(visible_fts, 1, "visible row must be in FTS");
}

#[test]
fn age_cutoff_and_future_trash_respected() {
    let db = Database::open_in_memory().unwrap();
    let conn = db.conn().unwrap();
    let future = seed(
        &conn,
        "c1-future.wav",
        PathBuf::from("/audio/c1-future.wav"),
    );
    // Future-dated tombstone: never older than any cutoff.
    soft_delete_at(
        &conn,
        future.id,
        &(chrono::Utc::now() + chrono::TimeDelta::days(1)).to_rfc3339(),
    );
    let purged = RecordingsRepo::purge_soft_deleted_older_than_with_ledger(
        &conn,
        &[future.id],
        30,
        chrono::Utc::now(),
    )
    .unwrap();
    assert!(purged.is_empty(), "future tombstone never age-eligible");
    assert!(!row_gone(&conn, future.id));

    // The manual snapshot contract explicitly covers fresh/future trash.
    let (snapshot, _) = RecordingsRepo::list_soft_deleted_snapshot(&conn).unwrap();
    let outcome =
        RecordingsRepo::purge_soft_deleted_snapshot_with_ledger(&conn, &snapshot).unwrap();
    assert_eq!(
        outcome.purged.len(),
        1,
        "manual purge covers future-dated trash"
    );
    assert!(row_gone(&conn, future.id));
    assert_eq!(queue(&conn), vec!["/audio/c1-future.wav".to_string()]);
    assert_fts_healthy(&conn);
}

#[test]
fn current_binding_captured_not_stale() {
    // L4 (DB-layer half): the binding read inside the transaction follows a
    // mid-listing rebind, and the OLD path is never enqueued.
    let db = Database::open_in_memory().unwrap();
    let conn = db.conn().unwrap();
    let rec = seed(&conn, "c1-rebind.wav", PathBuf::from("/audio/old-path.wav"));
    tombstone_aged(&conn, rec.id, 40);
    seed_chunks(&conn, &rec.id.to_string(), 1);

    // The listing happens first (stale path baked in)…
    let stale_listing =
        RecordingsRepo::list_soft_deleted_older_than(&conn, 30, chrono::Utc::now()).unwrap();
    assert_eq!(stale_listing[0].1, "/audio/old-path.wav");

    // …then the sync producer rebinds the row to a NEW audio file (the
    // production update path — `UPDATE recordings SET audio_path`).
    // Re-index FTS first because the trashed row was de-indexed, and the
    // UPDATE trigger on audio_path would corrupt FTS otherwise.
    reindex_fts_for_trashed(&conn, rec.id);
    conn.execute(
        "UPDATE recordings SET audio_path = ?1 WHERE id = ?2",
        rusqlite::params!["/audio/new-path.wav", rec.id.to_string()],
    )
    .unwrap();

    // ONLY the ids of the stale listing are offered; the transaction must
    // consume the CURRENT committed binding, never the stale path.
    let ids: Vec<Uuid> = stale_listing.iter().map(|(id, _)| *id).collect();
    let purged = RecordingsRepo::purge_soft_deleted_older_than_with_ledger(
        &conn,
        &ids,
        30,
        chrono::Utc::now(),
    )
    .unwrap();
    assert_eq!(purged, vec![rec.id]);
    assert!(row_gone(&conn, rec.id));
    assert_eq!(
        queue(&conn),
        vec!["/audio/new-path.wav".to_string()],
        "CURRENT binding enqueued, stale listing path never used"
    );
    assert_eq!(
        chunk_count(&conn, &rec.id.to_string()),
        0,
        "chunks follow the row"
    );
    assert_fts_healthy(&conn);
}

/// Snapshot exact-identity: a rebind AFTER the preview changes nothing in
/// the delete set; the row's CURRENT path is what gets durable intent
/// (existing manual contract, asserted through the repo layer).
#[test]
fn snapshot_identity_and_current_binding_still_hold() {
    let db = Database::open_in_memory().unwrap();
    let conn = db.conn().unwrap();
    let rec = seed(&conn, "c1-snap2.wav", PathBuf::from("/audio/snap-old.wav"));
    tombstone_aged(&conn, rec.id, 40);
    let (snapshot, _) = RecordingsRepo::list_soft_deleted_snapshot(&conn).unwrap();
    // Re-index FTS before the audio_path UPDATE so the FTS trigger doesn't
    // corrupt the index on a de-indexed trashed row.
    reindex_fts_for_trashed(&conn, rec.id);
    conn.execute(
        "UPDATE recordings SET audio_path = '/audio/snap-new.wav' WHERE id = ?1",
        [rec.id.to_string()],
    )
    .unwrap();

    let outcome =
        RecordingsRepo::purge_soft_deleted_snapshot_with_ledger(&conn, &snapshot).unwrap();
    assert_eq!(outcome.purged.len(), 1);
    assert_eq!(
        outcome.purged[0].1, "/audio/snap-new.wav",
        "in-tx binding wins"
    );
    assert_eq!(queue(&conn), vec!["/audio/snap-new.wav".to_string()]);
    assert_eq!(
        outcome
            .cleanup_enqueued
            .iter()
            .map(|i| i.path.as_str())
            .collect::<Vec<_>>(),
        vec!["/audio/snap-new.wav"]
    );
}

// -------------------------------------------------------------------------
// L5 — durable-after-commit interruption (crash-window on an ENCRYPTED DB)
// -------------------------------------------------------------------------

/// The transaction COMMITS (row/history/chunks/ledger/intent all durable);
/// cleanup never runs (simulated crash before the unlink). Reopening the
/// encrypted fixture proves every intended path is durable and no rows or
/// chunks were left erroneously; the C1-conservative retry then completes
/// the same-file work. Baseline RED: the age API commits with NO durable
/// intent, so the reopened queue is empty.
#[test]
fn age_purge_intent_survives_reopen_after_commit_before_cleanup() {
    let tmp = tempfile::tempdir().unwrap();
    let db_path = tmp.path().join("c1-enc.db");
    let audio = tmp.path().join("c1-crash.wav");
    std::fs::write(&audio, b"RIFF synthetic").unwrap();
    let key = [0x6bu8; 32];
    let rec = {
        let db = Database::open(&db_path, Some(key)).unwrap();
        let conn = db.conn().unwrap();
        let rec = seed(&conn, "c1-crash.wav", audio.clone());
        tombstone_aged(&conn, rec.id, 40);
        seed_chunks(&conn, &rec.id.to_string(), 2);
        // The production transaction only — commit with intent; NO cleanup
        // (the process "dies" before the unlink).
        let purged = RecordingsRepo::purge_soft_deleted_older_than_with_ledger(
            &conn,
            &[rec.id],
            30,
            chrono::Utc::now(),
        )
        .unwrap();
        assert_eq!(purged, vec![rec.id]);
        rec
    };

    {
        let db = Database::open(&db_path, Some(key)).unwrap();
        let conn = db.conn().unwrap();
        assert!(row_gone(&conn, rec.id), "committed row stays deleted");
        assert_eq!(chunk_count(&conn, &rec.id.to_string()), 0, "no chunks left");
        assert!(audio.exists(), "file still on disk — cleanup never ran");
        assert_eq!(
            queue(&conn),
            vec![audio.to_string_lossy().into_owned()],
            "durable intent survived the restart"
        );
        // C1-conservative completion: retry work is exactly the intent.
        ContentSyncRepo::update_pending_file_removals(&conn, |q| {
            q.retain(|p| p.path != audio.to_string_lossy().into_owned());
            Ok(())
        })
        .unwrap();
        assert!(
            queue(&conn).is_empty(),
            "intent acknowledged after completion"
        );
    }
}
