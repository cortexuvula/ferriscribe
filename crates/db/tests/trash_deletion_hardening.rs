//! Regression tests for the trash recording deletion pipeline DB hardening:
//!
//! - `#7-HIGH-1`: `PRAGMA secure_delete=ON`, FTS5 shadow-table (`recordings_fts_data`,
//!   `chunks_fts_data`) zero-PHI verification, `VACUUM INTO` backup snapshot
//!   zero-PHI verification, and post-purge `PRAGMA wal_checkpoint(TRUNCATE)`.
//! - `#7-HIGH-2`: `set_encryption_done` leaves trashed rows de-indexed;
//!   `purge_row_under_predicate` `_docsize` guard prevents FTS5 averages drift.
//! - `#7-HIGH-3`: `purge_ledger_refuses` fails CLOSED on DB error;
//!   `apply_purged_refs` is atomic (`BEGIN IMMEDIATE`), propagates FTS errors,
//!   and records received `PurgedRef`s into local `purged_recordings`;
//!   `list_purged_refs` / `purged_since` handle mixed timestamp formats.
//! - `#7-MED-1`: WAL concurrent writers using `BEGIN IMMEDIATE` serialize
//!   without `SQLITE_BUSY_SNAPSHOT`.
//! - `#7-MED-2`: Unknown remote tombstones strip `patient_name` PHI.
//! - `#7-LOW-1` / `#7-LOW-2`: `list_trashed` chronological ordering + corrupt-row
//!   `total` consistency, `encryption_pending != 0` unification, and duplicate
//!   candidate deduplication in `purge_soft_deleted_snapshot_with_ledger_qualified`.
//! - Full 12-table cascade & dependent cleanup on permanent purge.
//!
//! **HIPAA note:** synthetic sentinel strings only — never real patient data.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use chrono::{Duration, Utc};
use medical_core::types::condition_chip::{ConditionChip, deterministic_id};
use medical_core::types::recording::Recording;
use medical_db::audio_artifacts::{
    AudioArtifactsRepo, AudioObligation, AudioPlacement, EvidenceCategory,
};
use medical_db::condition_chips::ConditionChipsRepo;
use medical_db::content_identity::{ContentField, ContentIdentityRepo};
use medical_db::content_sync::{ContentSyncRepo, PurgedRef, SyncFieldValue, SyncRecording};
use medical_db::generations::{GenerationInsert, GenerationsRepo};
use medical_db::recordings::{RecordingsRepo, TrashPurgeSnapshotCandidate};
use medical_db::search::SearchRepo;
use medical_db::vectors::VectorsRepo;
use medical_db::{Database, snapshot_db_to};
use rusqlite::params;
use tempfile::tempdir;
use uuid::Uuid;

fn contains_subslice_ascii_ci(haystack: &[u8], needle: &[u8]) -> bool {
    if needle.is_empty() || needle.len() > haystack.len() {
        return false;
    }
    haystack
        .windows(needle.len())
        .any(|w| w.eq_ignore_ascii_case(needle))
}

fn fts_shadow_contains_token(conn: &rusqlite::Connection, table: &str, token: &str) -> bool {
    let sql = format!("SELECT block FROM {table}");
    let mut stmt = conn.prepare(&sql).expect("prepare shadow scan");
    let rows = stmt
        .query_map([], |r| r.get::<_, Vec<u8>>(0))
        .expect("query shadow scan");
    for block in rows {
        let bytes = block.expect("read block");
        if contains_subslice_ascii_ci(&bytes, token.as_bytes()) {
            return true;
        }
    }
    false
}

fn seed_rich_recording(conn: &rusqlite::Connection, tag: &str) -> Recording {
    let mut rec = Recording::new(
        format!("visit{tag}.wav"),
        PathBuf::from(format!("/audio/visit{tag}.wav")),
    );
    rec.patient_name = Some(format!("PatientName{tag}"));
    rec.transcript = Some(format!("Transcript{tag} presenting with cough"));
    rec.soap_note = Some(format!("Soap{tag} assessment stable"));
    rec.referral = Some(format!("Referral{tag} cardiology"));
    rec.letter = Some(format!("Letter{tag} excused"));
    rec.created_at = Utc::now() - Duration::days(60);
    RecordingsRepo::insert(conn, &rec).expect("insert recording");

    VectorsRepo::insert_chunk(
        conn,
        &format!("chunk-{tag}"),
        &rec.id.to_string(),
        &format!("RagChunk{tag} detailed medical chunk"),
        Some(&[0.5_f32, 0.5]),
        0,
        "{}",
    )
    .expect("insert chunk");

    rec
}

// -------------------------------------------------------------------------
// #7-HIGH-1: Zero purged PHI in FTS5 shadow tables, DB file, WAL, and
//            VACUUM INTO backup snapshots
// -------------------------------------------------------------------------

#[test]
fn permanent_purge_eliminates_phi_from_fts5_shadow_tables_wal_and_vacuum_snapshot() {
    let dir = tempdir().expect("tempdir");
    let db_path = dir.path().join("phi-disposition.db");
    let key = [0x42u8; 32];

    // Part A: Encrypted DB + VACUUM INTO backup snapshot (both snapshot purge
    // and retention age purge, with a surviving recording remaining).
    {
        let db = Database::open(&db_path, Some(key)).expect("open encrypted db");
        let conn = db.conn().expect("conn");

        let purged_snap = seed_rich_recording(&conn, "ZetaSnap991");
        let purged_age = seed_rich_recording(&conn, "OmegaAge882");
        let survivor = seed_rich_recording(&conn, "AlphaKeep773");

        // Verify sentinels ARE present in FTS5 shadow tables before purge.
        assert!(fts_shadow_contains_token(
            &conn,
            "recordings_fts_data",
            "TranscriptZetaSnap991"
        ));
        assert!(fts_shadow_contains_token(
            &conn,
            "chunks_fts_data",
            "RagChunkZetaSnap991"
        ));

        // 1) Manual snapshot purge of `purged_snap`.
        RecordingsRepo::soft_delete(&conn, &purged_snap.id).expect("soft delete snap");
        let (cands, _) = RecordingsRepo::list_soft_deleted_snapshot(&conn).expect("snapshot");
        let outcome =
            RecordingsRepo::purge_soft_deleted_snapshot_with_ledger_qualified(&conn, &cands, &[])
                .expect("snapshot purge");
        assert_eq!(outcome.purged.len(), 1);
        assert_eq!(outcome.purged[0].0, purged_snap.id);

        // 2) Retention age purge of `purged_age` (backdated 45 days).
        RecordingsRepo::soft_delete(&conn, &purged_age.id).expect("soft delete age");
        let old_ts = (Utc::now() - Duration::days(45)).to_rfc3339();
        conn.execute(
            "INSERT INTO recordings_fts(rowid, id, filename, transcript, soap_note, referral, letter, patient_name)
             SELECT rowid, id, filename, transcript, soap_note, referral, letter, patient_name
             FROM recordings WHERE id = ?1",
            [purged_age.id.to_string()],
        )
        .unwrap();
        conn.execute(
            "UPDATE recordings SET deleted_at = ?1, local_deleted_at = ?1 WHERE id = ?2",
            params![old_ts, purged_age.id.to_string()],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO recordings_fts(recordings_fts, rowid, id, filename, transcript, soap_note, referral, letter, patient_name)
             SELECT 'delete', rowid, id, filename, transcript, soap_note, referral, letter, patient_name
             FROM recordings WHERE id = ?1",
            [purged_age.id.to_string()],
        )
        .unwrap();

        let age_outcome =
            RecordingsRepo::purge_soft_deleted_older_than_with_ledger_outcome_qualified(
                &conn,
                &[purged_age.id],
                30,
                Utc::now(),
                &[],
            )
            .expect("age purge");
        assert_eq!(age_outcome.purged.len(), 1);
        assert_eq!(age_outcome.purged[0].0, purged_age.id);

        // Zero purged PHI tokens in LIVE FTS5 shadow tables.
        for sentinel in [
            "ZetaSnap991",
            "PatientNameZetaSnap991",
            "TranscriptZetaSnap991",
            "SoapZetaSnap991",
            "ReferralZetaSnap991",
            "LetterZetaSnap991",
            "RagChunkZetaSnap991",
            "OmegaAge882",
            "PatientNameOmegaAge882",
            "TranscriptOmegaAge882",
            "RagChunkOmegaAge882",
        ] {
            assert!(
                !fts_shadow_contains_token(&conn, "recordings_fts_data", sentinel),
                "recordings_fts_data must not retain purged token {sentinel}"
            );
            assert!(
                !fts_shadow_contains_token(&conn, "chunks_fts_data", sentinel),
                "chunks_fts_data must not retain purged token {sentinel}"
            );
        }

        // Survivor remains searchable and healthy.
        assert_eq!(
            SearchRepo::search(&conn, "TranscriptAlphaKeep773", 10).unwrap(),
            vec![survivor.id]
        );
        assert_eq!(
            VectorsRepo::search_fts(&conn, "RagChunkAlphaKeep773", 10)
                .unwrap()
                .len(),
            1
        );
        conn.execute(
            "INSERT INTO recordings_fts(recordings_fts) VALUES('integrity-check')",
            [],
        )
        .expect("recordings_fts integrity-check");
        conn.execute(
            "INSERT INTO chunks_fts(chunks_fts) VALUES('integrity-check')",
            [],
        )
        .expect("chunks_fts integrity-check");

        // WAL file must have been truncated to 0 bytes by post-purge checkpoint.
        let wal_path = dir.path().join("phi-disposition.db-wal");
        if wal_path.exists() {
            let wal_len = std::fs::metadata(&wal_path).expect("wal meta").len();
            assert_eq!(
                wal_len, 0,
                "post-purge PRAGMA wal_checkpoint(TRUNCATE) must truncate WAL to 0 bytes"
            );
        }
    }

    // Take a VACUUM INTO backup snapshot and verify ZERO purged PHI tokens
    // exist in the backup snapshot's FTS5 shadow tables either.
    let backup_path = dir.path().join("backup-snapshot.db");
    snapshot_db_to(&db_path, key, &backup_path).expect("VACUUM INTO snapshot");
    {
        let backup_db = Database::open(&backup_path, Some(key)).expect("open backup");
        let conn = backup_db.conn().expect("backup conn");
        for sentinel in ["ZetaSnap991", "OmegaAge882"] {
            assert!(
                !fts_shadow_contains_token(&conn, "recordings_fts_data", sentinel),
                "VACUUM INTO backup recordings_fts_data must not retain purged token {sentinel}"
            );
            assert!(
                !fts_shadow_contains_token(&conn, "chunks_fts_data", sentinel),
                "VACUUM INTO backup chunks_fts_data must not retain purged token {sentinel}"
            );
        }
        assert!(
            fts_shadow_contains_token(&conn, "recordings_fts_data", "AlphaKeep773"),
            "survivor must still be present in backup FTS index"
        );
    }

    // Part B: Plaintext file DB — verify `secure_delete=ON` + `optimize` +
    // `wal_checkpoint(TRUNCATE)` leaves ZERO sentinel bytes anywhere in the
    // raw on-disk `.db` or `.db-wal` file when all rows are purged!
    let plain_path = dir.path().join("plain-zero-remnants.db");
    {
        let db = Database::open(&plain_path, None).expect("open plain db");
        let conn = db.conn().expect("conn");
        let only = seed_rich_recording(&conn, "UniqueZeroByteSentinel445");
        RecordingsRepo::soft_delete(&conn, &only.id).expect("soft delete");
        let (cands, _) = RecordingsRepo::list_soft_deleted_snapshot(&conn).expect("snapshot");
        RecordingsRepo::purge_soft_deleted_snapshot_with_ledger_qualified(&conn, &cands, &[])
            .expect("purge last row");

        assert!(!fts_shadow_contains_token(
            &conn,
            "recordings_fts_data",
            "UniqueZeroByteSentinel445"
        ));
        assert!(!fts_shadow_contains_token(
            &conn,
            "chunks_fts_data",
            "UniqueZeroByteSentinel445"
        ));
    }
    let raw_db = std::fs::read(&plain_path).expect("read raw db bytes");
    for phi_sentinel in [
        b"PatientNameUniqueZeroByteSentinel445".as_slice(),
        b"TranscriptUniqueZeroByteSentinel445".as_slice(),
        b"SoapUniqueZeroByteSentinel445".as_slice(),
        b"ReferralUniqueZeroByteSentinel445".as_slice(),
        b"LetterUniqueZeroByteSentinel445".as_slice(),
        b"RagChunkUniqueZeroByteSentinel445".as_slice(),
    ] {
        assert!(
            !contains_subslice_ascii_ci(&raw_db, phi_sentinel),
            "secure_delete + FTS optimize must leave zero purged PHI bytes in raw SQLite pages"
        );
    }
    let plain_wal = dir.path().join("plain-zero-remnants.db-wal");
    if plain_wal.exists() {
        let raw_wal = std::fs::read(&plain_wal).expect("read raw wal bytes");
        for phi_sentinel in [
            b"PatientNameUniqueZeroByteSentinel445".as_slice(),
            b"TranscriptUniqueZeroByteSentinel445".as_slice(),
            b"RagChunkUniqueZeroByteSentinel445".as_slice(),
        ] {
            assert!(
                !contains_subslice_ascii_ci(&raw_wal, phi_sentinel),
                "post-purge WAL truncate must leave zero purged PHI bytes in WAL"
            );
        }
    }
}

// -------------------------------------------------------------------------
// #7-HIGH-2: set_encryption_done + purge leaves zero FTS5 averages drift
//            and never exposes trashed rows to SearchRepo::search
// -------------------------------------------------------------------------

#[test]
fn set_encryption_done_and_purge_produce_zero_fts5_averages_drift() {
    let db = Database::open_in_memory().expect("db");
    let conn = db.conn().expect("conn");

    // Capture FTS5 averages record (`id = 1`): when 0 documents remain with
    // zero drift, every varint in the averages record (total doc count +
    // per-column token totals) must be strictly 0.
    let averages_all_zero = || -> bool {
        let block: Option<Vec<u8>> = conn
            .query_row(
                "SELECT block FROM recordings_fts_data WHERE id = 1",
                [],
                |r| r.get::<_, Vec<u8>>(0),
            )
            .ok();
        match block {
            None => true,
            Some(bytes) => bytes.iter().all(|&b| b == 0),
        }
    };
    assert!(averages_all_zero());

    // Case 1: Normal post-fix lifecycle (encryption_pending -> soft_delete ->
    // set_encryption_done twice -> purge).
    let rec1 = seed_rich_recording(&conn, "EncPending1");
    conn.execute(
        "UPDATE recordings SET encryption_pending = 1 WHERE id = ?1",
        [rec1.id.to_string()],
    )
    .unwrap();
    RecordingsRepo::soft_delete(&conn, &rec1.id).unwrap();
    RecordingsRepo::set_encryption_done(&conn, &rec1.id).unwrap();
    RecordingsRepo::set_encryption_done(&conn, &rec1.id).unwrap();

    // Must NOT appear in SearchRepo::search or recordings_fts_docsize while trashed.
    assert!(
        SearchRepo::search(&conn, "TranscriptEncPending1", 10)
            .unwrap()
            .is_empty(),
        "trashed row after set_encryption_done must never appear in SearchRepo::search"
    );
    let docsize_count: i64 = conn
        .query_row("SELECT COUNT(*) FROM recordings_fts_docsize", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(docsize_count, 0);

    let (cands, protected) = RecordingsRepo::list_soft_deleted_snapshot(&conn).unwrap();
    assert_eq!(protected, 0);
    assert_eq!(cands.len(), 1);
    RecordingsRepo::purge_soft_deleted_snapshot_with_ledger_qualified(&conn, &cands, &[]).unwrap();

    // Verify FTS5 averages record (`id = 1`) has 0 phantom docs/tokens.
    assert!(
        averages_all_zero(),
        "FTS5 averages record must have strictly zero doc/token counts after purge (zero drift)"
    );

    // Case 2: Legacy DB row where a trashed row was ALREADY left indexed in
    // recordings_fts before this fix: `purge_row_under_predicate`'s `_docsize`
    // guard must skip double-insert and leave zero averages drift too!
    let rec2 = seed_rich_recording(&conn, "LegacyIndexed2");
    RecordingsRepo::soft_delete(&conn, &rec2.id).unwrap();
    conn.execute(
        "INSERT INTO recordings_fts(rowid, id, filename, transcript, soap_note, referral, letter, patient_name)
         SELECT rowid, id, filename, transcript, soap_note, referral, letter, patient_name
         FROM recordings WHERE id = ?1",
        [rec2.id.to_string()],
    )
    .unwrap();
    // Even in this legacy state, SearchRepo::search filters `deleted_at IS NULL`.
    assert!(
        SearchRepo::search(&conn, "TranscriptLegacyIndexed2", 10)
            .unwrap()
            .is_empty()
    );
    let (cands2, _) = RecordingsRepo::list_soft_deleted_snapshot(&conn).unwrap();
    RecordingsRepo::purge_soft_deleted_snapshot_with_ledger_qualified(&conn, &cands2, &[]).unwrap();

    assert!(
        averages_all_zero(),
        "purging a legacy pre-indexed trashed row must not drift FTS5 averages"
    );
    conn.execute(
        "INSERT INTO recordings_fts(recordings_fts) VALUES('integrity-check')",
        [],
    )
    .expect("FTS integrity-check passes");
}

// -------------------------------------------------------------------------
// #7-HIGH-3: Sync purge propagation DB fixes
// -------------------------------------------------------------------------

#[test]
fn purge_ledger_refuses_fails_closed_when_ledger_unreadable() {
    let db = Database::open_in_memory().expect("db");
    let conn = db.conn().expect("conn");

    // Simulate a broken/corrupt purge ledger by dropping `purged_recordings`.
    conn.execute("DROP TABLE purged_recordings", []).unwrap();

    let incoming = SyncRecording {
        id: Uuid::new_v4().to_string(),
        filename: "stale-copy.wav".to_string(),
        created_at: "2026-05-01T00:00:00Z".to_string(),
        updated_at: "2026-05-02T00:00:00Z".to_string(),
        deleted_at: None,
        patient_name: Some("Stale Copy".to_string()),
        duration_seconds: Some(10.0),
        file_size_bytes: None,
        stt_provider: None,
        ai_provider: None,
        fields: HashMap::new(),
        audio: None,
    };

    let err = ContentSyncRepo::merge_incoming(&conn, &[incoming])
        .expect_err("broken purge ledger must fail CLOSED, never resurrect");
    assert_eq!(err.phi_safe_category(), "sqlite_failure");

    let count: i64 = conn
        .query_row("SELECT COUNT(*) FROM recordings", [], |r| r.get(0))
        .unwrap();
    assert_eq!(count, 0, "no recording may be inserted when ledger fails");
}

#[test]
fn apply_purged_refs_is_atomic_rolls_back_on_fts_error_and_records_local_ledger() {
    let db = Database::open_in_memory().expect("db");
    let conn = db.conn().expect("conn");

    let r1 = seed_rich_recording(&conn, "Atomic1");
    let r2 = seed_rich_recording(&conn, "Atomic2");
    let backdated = "2026-01-01T00:00:00Z";
    for id in [r1.id, r2.id] {
        conn.execute(
            "UPDATE recordings SET updated_at = ?1 WHERE id = ?2",
            params![backdated, id.to_string()],
        )
        .unwrap();
    }

    // Corrupt r2's FTS state (de-index while live) so sync_tombstone's FTS
    // 'delete' fails with SQLITE_CORRUPT on the second ref in the batch.
    conn.execute(
        "INSERT INTO recordings_fts(recordings_fts, rowid, id, filename, transcript, soap_note, referral, letter, patient_name)
         SELECT 'delete', rowid, id, filename, transcript, soap_note, referral, letter, patient_name
         FROM recordings WHERE id = ?1",
        [r2.id.to_string()],
    )
    .unwrap();

    let batch = vec![
        PurgedRef {
            id: r1.id.to_string(),
            purged_at: "2026-06-01T00:00:00Z".to_string(),
        },
        PurgedRef {
            id: r2.id.to_string(),
            purged_at: "2026-06-01T00:00:00Z".to_string(),
        },
    ];

    let err = ContentSyncRepo::apply_purged_refs(&conn, &batch)
        .expect_err("FTS failure in batch must propagate and roll back");
    assert_eq!(err.phi_safe_category(), "sqlite_corrupt");

    // r1 must STILL be live, indexed, and absent from `purged_recordings`!
    let r1_del: Option<String> = conn
        .query_row(
            "SELECT deleted_at FROM recordings WHERE id = ?1",
            [r1.id.to_string()],
            |r| r.get(0),
        )
        .unwrap();
    assert!(r1_del.is_none(), "rolled-back r1 must remain live");
    assert!(
        ContentSyncRepo::list_purged_refs(&conn).unwrap().is_empty(),
        "rolled-back batch must not leave partial purged_recordings entries"
    );

    // Repair r2's FTS entry and re-apply along with an already-tombstoned row,
    // a newer restored row, and an unknown id.
    conn.execute(
        "INSERT INTO recordings_fts(rowid, id, filename, transcript, soap_note, referral, letter, patient_name)
         SELECT rowid, id, filename, transcript, soap_note, referral, letter, patient_name
         FROM recordings WHERE id = ?1",
        [r2.id.to_string()],
    )
    .unwrap();

    let restored = seed_rich_recording(&conn, "RestoredNewer");
    conn.execute(
        "UPDATE recordings SET updated_at = '2026-09-01T00:00:00Z' WHERE id = ?1",
        [restored.id.to_string()],
    )
    .unwrap();
    let unknown_id = Uuid::new_v4();

    let full_batch = vec![
        PurgedRef {
            id: r1.id.to_string(),
            purged_at: "2026-06-01T00:00:00+00:00".to_string(),
        },
        PurgedRef {
            id: r2.id.to_string(),
            purged_at: "2026-06-02T00:00:00Z".to_string(),
        },
        PurgedRef {
            id: restored.id.to_string(),
            purged_at: "2026-06-03T00:00:00Z".to_string(),
        },
        PurgedRef {
            id: unknown_id.to_string(),
            purged_at: "2026-06-04T00:00:00Z".to_string(),
        },
    ];
    ContentSyncRepo::apply_purged_refs(&conn, &full_batch).expect("clean batch succeeds");

    // `list_purged_refs` returns r1, r2, and unknown_id in chronological order
    // (NOT `restored`, which had a newer local edit and stayed live).
    let ledger = ContentSyncRepo::list_purged_refs(&conn).unwrap();
    let ledger_ids: Vec<String> = ledger.iter().map(|p| p.id.clone()).collect();
    assert_eq!(
        ledger_ids,
        vec![r1.id.to_string(), r2.id.to_string(), unknown_id.to_string()]
    );

    // `purged_since` handles mixed `+00:00` and `Z` formats chronologically.
    let since = ContentSyncRepo::purged_since(&conn, Some("2026-06-01T00:00:00Z")).unwrap();
    let since_ids: Vec<String> = since.iter().map(|p| p.id.clone()).collect();
    assert_eq!(since_ids, vec![r2.id.to_string(), unknown_id.to_string()]);

    // Stale peer trying to re-insert `unknown_id` is now REFUSED by local ledger!
    let stale_unknown = SyncRecording {
        id: unknown_id.to_string(),
        filename: "zombie.wav".to_string(),
        created_at: "2026-05-01T00:00:00Z".to_string(),
        updated_at: "2026-05-02T00:00:00Z".to_string(),
        deleted_at: None,
        patient_name: Some("Zombie".to_string()),
        duration_seconds: None,
        file_size_bytes: None,
        stt_provider: None,
        ai_provider: None,
        fields: HashMap::new(),
        audio: None,
    };
    let merge = ContentSyncRepo::merge_incoming(&conn, &[stale_unknown]).unwrap();
    assert!(
        merge.changed_recording_ids.is_empty(),
        "local purged_recordings entry must refuse stale re-insert of unknown_id"
    );
}

// -------------------------------------------------------------------------
// #7-MED-2: Unknown remote tombstones strip patient_name PHI
// -------------------------------------------------------------------------

#[test]
fn unknown_remote_tombstone_strips_patient_name_phi() {
    let db = Database::open_in_memory().expect("db");
    let conn = db.conn().expect("conn");

    let remote_id = Uuid::new_v4();
    let mut fields = HashMap::new();
    fields.insert(
        "transcript".to_string(),
        SyncFieldValue {
            value: serde_json::json!("should never be written"),
            updated_at: "2026-05-01T00:00:00Z".to_string(),
            origin_device: Some("peer-a".to_string()),
        },
    );
    let tombstone = SyncRecording {
        id: remote_id.to_string(),
        filename: "remote-deleted.wav".to_string(),
        created_at: "2026-05-01T00:00:00Z".to_string(),
        updated_at: "2026-05-02T00:00:00Z".to_string(),
        deleted_at: Some("2026-05-02T00:00:00Z".to_string()),
        patient_name: Some("Sensitive Unknown Patient PHI".to_string()),
        duration_seconds: Some(42.0),
        file_size_bytes: None,
        stt_provider: None,
        ai_provider: None,
        fields,
        audio: None,
    };

    ContentSyncRepo::merge_incoming(&conn, &[tombstone]).expect("merge tombstone");

    let (patient_name, deleted_at): (Option<String>, Option<String>) = conn
        .query_row(
            "SELECT patient_name, deleted_at FROM recordings WHERE id = ?1",
            [remote_id.to_string()],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .expect("tombstone row exists");
    assert!(
        patient_name.is_none(),
        "unknown remote tombstone must NOT persist patient_name PHI"
    );
    assert_eq!(deleted_at.as_deref(), Some("2026-05-02T00:00:00Z"));
    assert!(
        SearchRepo::search(&conn, "Sensitive", 10)
            .unwrap()
            .is_empty()
    );
}

// -------------------------------------------------------------------------
// #7-MED-1: WAL concurrency under BEGIN IMMEDIATE (no SQLITE_BUSY_SNAPSHOT)
// -------------------------------------------------------------------------

#[test]
fn concurrent_wal_writers_do_not_hit_busy_snapshot() {
    let dir = tempdir().expect("tempdir");
    let db_path = dir.path().join("wal-concurrency.db");
    let db = Arc::new(Database::open(&db_path, None).expect("open wal db"));

    // Seed recordings to contend over in parallel threads.
    let mut ids = Vec::new();
    {
        let conn = db.conn().expect("conn");
        for i in 0..16 {
            let rec = seed_rich_recording(&conn, &format!("Conc{i}"));
            ids.push(rec.id);
        }
    }

    let mut handles = Vec::new();

    // Thread 1: soft-delete + restore + soft-delete + snapshot purge first 8.
    {
        let db = Arc::clone(&db);
        let slice = ids[0..8].to_vec();
        handles.push(std::thread::spawn(move || {
            for id in slice {
                let conn = db.conn().expect("t1 conn");
                RecordingsRepo::soft_delete(&conn, &id).expect("t1 soft_delete");
                RecordingsRepo::restore(&conn, &id).expect("t1 restore");
                RecordingsRepo::soft_delete(&conn, &id).expect("t1 re-soft_delete");
                let (cands, _) = RecordingsRepo::list_soft_deleted_snapshot(&conn).unwrap();
                let mine: Vec<_> = cands.into_iter().filter(|c| c.id == id).collect();
                RecordingsRepo::purge_soft_deleted_snapshot_with_ledger_qualified(
                    &conn,
                    &mine,
                    &[],
                )
                .expect("t1 purge");
            }
        }));
    }

    // Thread 2: concurrent ContentSyncRepo::merge_incoming writes.
    {
        let db = Arc::clone(&db);
        handles.push(std::thread::spawn(move || {
            for i in 0..16 {
                let conn = db.conn().expect("t2 conn");
                let remote = SyncRecording {
                    id: Uuid::new_v4().to_string(),
                    filename: format!("sync-{i}.wav"),
                    created_at: "2026-05-01T00:00:00Z".to_string(),
                    updated_at: "2026-05-02T00:00:00Z".to_string(),
                    deleted_at: None,
                    patient_name: None,
                    duration_seconds: Some(1.0),
                    file_size_bytes: None,
                    stt_provider: None,
                    ai_provider: None,
                    fields: HashMap::new(),
                    audio: None,
                };
                ContentSyncRepo::merge_incoming(&conn, &[remote]).expect("t2 merge");
            }
        }));
    }

    // Thread 3: concurrent ConditionChipsRepo::merge_incoming writes.
    {
        let db = Arc::clone(&db);
        handles.push(std::thread::spawn(move || {
            for i in 0..16 {
                let conn = db.conn().expect("t3 conn");
                let text = format!("Condition {i}");
                let chip = ConditionChip {
                    id: deterministic_id(&text),
                    text,
                    updated_at: "2026-07-03T10:00:00.000Z".to_string(),
                    deleted_at: None,
                    sort_order: i,
                    use_count: 1,
                };
                ConditionChipsRepo::merge_incoming(&conn, &[chip]).expect("t3 chip merge");
            }
        }));
    }

    // Thread 4: concurrent soft_delete + apply_purged_refs on second 8.
    {
        let db = Arc::clone(&db);
        let slice = ids[8..16].to_vec();
        handles.push(std::thread::spawn(move || {
            for id in slice {
                let conn = db.conn().expect("t4 conn");
                let pref = PurgedRef {
                    id: id.to_string(),
                    purged_at: "2999-01-01T00:00:00Z".to_string(),
                };
                ContentSyncRepo::apply_purged_refs(&conn, &[pref]).expect("t4 apply_purged_refs");
            }
        }));
    }

    for h in handles {
        h.join()
            .expect("worker thread must not panic with SQLITE_BUSY_SNAPSHOT");
    }
}

// -------------------------------------------------------------------------
// #7-LOW-1 & #7-LOW-2: list_trashed ordering/consistency, encryption_pending
//                      != 0 unification, and duplicate snapshot candidates
// -------------------------------------------------------------------------

#[test]
fn list_trashed_orders_mixed_formats_chronologically_and_keeps_total_consistent() {
    let db = Database::open_in_memory().expect("db");
    let conn = db.conn().expect("conn");

    let older_rfc = seed_rich_recording(&conn, "OlderRfc");
    let newer_space = seed_rich_recording(&conn, "NewerSpace");
    let corrupt_ts = seed_rich_recording(&conn, "CorruptTs");

    // In raw ASCII, "2026-06-01T10:00:00Z" > "2026-06-01 12:00:00" because 'T' > ' ',
    // even though 12:00 is chronologically NEWER than 10:00!
    conn.execute(
        "UPDATE recordings SET deleted_at = '2026-06-01T10:00:00Z' WHERE id = ?1",
        [older_rfc.id.to_string()],
    )
    .unwrap();
    conn.execute(
        "UPDATE recordings SET deleted_at = '2026-06-01 12:00:00' WHERE id = ?1",
        [newer_space.id.to_string()],
    )
    .unwrap();
    conn.execute(
        "UPDATE recordings SET deleted_at = 'not-a-timestamp' WHERE id = ?1",
        [corrupt_ts.id.to_string()],
    )
    .unwrap();

    let (items, total) = RecordingsRepo::list_trashed(&conn, 10, 0).expect("list_trashed");
    let (snap_cands, _) =
        RecordingsRepo::list_soft_deleted_snapshot(&conn).expect("list_soft_deleted_snapshot");
    assert_eq!(
        total as usize,
        snap_cands.len(),
        "L6c: list_trashed total must align with list_soft_deleted_snapshot"
    );
    assert_eq!(
        total, 3,
        "unparseable timestamp tombstone remains visible and purgeable"
    );
    assert_eq!(items.len(), 3);
    assert_eq!(
        items[0].id, newer_space.id,
        "12:00 space-format must sort newer than 10:00 T-format"
    );
    assert_eq!(items[1].id, older_rfc.id);
    assert_eq!(
        items[2].id, corrupt_ts.id,
        "unparseable timestamp row sorts last with UNIX_EPOCH fallback"
    );
    assert_eq!(items[2].deleted_at, chrono::DateTime::<Utc>::UNIX_EPOCH);
}

#[test]
fn snapshot_unifies_encryption_pending_nonzero_and_deduplicates_candidates() {
    let db = Database::open_in_memory().expect("db");
    let conn = db.conn().expect("conn");

    let eligible = seed_rich_recording(&conn, "DupEligible");
    let enc_two = seed_rich_recording(&conn, "EncPending2");
    conn.execute(
        "UPDATE recordings SET encryption_pending = 2 WHERE id = ?1",
        [enc_two.id.to_string()],
    )
    .unwrap();
    RecordingsRepo::soft_delete(&conn, &eligible.id).unwrap();
    RecordingsRepo::soft_delete(&conn, &enc_two.id).unwrap();

    let (cands, protected) = RecordingsRepo::list_soft_deleted_snapshot(&conn).unwrap();
    assert_eq!(
        protected, 1,
        "encryption_pending = 2 (!= 0) must be counted as protected"
    );
    assert_eq!(cands.len(), 1);
    assert_eq!(cands[0].id, eligible.id);

    // Passing duplicate entries for `eligible` must purge ONCE and report ZERO
    // `changed` entries.
    let dup_snapshot = vec![
        TrashPurgeSnapshotCandidate {
            id: cands[0].id,
            deleted_at: cands[0].deleted_at.clone(),
        },
        TrashPurgeSnapshotCandidate {
            id: cands[0].id,
            deleted_at: cands[0].deleted_at.clone(),
        },
    ];
    let outcome = RecordingsRepo::purge_soft_deleted_snapshot_with_ledger_qualified(
        &conn,
        &dup_snapshot,
        &[],
    )
    .unwrap();
    assert_eq!(outcome.purged.len(), 1);
    assert_eq!(outcome.purged[0].0, eligible.id);
    assert!(
        outcome.changed.is_empty(),
        "duplicate candidate id must not also be reported in outcome.changed"
    );
    assert!(outcome.protected.is_empty());
}

// -------------------------------------------------------------------------
// Test Gap #5: Full 12-table FK cascade & dependent cleanup on purge
// -------------------------------------------------------------------------

#[test]
fn permanent_purge_cleans_all_dependent_and_cascade_tables() {
    let db = Database::open_in_memory().expect("db");
    let conn = db.conn().expect("conn");

    let rec = seed_rich_recording(&conn, "FullCascade");
    let id_str = rec.id.to_string();

    // 1. processing_queue
    conn.execute(
        "INSERT INTO processing_queue (id, recording_id, task_type, status, created_at)
         VALUES (?1, ?2, 'transcribe', 'pending', datetime('now'))",
        params![Uuid::new_v4().to_string(), &id_str],
    )
    .unwrap();

    // 2. generations
    GenerationsRepo::record_generation(
        &conn,
        GenerationInsert {
            recording_id: rec.id,
            output_type: "soap",
            ai_provider: "ollama",
            ai_model: "llama3",
            prompt_template_name: None,
            input_transcript: "t",
            input_context_json: None,
            draft_text: "d",
        },
    )
    .unwrap();

    // 3. recording_field_revisions
    ContentSyncRepo::upsert_revision(&conn, &rec.id, "transcript", "2026-05-01T00:00:00Z", None)
        .unwrap();

    // 4. generation_provenance
    conn.execute(
        "INSERT INTO generation_provenance
           (id, recording_id, doc_type, ai_provider, ai_model, input_digest, output_digest)
         VALUES (?1, ?2, 'soap', 'ollama', 'llama3', 'h1', 'h2')",
        params![Uuid::new_v4().to_string(), &id_str],
    )
    .unwrap();

    // 5 & 6. recording_content_identity & recording_field_mutations (seeded by insert; advance once)
    ContentIdentityRepo::advance_in_tx(&conn, &rec.id, ContentField::Transcript).unwrap();

    // 7. recording_edit_receipts
    let snap = ContentIdentityRepo::snapshot(&conn, &rec.id).unwrap();
    conn.execute(
        "INSERT INTO recording_edit_receipts
           (operation_id, app_epoch, session_id, recording_id, incarnation, field,
            sequence, value_digest, expected_generation, result_generation, outcome)
         VALUES (?1, 'epoch-1', 'sess-1', ?2, ?3, 'transcript', 1, 'deadbeef', 0, 1, 'applied')",
        params![
            Uuid::new_v4().to_string(),
            &id_str,
            snap.incarnation.to_string()
        ],
    )
    .unwrap();

    // 8. recording_generated_drafts
    conn.execute(
        "INSERT INTO recording_generated_drafts
           (draft_id, job_id, recording_id, incarnation, field, doc_type, body,
            bound_metadata_json, captured_target_generation, captured_inputs_json,
            observed_target_generation, provider_name, model_name, conflict_reason,
            lifecycle_state, created_at)
         VALUES (?1, ?2, ?3, ?4, 'soap_note', 'soap', 'draft soap', '{}', 0, '{}',
                 1, 'ollama', 'llama3', 'target_modified_since_start', 'unapplied', datetime('now'))",
        params![
            Uuid::new_v4().to_string(),
            Uuid::new_v4().to_string(),
            &id_str,
            snap.incarnation.to_string()
        ],
    )
    .unwrap();

    // 9 & 10. audio_artifact_state & audio_capture_reservations
    let res = AudioArtifactsRepo::reserve(
        &conn,
        &rec.id,
        AudioObligation::Required,
        AudioPlacement::RequiredHere,
        EvidenceCategory::LocalCapture,
        None,
    )
    .unwrap();
    assert!(!res.generation.is_empty());

    // 11. graph_entities + graph_relations + graph_entity_documents (lazily created by RAG)
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS graph_entities (
            id TEXT PRIMARY KEY NOT NULL, name TEXT NOT NULL,
            entity_type TEXT NOT NULL, properties TEXT DEFAULT '{}'
         );
         CREATE TABLE IF NOT EXISTS graph_relations (
            from_id TEXT NOT NULL, to_id TEXT NOT NULL,
            relation_type TEXT NOT NULL, weight REAL DEFAULT 1.0,
            properties TEXT DEFAULT '{}',
            PRIMARY KEY (from_id, to_id, relation_type)
         );
         CREATE TABLE IF NOT EXISTS graph_entity_documents (
            entity_id TEXT NOT NULL, document_id TEXT NOT NULL,
            PRIMARY KEY (entity_id, document_id)
         );",
    )
    .unwrap();
    conn.execute(
        "INSERT INTO graph_entities (id, name, entity_type) VALUES ('ent-only', 'warfarin', 'drug')",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO graph_entity_documents (entity_id, document_id) VALUES ('ent-only', ?1)",
        [&id_str],
    )
    .unwrap();

    // Soft-delete and permanently purge.
    RecordingsRepo::soft_delete(&conn, &rec.id).unwrap();
    let (cands, _) = RecordingsRepo::list_soft_deleted_snapshot(&conn).unwrap();
    let outcome =
        RecordingsRepo::purge_soft_deleted_snapshot_with_ledger_qualified(&conn, &cands, &[])
            .unwrap();
    assert_eq!(outcome.purged.len(), 1);

    let count = |sql: &str| -> i64 {
        conn.query_row(sql, [&id_str], |r| r.get(0))
            .expect("count dependent")
    };
    assert_eq!(count("SELECT COUNT(*) FROM recordings WHERE id = ?1"), 0);
    assert_eq!(
        count("SELECT COUNT(*) FROM processing_queue WHERE recording_id = ?1"),
        0
    );
    assert_eq!(
        count("SELECT COUNT(*) FROM generations WHERE recording_id = ?1"),
        0
    );
    assert_eq!(
        count("SELECT COUNT(*) FROM recording_field_revisions WHERE recording_id = ?1"),
        0
    );
    assert_eq!(
        count("SELECT COUNT(*) FROM generation_provenance WHERE recording_id = ?1"),
        0
    );
    assert_eq!(
        count("SELECT COUNT(*) FROM recording_content_identity WHERE recording_id = ?1"),
        0
    );
    assert_eq!(
        count("SELECT COUNT(*) FROM recording_field_mutations WHERE recording_id = ?1"),
        0
    );
    assert_eq!(
        count("SELECT COUNT(*) FROM recording_edit_receipts WHERE recording_id = ?1"),
        0
    );
    assert_eq!(
        count("SELECT COUNT(*) FROM recording_generated_drafts WHERE recording_id = ?1"),
        0
    );
    assert_eq!(
        count("SELECT COUNT(*) FROM document_chunks WHERE document_id = ?1"),
        0
    );
    assert_eq!(
        count("SELECT COUNT(*) FROM audio_artifact_state WHERE recording_id = ?1"),
        0
    );
    assert_eq!(
        count("SELECT COUNT(*) FROM audio_capture_reservations WHERE recording_id = ?1"),
        0
    );
    assert_eq!(
        count("SELECT COUNT(*) FROM graph_entity_documents WHERE document_id = ?1"),
        0
    );
    let ent_left: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM graph_entities WHERE id = 'ent-only'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        ent_left, 0,
        "exclusive graph entity must be pruned on purge"
    );
}

// -------------------------------------------------------------------------
// H3 + #6.10: Arrival-watermark PurgedRef pagination, refusal to sync_restore
//             a ledgered tombstone, and local restore reconciling ledger
// -------------------------------------------------------------------------

#[test]
fn h3_purged_since_recorded_propagates_delayed_offline_purge_and_resists_fast_clock() {
    let db = Database::open_in_memory().expect("db");
    let conn = db.conn().expect("conn");

    // 1. Peer C already pulled up to T2 (an earlier edit by Peer B).
    let t1_offline_purge = "2026-06-01T10:00:00Z";
    let t2_peer_c_cursor = "2026-06-02T12:00:00Z";

    // 2. Peer A comes online later (wall clock = now > T2) and pushes its
    //    delayed offline purge (logical purged_at = T1 < T2).
    let delayed_id = Uuid::new_v4();
    ContentSyncRepo::apply_purged_refs(
        &conn,
        &[PurgedRef {
            id: delayed_id.to_string(),
            purged_at: t1_offline_purge.to_string(),
        }],
    )
    .expect("apply delayed offline purge");

    // Logical `purged_since` misses it because T1 < T2.
    let by_logical = ContentSyncRepo::purged_since(&conn, Some(t2_peer_c_cursor)).unwrap();
    assert!(
        by_logical.is_empty(),
        "logical purged_at (T1) is older than T2"
    );

    // Arrival-watermark `purged_since_recorded` delivers it because
    // `recorded_at` was stamped with local/server Utc::now() > T2, while
    // preserving the original logical `purged_at = T1` on the wire!
    let (by_recorded, watermark) =
        ContentSyncRepo::purged_since_recorded(&conn, Some(t2_peer_c_cursor)).unwrap();
    assert_eq!(by_recorded.len(), 1);
    assert_eq!(by_recorded[0].id, delayed_id.to_string());
    assert_eq!(by_recorded[0].purged_at, t1_offline_purge);
    let wm1 = watermark.expect("watermark returned");

    // 3. Fast-clock peer sends a PurgedRef dated 10 years in the future.
    let fast_clock_id = Uuid::new_v4();
    let future_ts = "2036-06-01T00:00:00Z";
    ContentSyncRepo::apply_purged_refs(
        &conn,
        &[PurgedRef {
            id: fast_clock_id.to_string(),
            purged_at: future_ts.to_string(),
        }],
    )
    .expect("apply fast-clock purge");

    // Advancing a push cursor to `wm2` (the local recorded_at watermark) does
    // NOT jump into 2036, so a subsequent local purge still appears strictly
    // after `wm2`!
    let (after_fast, wm2) = ContentSyncRepo::purged_since_recorded(&conn, Some(&wm1)).unwrap();
    assert_eq!(after_fast.len(), 1);
    assert_eq!(after_fast[0].id, fast_clock_id.to_string());
    let wm2 = wm2.expect("wm2 returned");
    assert!(
        wm2.as_str() < "2036-01-01T00:00:00Z",
        "recorded_at watermark must track local wall clock, not fast-clock peer's 2036 purged_at: {wm2}"
    );

    // Ensure strict timestamp advance for the next local purge.
    std::thread::sleep(std::time::Duration::from_millis(5));
    let local_rec = seed_rich_recording(&conn, "LocalAfterFastClock");
    RecordingsRepo::soft_delete(&conn, &local_rec.id).unwrap();
    let (snap, _) = RecordingsRepo::list_soft_deleted_snapshot(&conn).unwrap();
    RecordingsRepo::purge_soft_deleted_snapshot_with_ledger(&conn, &snap).unwrap();

    let (after_local, _) = ContentSyncRepo::purged_since_recorded(&conn, Some(&wm2)).unwrap();
    assert_eq!(
        after_local.len(),
        1,
        "local purge after fast-clock peer ref must NOT be starved"
    );
    assert_eq!(after_local[0].id, local_rec.id.to_string());
}

#[test]
fn h3_merge_incoming_refuses_remote_restore_of_ledgered_tombstone() {
    let db = Database::open_in_memory().expect("db");
    let conn = db.conn().expect("conn");

    // Server has a live recording X created at T0.
    let rec = seed_rich_recording(&conn, "LedgeredTombstone");
    conn.execute(
        "UPDATE recordings SET updated_at = '2026-06-01T00:00:00Z' WHERE id = ?1",
        [rec.id.to_string()],
    )
    .unwrap();

    // Peer A purged X at T1 and pushed PurgedRef(X, T1) to Server.
    // Server tombstones X (for local undo window) AND writes X to `purged_recordings`.
    ContentSyncRepo::apply_purged_refs(
        &conn,
        &[PurgedRef {
            id: rec.id.to_string(),
            purged_at: "2026-06-02T00:00:00Z".to_string(),
        }],
    )
    .expect("apply_purged_refs");

    // Peer C (offline across the purge) edits X at T3 > T1 and pushes a live copy.
    let mut fields = HashMap::new();
    fields.insert(
        "soap_note".to_string(),
        SyncFieldValue {
            value: serde_json::json!("Stale offline edit"),
            updated_at: "2026-06-05T00:00:00Z".to_string(),
            origin_device: Some("peer-c".to_string()),
        },
    );
    let stale_edit = SyncRecording {
        id: rec.id.to_string(),
        filename: rec.filename.clone(),
        created_at: "2026-05-01T00:00:00Z".to_string(),
        updated_at: "2026-06-05T00:00:00Z".to_string(),
        deleted_at: None,
        patient_name: rec.patient_name.clone(),
        duration_seconds: rec.duration_seconds,
        file_size_bytes: None,
        stt_provider: None,
        ai_provider: None,
        fields,
        audio: None,
    };

    let merge = ContentSyncRepo::merge_incoming(&conn, &[stale_edit]).expect("merge");
    assert!(
        merge.changed_recording_ids.is_empty(),
        "H3: stale peer edit must NOT resurrect a ledgered tombstone via sync_restore"
    );
    let deleted_at: Option<String> = conn
        .query_row(
            "SELECT deleted_at FROM recordings WHERE id = ?1",
            [rec.id.to_string()],
            |r| r.get(0),
        )
        .unwrap();
    assert!(
        deleted_at.is_some(),
        "row must remain tombstoned after refused remote restore"
    );
}

#[test]
fn local_restore_reconciles_purged_recordings_ledger_so_active_row_never_coexists() {
    let db = Database::open_in_memory().expect("db");
    let conn = db.conn().expect("conn");

    let rec = seed_rich_recording(&conn, "LocalUndoPeerPurge");
    conn.execute(
        "UPDATE recordings SET updated_at = '2026-06-01T00:00:00Z' WHERE id = ?1",
        [rec.id.to_string()],
    )
    .unwrap();

    // Peer purge tombstones the row locally and adds it to `purged_recordings`.
    ContentSyncRepo::apply_purged_refs(
        &conn,
        &[PurgedRef {
            id: rec.id.to_string(),
            purged_at: "2026-06-02T00:00:00Z".to_string(),
        }],
    )
    .expect("apply_purged_refs");

    let ledger_before: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM purged_recordings WHERE id = ?1",
            [rec.id.to_string()],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(ledger_before, 1);

    // Explicit local clinician Restore removes the conflicting local ledger entry.
    RecordingsRepo::restore(&conn, &rec.id).expect("local restore");

    let deleted_at: Option<String> = conn
        .query_row(
            "SELECT deleted_at FROM recordings WHERE id = ?1",
            [rec.id.to_string()],
            |r| r.get(0),
        )
        .unwrap();
    assert!(deleted_at.is_none(), "recording is active");
    let ledger_after: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM purged_recordings WHERE id = ?1",
            [rec.id.to_string()],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        ledger_after, 0,
        "#6.10: active recording must never coexist with a local purged_recordings entry"
    );
}

// -------------------------------------------------------------------------
// M4, L4a, L4b, L5a: remaining_protected, shared-owner outbox no-op,
//                    PreparedCleanupProof(Unbound) evidence retention,
//                    and canonical alias_owned_paths exclusion
// -------------------------------------------------------------------------

#[test]
fn m4_snapshot_purge_reports_remaining_protected_including_preexisting_encrypting_rows() {
    let db = Database::open_in_memory().expect("db");
    let conn = db.conn().expect("conn");

    let eligible = seed_rich_recording(&conn, "M4Eligible");
    let already_enc = seed_rich_recording(&conn, "M4AlreadyEnc");
    let raced_enc = seed_rich_recording(&conn, "M4RacedEnc");

    conn.execute(
        "UPDATE recordings SET encryption_pending = 1 WHERE id = ?1",
        [already_enc.id.to_string()],
    )
    .unwrap();
    RecordingsRepo::soft_delete(&conn, &eligible.id).unwrap();
    RecordingsRepo::soft_delete(&conn, &already_enc.id).unwrap();
    RecordingsRepo::soft_delete(&conn, &raced_enc.id).unwrap();

    let (snapshot, preview_protected) =
        RecordingsRepo::list_soft_deleted_snapshot(&conn).expect("preview");
    assert_eq!(preview_protected, 1, "already_enc omitted from snapshot");
    assert_eq!(snapshot.len(), 2, "eligible + raced_enc in snapshot");

    // Flip `raced_enc` into encryption_pending = 1 after preview (preserving
    // external-content FTS consistency around the raw test UPDATE).
    conn.execute(
        "INSERT INTO recordings_fts(rowid, id, filename, transcript, soap_note, referral, letter, patient_name)
         SELECT rowid, id, filename, transcript, soap_note, referral, letter, patient_name
         FROM recordings WHERE id = ?1",
        [raced_enc.id.to_string()],
    )
    .unwrap();
    conn.execute(
        "UPDATE recordings SET encryption_pending = 1 WHERE id = ?1",
        [raced_enc.id.to_string()],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO recordings_fts(recordings_fts, rowid, id, filename, transcript, soap_note, referral, letter, patient_name)
         SELECT 'delete', rowid, id, filename, transcript, soap_note, referral, letter, patient_name
         FROM recordings WHERE id = ?1",
        [raced_enc.id.to_string()],
    )
    .unwrap();

    let outcome = RecordingsRepo::purge_soft_deleted_snapshot_with_ledger(&conn, &snapshot)
        .expect("snapshot purge");
    assert_eq!(outcome.purged.len(), 1);
    assert_eq!(outcome.purged[0].0, eligible.id);
    assert_eq!(outcome.protected, vec![raced_enc.id]);
    assert_eq!(
        outcome.remaining_protected, 2,
        "M4: remaining_protected must include both pre-existing and raced encrypting rows"
    );
}

#[test]
fn l4_shared_owner_and_l5a_alias_exclusion_do_not_touch_corrupt_or_empty_queue() {
    use std::collections::HashSet;

    let db = Database::open_in_memory().expect("db");
    let conn = db.conn().expect("conn");

    // Seed a corrupt queue to verify shared-owner / alias-excluded purges
    // requiring zero file cleanup do NOT read or rewrite `sync_state`.
    conn.execute(
        "INSERT OR REPLACE INTO sync_state (key, value) VALUES ('pending_file_removals', '{corrupt')",
        [],
    )
    .unwrap();

    let shared_path = PathBuf::from("/audio/shared_l4a.wav");
    let mut doomed_exact = Recording::new("doomed_exact.wav", shared_path.clone());
    doomed_exact.created_at = Utc::now() - Duration::days(60);
    let mut survivor_exact = Recording::new("survivor_exact.wav", shared_path);
    survivor_exact.created_at = Utc::now() - Duration::days(60);
    RecordingsRepo::insert(&conn, &doomed_exact).unwrap();
    RecordingsRepo::insert(&conn, &survivor_exact).unwrap();

    let alias_path = "/tmp/alias_l5a.wav";
    let mut doomed_alias = Recording::new("doomed_alias.wav", PathBuf::from(alias_path));
    doomed_alias.created_at = Utc::now() - Duration::days(60);
    RecordingsRepo::insert(&conn, &doomed_alias).unwrap();

    RecordingsRepo::soft_delete(&conn, &doomed_exact.id).unwrap();
    RecordingsRepo::soft_delete(&conn, &doomed_alias.id).unwrap();
    let (snapshot, _) = RecordingsRepo::list_soft_deleted_snapshot(&conn).unwrap();

    let mut alias_owned = HashSet::new();
    alias_owned.insert(alias_path.to_string());

    let outcome = RecordingsRepo::purge_soft_deleted_snapshot_with_ledger_qualified_excluding(
        &conn,
        &snapshot,
        &[],
        &alias_owned,
    )
    .expect("purge with zero files needing cleanup must not touch sync_state");
    assert_eq!(outcome.purged.len(), 2);
    assert!(outcome.cleanup_enqueued.is_empty());

    // Raw queue bytes untouched.
    let raw: String = conn
        .query_row(
            "SELECT value FROM sync_state WHERE key = 'pending_file_removals'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(raw, "{corrupt");
}

#[test]
fn l4b_unbound_prepared_proof_retains_finalized_authorized_evidence() {
    use medical_db::cleanup_intent::{CleanupTarget, CryptoKind, PreparedCleanupProof};

    let db = Database::open_in_memory().expect("db");
    let conn = db.conn().expect("conn");

    let audio_path = "/audio/l4b_finalized.enc";
    let mut rec = Recording::new("l4b_finalized.enc", PathBuf::from(audio_path));
    rec.created_at = Utc::now() - Duration::days(60);
    RecordingsRepo::insert(&conn, &rec).unwrap();

    let sha = "e".repeat(64);
    let generation = "gen-l4b-1";
    conn.execute(
        "INSERT INTO audio_artifact_state
            (recording_id, obligation, placement, lifecycle, generation,
             evidence_category, ciphertext_sha256, ciphertext_len)
         VALUES (?1, 'REQUIRED', 'REQUIRED_HERE', 'FINALIZED', ?2,
                 'local_capture', ?3, 4096)",
        params![rec.id.to_string(), generation, sha],
    )
    .unwrap();

    RecordingsRepo::soft_delete(&conn, &rec.id).unwrap();
    let (snapshot, _) = RecordingsRepo::list_soft_deleted_snapshot(&conn).unwrap();

    let unbound_proof = PreparedCleanupProof {
        recording_id: rec.id,
        path: audio_path.to_string(),
        generation: Some(generation.to_string()),
        target: CleanupTarget::Unbound,
    };

    let outcome = RecordingsRepo::purge_soft_deleted_snapshot_with_ledger_qualified(
        &conn,
        &snapshot,
        &[unbound_proof],
    )
    .expect("purge succeeds");
    assert_eq!(outcome.cleanup_enqueued.len(), 1);
    let ev = outcome.cleanup_enqueued[0]
        .authorized_evidence
        .as_ref()
        .expect("L4b: PreparedCleanupProof(Unbound) must preserve FINALIZED authorized_evidence");
    assert_eq!(ev.content_sha256, sha);
    assert_eq!(ev.content_len, 4096);
    assert_eq!(ev.crypto_kind, CryptoKind::FinalizedAead);
}
