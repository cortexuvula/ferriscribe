//! Stage08 C1 — the age-qualified richer adapter
//! (`RecordingsRepo::purge_soft_deleted_older_than_with_ledger_outcome`).
//!
//! Candidates only (the adapter does not exist on the Stage07 baseline;
//! baseline RED comes from `purge_db02_c1.rs`, which is baseline-runnable).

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

fn tombstone_aged(conn: &rusqlite::Connection, id: Uuid, days: i64) {
    let deleted = (chrono::Utc::now() - chrono::TimeDelta::days(days)).to_rfc3339();
    conn.execute(
        "UPDATE recordings SET deleted_at = ?1 WHERE id = ?2",
        rusqlite::params![deleted, id.to_string()],
    )
    .expect("trash");
}

fn row_gone(conn: &rusqlite::Connection, id: Uuid) -> bool {
    conn.query_row(
        "SELECT COUNT(*) FROM recordings WHERE id = ?1",
        [id.to_string()],
        |r| r.get::<_, i64>(0),
    )
    .expect("count")
        == 0
}

#[test]
fn age_outcome_adapter_returns_current_pairs_intent_and_empty_distinctions() {
    let db = Database::open_in_memory().unwrap();
    let conn = db.conn().unwrap();
    let a = seed(&conn, "c1o-a.wav", PathBuf::from("/audio/c1o-a.wav"));
    let b = seed(&conn, "c1o-b.wav", PathBuf::from("/audio/c1o-b.wav"));
    tombstone_aged(&conn, a.id, 40);
    tombstone_aged(&conn, b.id, 40);

    let outcome = RecordingsRepo::purge_soft_deleted_older_than_with_ledger_outcome(
        &conn,
        &[a.id, b.id],
        30,
        chrono::Utc::now(),
    )
    .unwrap();

    assert_eq!(
        outcome.purged,
        vec![
            (a.id, "/audio/c1o-a.wav".to_string()),
            (b.id, "/audio/c1o-b.wav".to_string())
        ],
        "CURRENT committed pairs, input order"
    );
    assert_eq!(
        outcome
            .cleanup_enqueued
            .iter()
            .map(|i| i.path.as_str())
            .collect::<Vec<_>>(),
        vec!["/audio/c1o-a.wav", "/audio/c1o-b.wav"],
        "durable intent reported"
    );
    assert!(
        outcome
            .cleanup_enqueued
            .iter()
            .all(|i| matches!(i.target, medical_db::cleanup_intent::CleanupTarget::Unbound)),
        "DB-only adapter enqueues explicit unbound intents (no FS IO)"
    );
    assert!(
        outcome.protected.is_empty() && outcome.changed.is_empty(),
        "protected/changed are snapshot-contract distinctions; the age API has none"
    );
    assert!(row_gone(&conn, a.id) && row_gone(&conn, b.id));
    let queue = ContentSyncRepo::get_pending_file_removals(&conn).unwrap();
    assert_eq!(queue.len(), 2, "all intended paths durable");
}

#[test]
fn age_outcome_prequeued_intent_reported_immediately_not_duplicated() {
    let db = Database::open_in_memory().unwrap();
    let conn = db.conn().unwrap();
    let rec = seed(&conn, "c1o-pq.wav", PathBuf::from("/audio/c1o-pq.wav"));
    tombstone_aged(&conn, rec.id, 40);
    // A prior purge's crash window already queued the same path (plus an
    // unrelated leftover): the outcome must still report the intended path
    // as immediate work and never duplicate the durable queue entry.
    // Seed the prior crash window as a LEGACY path array (raw bytes):
    // the typed reader must see both as unbound intents, and the purge
    // transaction upgrades the queue while preserving every obligation.
    conn.execute(
        "INSERT OR REPLACE INTO sync_state (key, value) VALUES ('pending_file_removals', ?1)",
        [r#"["/audio/c1o-pq.wav","/unrelated/leftover.enc"]"#],
    )
    .unwrap();

    let outcome = RecordingsRepo::purge_soft_deleted_older_than_with_ledger_outcome(
        &conn,
        &[rec.id],
        30,
        chrono::Utc::now(),
    )
    .unwrap();
    assert_eq!(
        outcome.purged,
        vec![(rec.id, "/audio/c1o-pq.wav".to_string())]
    );
    assert_eq!(
        outcome
            .cleanup_enqueued
            .iter()
            .map(|i| i.path.as_str())
            .collect::<Vec<_>>(),
        vec!["/audio/c1o-pq.wav"],
        "prequeued intended path still reported for immediate work"
    );
    let queue = ContentSyncRepo::get_pending_file_removals(&conn).unwrap();
    assert_eq!(queue.len(), 2, "no duplicate queue entry");
    assert!(queue.iter().any(|i| i.path == "/audio/c1o-pq.wav"));
    assert!(queue.iter().any(|i| i.path == "/unrelated/leftover.enc"));
}

#[test]
fn shared_path_surviving_owner_excluded_from_intent() {
    let db = Database::open_in_memory().unwrap();
    let conn = db.conn().unwrap();
    // Two rows reference the SAME audio file (shared-path collision).
    let doomed = seed(&conn, "c1o-sh1.wav", PathBuf::from("/audio/shared.wav"));
    let survivor = seed(&conn, "c1o-sh2.wav", PathBuf::from("/audio/shared.wav"));
    tombstone_aged(&conn, doomed.id, 40);

    let outcome = RecordingsRepo::purge_soft_deleted_older_than_with_ledger_outcome(
        &conn,
        &[doomed.id],
        30,
        chrono::Utc::now(),
    )
    .unwrap();
    assert_eq!(
        outcome.purged,
        vec![(doomed.id, "/audio/shared.wav".to_string())]
    );
    assert!(
        outcome.cleanup_enqueued.is_empty(),
        "a surviving owner's file never gets cleanup intent"
    );
    assert!(row_gone(&conn, doomed.id));
    assert!(!row_gone(&conn, survivor.id), "surviving owner row kept");
    let queue = ContentSyncRepo::get_pending_file_removals(&conn).unwrap();
    assert!(queue.is_empty(), "no intent for a live owner's path");
}

#[test]
fn age_adapter_empty_intent_requires_no_queue_touch() {
    let db = Database::open_in_memory().unwrap();
    let conn = db.conn().unwrap();
    let rec = seed(&conn, "c1o-none.wav", PathBuf::new());
    conn.execute(
        "UPDATE recordings SET audio_path = '' WHERE id = ?1",
        [rec.id.to_string()],
    )
    .unwrap();
    tombstone_aged(&conn, rec.id, 40);
    let outcome = RecordingsRepo::purge_soft_deleted_older_than_with_ledger_outcome(
        &conn,
        &[rec.id],
        30,
        chrono::Utc::now(),
    )
    .unwrap();
    assert_eq!(outcome.purged.len(), 1);
    assert_eq!(outcome.purged[0].1, "", "empty binding preserved");
    assert!(outcome.cleanup_enqueued.is_empty());
    assert!(
        ContentSyncRepo::get_pending_file_removals(&conn)
            .unwrap()
            .is_empty()
    );
}
