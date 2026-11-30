//! Stage10 C2 (DB-02 continuation) — N3 ACTUAL purge-transaction COMMIT
//! faults and N2 pre-cascade generation/authorized-evidence capture.
//!
//! N3 is deliberately NOT a pre-commit statement abort (that is covered in
//! `purge_db02_c1.rs` chunk/queue fault tests) and NOT the queue-RMW
//! commit failure (covered in `content_sync.rs`): a rusqlite `commit_hook`
//! converts the REAL `tx.commit()` of the purge transaction into a
//! ROLLBACK after every earlier statement SUCCEEDED, exercising the
//! shared body classes — the UUID-return wrapper, the age cutoff core,
//! and the snapshot identity API.
//!
//! N2 proves the four public DB-only purge APIs (no filesystem/keychain
//! IO) capture the CURRENT B binding generation and, when the B row was
//! FINALIZED with verified ciphertext evidence, the authorized
//! publication bytes BEFORE the destructive cascade deletes the evidence
//! row — so the durable intent outlives the row with its authority.
//!
//! **HIPAA note:** synthetic fixtures, ids/counts only — no real pages.

use std::path::PathBuf;

use medical_core::types::recording::Recording;
use medical_db::Database;
use medical_db::content_sync::ContentSyncRepo;
use medical_db::recordings::RecordingsRepo;
use uuid::Uuid;

const CT_SHA: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
const CT_LEN: i64 = 2049;

fn seed(conn: &rusqlite::Connection, filename: &str, audio: PathBuf) -> Recording {
    let mut rec = Recording::new(filename, audio);
    rec.created_at = chrono::Utc::now() - chrono::TimeDelta::days(100);
    RecordingsRepo::insert(conn, &rec).expect("seed");
    rec
}

fn tombstone_aged(conn: &rusqlite::Connection, id: Uuid, days: i64) {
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
    .expect("backdate");
    tx.execute(
        "INSERT INTO recordings_fts(recordings_fts, rowid, id, filename, transcript, soap_note, referral, letter, patient_name)
         SELECT 'delete', rowid, id, filename, transcript, soap_note, referral, letter, patient_name
         FROM recordings WHERE id = ?1",
        [id.to_string()],
    )
    .expect("de-index");
    tx.commit().expect("commit backdate");
}

/// Seed a B audio-artifact state row for a recording. `finalized` writes
/// `lifecycle = FINALIZED` plus the verified ciphertext evidence columns
/// (the shape only the verified finalize path produces).
fn seed_b_row(conn: &rusqlite::Connection, id: Uuid, finalized: bool) -> String {
    let generation = format!("gen-{id}");
    conn.execute(
        "INSERT INTO audio_artifact_state
           (recording_id, obligation, placement, lifecycle, generation,
            evidence_category, ciphertext_sha256, ciphertext_len)
         VALUES (?1, 'REQUIRED', 'REQUIRED_HERE', ?2, ?3, 'local_capture', ?4, ?5)",
        rusqlite::params![
            id.to_string(),
            if finalized { "FINALIZED" } else { "PENDING" },
            generation,
            if finalized { Some(CT_SHA) } else { None },
            if finalized { Some(CT_LEN) } else { None },
        ],
    )
    .expect("seed B row");
    generation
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

fn b_row_gone(conn: &rusqlite::Connection, id: Uuid) -> bool {
    conn.query_row(
        "SELECT COUNT(*) FROM audio_artifact_state WHERE recording_id = ?1",
        [id.to_string()],
        |r| r.get::<_, i64>(0),
    )
    .expect("count B")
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

fn chunk_count(conn: &rusqlite::Connection, doc: &str) -> i64 {
    conn.query_row(
        "SELECT COUNT(*) FROM document_chunks WHERE document_id = ?1",
        [doc.to_string()],
        |r| r.get(0),
    )
    .expect("count chunks")
}

fn queue_paths(conn: &rusqlite::Connection) -> Vec<String> {
    ContentSyncRepo::get_pending_file_removals(conn)
        .expect("queue")
        .into_iter()
        .map(|i| i.path)
        .collect()
}

/// Is the recording's row currently present in the FTS index (by fts
/// rowid)? Used for before/after STATE-EQUALITY around a rolled-back
/// commit — a stronger rollback assertion than any health opinion.
fn fts_indexed(conn: &rusqlite::Connection, id: Uuid) -> i64 {
    conn.query_row(
        "SELECT COUNT(*) FROM recordings_fts f JOIN recordings r ON f.rowid = r.rowid WHERE r.id = ?1",
        [id.to_string()],
        |r| r.get(0),
    )
    .expect("fts indexed count")
}

fn assert_fts_healthy(conn: &rusqlite::Connection) {
    let broken: i64 = conn
        .query_row(
            "SELECT (SELECT COUNT(*) FROM recordings r
                       LEFT JOIN recordings_fts f ON f.rowid = r.rowid
                      WHERE r.deleted_at IS NULL AND f.rowid IS NULL)
                  + (SELECT COUNT(*) FROM recordings r
                       JOIN recordings_fts f ON f.rowid = r.rowid
                      WHERE r.deleted_at IS NOT NULL)",
            [],
            |r| r.get(0),
        )
        .expect("fts health");
    assert_eq!(broken, 0, "recordings FTS index inconsistent");
}

// -------------------------------------------------------------------------
// N3 — the REAL purge tx.commit() fault (one-shot commit hook)
// -------------------------------------------------------------------------

/// One-shot commit hook: fails the NEXT `COMMIT` on this connection (the
/// actual `tx.commit()` of the purge — every earlier statement succeeded),
/// then disarms itself so the SAME connection's retry commits.
struct OneShotCommitFault {
    armed: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl OneShotCommitFault {
    fn install(conn: &mut rusqlite::Connection) -> Self {
        let armed = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
        let flag = armed.clone();
        // rusqlite 0.42: commit_hook takes &mut self and reports failure.
        conn.commit_hook(Some(Box::new(move || {
            flag.swap(false, std::sync::atomic::Ordering::SeqCst)
        })))
        .expect("install one-shot commit hook");
        Self { armed }
    }

    fn spent(&self) -> bool {
        !self.armed.load(std::sync::atomic::Ordering::SeqCst)
    }
}

/// N3: a fault AT `tx.commit()` of the purge transaction rolls back the
/// COMPLETE logical operation — row, FTS de-index, chunks, B state,
/// ledger, queue — with ZERO file mutation (the bound audio file is
/// untouched), and the SAME connection then completes a successful retry
/// whose durable intent carries the captured generation + authorized
/// evidence. Exercised for all three shared-body classes.
#[test]
fn n3_commit_fault_rolls_back_everything_and_same_connection_recovers() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let db = Database::open_in_memory().expect("db");

    // ── Class 1: UUID-return wrapper (`purge_soft_deleted_with_ledger`).
    {
        let audio = tmp.path().join("n3-uuid.wav");
        std::fs::write(&audio, b"RIFF n3 uuid").expect("write audio");
        let mut conn = db.conn().expect("conn");
        let rec = seed(&conn, "n3-uuid.wav", audio.clone());
        tombstone_aged(&conn, rec.id, 40);
        let generation = seed_b_row(&conn, rec.id, true);
        seed_chunks(&conn, &rec.id.to_string(), 2);
        let before_queue = queue_paths(&conn);
        let before_fts = fts_indexed(&conn, rec.id);

        let fault = OneShotCommitFault::install(&mut conn);
        let result = RecordingsRepo::purge_soft_deleted_with_ledger(&conn, &[rec.id]);
        assert!(result.is_err(), "commit fault must fail the purge");
        assert!(fault.spent(), "the hook fired at the REAL tx.commit()");
        // Full logical rollback.
        assert!(!row_gone(&conn, rec.id), "row rolled back");
        assert!(!b_row_gone(&conn, rec.id), "B state rolled back");
        assert_eq!(
            chunk_count(&conn, &rec.id.to_string()),
            2,
            "chunks rolled back"
        );
        assert_eq!(ledger_count(&conn, rec.id), 0, "no ledger without commit");
        assert_eq!(queue_paths(&conn), before_queue, "queue rolled back");
        assert_eq!(
            fts_indexed(&conn, rec.id),
            before_fts,
            "FTS index state identical to pre-transaction bytes"
        );
        // ZERO file mutation.
        assert!(audio.exists(), "the bound file was never touched");
        let bytes = std::fs::read(&audio).expect("read back");
        assert_eq!(bytes, b"RIFF n3 uuid", "file bytes unchanged");

        // SAME-connection retry succeeds (hook disarmed).
        let purged =
            RecordingsRepo::purge_soft_deleted_with_ledger(&conn, &[rec.id]).expect("retry");
        assert_eq!(purged, vec![rec.id]);
        assert!(row_gone(&conn, rec.id));
        assert_eq!(
            queue_paths(&conn),
            vec![audio.to_string_lossy().into_owned()]
        );
        let intent = ContentSyncRepo::get_pending_file_removals(&conn).expect("queue")[0].clone();
        assert_eq!(intent.generation.as_deref(), Some(generation.as_str()));
        let evidence = intent
            .authorized_evidence
            .expect("authorized evidence captured");
        assert_eq!(evidence.content_sha256, CT_SHA);
        assert_eq!(evidence.content_len, CT_LEN as u64);
        assert_fts_healthy(&conn);
    }

    // ── Class 2: age-cutoff core (`purge_soft_deleted_older_than_with_ledger`).
    {
        let audio = tmp.path().join("n3-age.wav");
        std::fs::write(&audio, b"RIFF n3 age").expect("write audio");
        let mut conn = db.conn().expect("conn");
        let rec = seed(&conn, "n3-age.wav", audio.clone());
        tombstone_aged(&conn, rec.id, 40);
        seed_b_row(&conn, rec.id, true);
        let before_queue = queue_paths(&conn);
        let before_fts = fts_indexed(&conn, rec.id);

        let fault = OneShotCommitFault::install(&mut conn);
        let result = RecordingsRepo::purge_soft_deleted_older_than_with_ledger(
            &conn,
            &[rec.id],
            30,
            chrono::Utc::now(),
        );
        assert!(result.is_err(), "commit fault must fail the purge");
        assert!(fault.spent(), "hook fired at the REAL tx.commit()");
        assert!(!row_gone(&conn, rec.id), "row rolled back");
        assert_eq!(ledger_count(&conn, rec.id), 0, "no ledger without commit");
        assert_eq!(queue_paths(&conn), before_queue, "queue rolled back");
        assert_eq!(
            fts_indexed(&conn, rec.id),
            before_fts,
            "FTS state rolled back"
        );
        assert!(audio.exists(), "zero file mutation");

        RecordingsRepo::purge_soft_deleted_older_than_with_ledger(
            &conn,
            &[rec.id],
            30,
            chrono::Utc::now(),
        )
        .expect("same-connection retry succeeds");
        assert!(row_gone(&conn, rec.id));
    }

    // ── Class 3: snapshot identity API (`purge_soft_deleted_snapshot_with_ledger`).
    {
        let audio = tmp.path().join("n3-snap.wav");
        std::fs::write(&audio, b"RIFF n3 snap").expect("write audio");
        let mut conn = db.conn().expect("conn");
        let rec = seed(&conn, "n3-snap.wav", audio.clone());
        RecordingsRepo::soft_delete(&conn, &rec.id).expect("soft delete");
        let deleted_at = conn
            .query_row(
                "SELECT deleted_at FROM recordings WHERE id = ?1",
                [rec.id.to_string()],
                |r| r.get::<_, String>(0),
            )
            .expect("deleted_at");
        let (snapshot, _) = RecordingsRepo::list_soft_deleted_snapshot(&conn).expect("snapshot");
        assert_eq!(snapshot.len(), 1);
        assert_eq!(snapshot[0].deleted_at, deleted_at);
        let before_queue = queue_paths(&conn);
        let before_fts = fts_indexed(&conn, rec.id);

        let fault = OneShotCommitFault::install(&mut conn);
        let result = RecordingsRepo::purge_soft_deleted_snapshot_with_ledger(&conn, &snapshot);
        assert!(result.is_err(), "commit fault must fail the purge");
        assert!(fault.spent(), "hook fired at the REAL tx.commit()");
        assert!(!row_gone(&conn, rec.id), "row rolled back");
        assert_eq!(ledger_count(&conn, rec.id), 0, "no ledger without commit");
        assert_eq!(queue_paths(&conn), before_queue, "queue rolled back");
        assert_eq!(
            fts_indexed(&conn, rec.id),
            before_fts,
            "FTS state rolled back"
        );
        assert!(audio.exists(), "zero file mutation");

        let outcome = RecordingsRepo::purge_soft_deleted_snapshot_with_ledger(&conn, &snapshot)
            .expect("same-connection retry succeeds");
        assert_eq!(outcome.purged.len(), 1);
        assert!(row_gone(&conn, rec.id));
    }
}

// -------------------------------------------------------------------------
// N2 — pre-cascade generation + authorized-evidence capture, all four APIs
// -------------------------------------------------------------------------

/// The four public DB-only purge APIs capture the CURRENT B generation and
/// the FINALIZED authorized ciphertext evidence BEFORE the cascade deletes
/// the evidence row — with no filesystem or keychain IO whatsoever.
#[test]
fn n2_generation_and_finalized_evidence_captured_by_all_four_apis() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let db = Database::open_in_memory().expect("db");
    let conn = db.conn().expect("conn");

    // Four aged, trashed, FINALIZED rows — one per public API.
    let mut recs = Vec::new();
    for name in ["n2-a.wav", "n2-b.wav", "n2-c.wav", "n2-d.wav"] {
        let rec = seed(&conn, name, tmp.path().join(name));
        tombstone_aged(&conn, rec.id, 40);
        seed_b_row(&conn, rec.id, true);
        recs.push(rec);
    }

    // API 1: plain UUID wrapper (no ledger).
    RecordingsRepo::purge_soft_deleted(&conn, &[recs[0].id]).expect("api 1");
    // API 2: UUID wrapper + ledger.
    RecordingsRepo::purge_soft_deleted_with_ledger(&conn, &[recs[1].id]).expect("api 2");
    // API 3: age cutoff + ledger.
    RecordingsRepo::purge_soft_deleted_older_than_with_ledger(
        &conn,
        &[recs[2].id],
        30,
        chrono::Utc::now(),
    )
    .expect("api 3");
    // API 4: exact-set snapshot identity + ledger.
    let (snapshot, _) = RecordingsRepo::list_soft_deleted_snapshot(&conn).expect("snapshot");
    assert_eq!(snapshot.len(), 1, "only api-4's row remains trashed");
    assert_eq!(snapshot[0].id, recs[3].id);
    RecordingsRepo::purge_soft_deleted_snapshot_with_ledger(&conn, &snapshot).expect("api 4");

    let queue = ContentSyncRepo::get_pending_file_removals(&conn).expect("queue");
    assert_eq!(queue.len(), 4, "one durable intent per purged row");
    for intent in &queue {
        assert!(
            intent.generation.is_some(),
            "generation captured pre-cascade"
        );
        let evidence = intent
            .authorized_evidence
            .as_ref()
            .expect("FINALIZED evidence captured pre-cascade");
        assert_eq!(evidence.content_sha256, CT_SHA);
        assert_eq!(evidence.content_len, CT_LEN as u64);
        assert_eq!(
            evidence.crypto_kind,
            medical_db::cleanup_intent::CryptoKind::FinalizedAead
        );
        // DB-only API: an explicit UNBOUND target — no destructive
        // authority beyond the authorized evidence for later verification.
        assert_eq!(
            intent.target,
            medical_db::cleanup_intent::CleanupTarget::Unbound
        );
    }
}

/// Non-FINALIZED (or missing) B evidence yields a PLAIN unbound intent:
/// no authority is invented (UNKNOWN is UNKNOWN).
#[test]
fn n2_pending_or_missing_evidence_yields_plain_unbound() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let db = Database::open_in_memory().expect("db");
    let conn = db.conn().expect("conn");

    let pending = seed(&conn, "n2-p.wav", tmp.path().join("n2-p.wav"));
    tombstone_aged(&conn, pending.id, 40);
    seed_b_row(&conn, pending.id, false); // PENDING — evidence UNKNOWN
    let no_state = seed(&conn, "n2-n.wav", tmp.path().join("n2-n.wav"));
    tombstone_aged(&conn, no_state.id, 40); // no B row at all

    RecordingsRepo::purge_soft_deleted_with_ledger(&conn, &[pending.id, no_state.id])
        .expect("purge");

    let queue = ContentSyncRepo::get_pending_file_removals(&conn).expect("queue");
    assert_eq!(queue.len(), 2);
    for intent in &queue {
        assert_eq!(
            intent.target,
            medical_db::cleanup_intent::CleanupTarget::Unbound
        );
        assert!(
            intent.authorized_evidence.is_none(),
            "no authority invented for PENDING/missing evidence"
        );
    }
}

/// A qualified adapter proof whose binding was superseded (different
/// current generation) is REFUSED — the row gets an unbound intent, never
/// stale file authority.
#[test]
fn n2_stale_qualified_proof_refused_to_unbound() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let db = Database::open_in_memory().expect("db");
    let conn = db.conn().expect("conn");

    let rec = seed(&conn, "n2-stale.wav", tmp.path().join("n2-stale.wav"));
    tombstone_aged(&conn, rec.id, 40);
    seed_b_row(&conn, rec.id, true);
    let (snapshot, _) = RecordingsRepo::list_soft_deleted_snapshot(&conn).expect("snapshot");

    // A "proof" observed at a DIFFERENT generation (superseded binding):
    // the transaction must refuse to bind it to file authority.
    let stale_proof = medical_db::cleanup_intent::PreparedCleanupProof {
        recording_id: rec.id,
        path: tmp
            .path()
            .join("n2-stale.wav")
            .to_string_lossy()
            .into_owned(),
        generation: Some("gen-superseded".to_string()),
        target: medical_db::cleanup_intent::CleanupTarget::File(
            medical_db::cleanup_intent::FileTarget {
                canonical_parent: tmp.path().to_string_lossy().into_owned(),
                entry_name: "n2-stale.wav".to_string(),
                platform: medical_db::cleanup_intent::FilePlatform::Unix,
                volume_id: "1".to_string(),
                file_id: "2".to_string(),
                content_sha256: "a".repeat(64),
                content_len: 1,
                crypto_kind: medical_db::cleanup_intent::CryptoKind::FinalizedAead,
            },
        ),
    };
    let outcome = RecordingsRepo::purge_soft_deleted_snapshot_with_ledger_qualified(
        &conn,
        &snapshot,
        &[stale_proof],
    )
    .expect("purge still commits");
    assert_eq!(outcome.purged.len(), 1);
    let intent = ContentSyncRepo::get_pending_file_removals(&conn).expect("queue")[0].clone();
    assert_eq!(
        intent.target,
        medical_db::cleanup_intent::CleanupTarget::Unbound,
        "stale proof refused — no file authority"
    );
}
