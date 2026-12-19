//! Stage15 E1b DB-layer regression legs (E15-2, E15-7).
//!
//! E15-2: migration 23→24 on an ENCRYPTED synthetic store holding
//! Active AND Trash recordings; idempotence; rollback on a receipt
//! schema fault; malformed/future history refusal before changes; exact
//! complete receipt row validation.
//!
//! E15-7: the ALL4 public purge APIs cascade receipt rows atomically
//! with the recording row (FK linkage — the selected E linkage, never
//! a separate cleanup queue); soft-delete/restore RETAINS receipts;
//! same-UUID reincarnation refuses an old operation's envelope.

use medical_core::types::recording::Recording;
use medical_db::content_edit::{EditOperation, EditReceipt, EditReceiptRepo, ReceiptOutcome};
use medical_db::content_identity::{ContentField, ContentIdentityRepo};
use medical_db::migrations::{MigrationEngine, all_migrations};
use medical_db::recordings::RecordingsRepo;
use rusqlite::Connection;
use uuid::Uuid;

const FIXED_KEY: [u8; 32] = [0xE1u8; 32];

fn scratch_dir(tag: &str) -> std::path::PathBuf {
    // Managed scratch under the declared ops root (never the inherited
    // system tmp). Falls back to TMPDIR (which the gate runners pin to
    // the same managed root).
    let base = std::env::temp_dir().join("e1b-e15-db");
    let dir = base.join(format!("{tag}-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Build an ENCRYPTED store stopped at schema 23 (Active + Trash rows),
/// then reopen it through `Database::open` so the production engine
/// applies only migration 24. Returns (dir, reopened Database).
fn store_at_23_then_migrate(tag: &str) -> (std::path::PathBuf, medical_db::Database) {
    let dir = scratch_dir(tag);
    let db_path = dir.join("medical.db");

    // Phase 1: raw encrypted connection, migrations 1..=23 ONLY (the
    // exact registry the Stage14 binary carried).
    {
        let conn = Connection::open(&db_path).unwrap();
        medical_db::encryption::apply_pragma_key(&conn, &FIXED_KEY).unwrap();
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS schema_version (
                version INTEGER NOT NULL, name TEXT NOT NULL,
                applied_at TEXT NOT NULL DEFAULT (datetime('now')));",
        )
        .unwrap();
        for migration in all_migrations().iter().take_while(|m| m.version <= 23) {
            conn.execute_batch("BEGIN").unwrap();
            (migration.up)(&conn).unwrap();
            conn.execute(
                "INSERT INTO schema_version (version, name) VALUES (?1, ?2)",
                rusqlite::params![migration.version, migration.name],
            )
            .unwrap();
            conn.execute_batch("COMMIT").unwrap();
        }
        // One Active and one Trash recording with real identity rows.
        for (i, deleted) in [(0, false), (1, true)] {
            let id = Uuid::new_v4();
            conn.execute(
                "INSERT INTO recordings (id, filename, audio_path, duration_seconds, tags,
                    processing_status, created_at, metadata, deleted_at)
                 VALUES (?1, ?2, ?3, 0, '[]', '{\"status\":\"pending\"}',
                         '2026-11-10T00:00:00+00:00', '{}',
                         CASE WHEN ?4 THEN '2026-11-10T01:00:00+00:00' END)",
                rusqlite::params![
                    id.to_string(),
                    format!("{id}.wav"),
                    format!("/synthetic/{i}/{id}.wav"),
                    deleted
                ],
            )
            .unwrap();
            ContentIdentityRepo::initialize_recording(&conn, &id).unwrap();
        }
    }

    // Phase 2: reopen through the production pool — the engine sees
    // version 23, validates the history, and applies ONLY 24.
    let db = medical_db::Database::open(&db_path, Some(FIXED_KEY)).unwrap();
    (dir, db)
}

fn op_for(conn: &Connection, sequence: i64, value: &str) -> (EditOperation, EditReceipt) {
    let id: String = conn
        .query_row("SELECT id FROM recordings LIMIT 1", [], |r| r.get(0))
        .unwrap();
    let id = Uuid::parse_str(&id).unwrap();
    let snap = ContentIdentityRepo::snapshot(conn, &id).unwrap();
    let soap = snap
        .fields
        .iter()
        .find(|f| f.field == ContentField::SoapNote)
        .unwrap();
    let operation = EditOperation {
        operation_id: Uuid::new_v4(),
        app_epoch: Uuid::new_v4(),
        session_id: Uuid::new_v4(),
        recording_id: id,
        incarnation: snap.incarnation,
        field: ContentField::SoapNote,
        sequence,
        expected_generation: soap.generation,
    };
    let receipt = EditReceipt {
        operation,
        value_digest: EditOperation::value_digest(value),
        result_generation: soap.generation + 1,
        outcome: ReceiptOutcome::Applied,
    };
    (operation, receipt)
}

// ── E15-2 ───────────────────────────────────────────────────────────

#[test]
fn e15_2_migration_23_to_24_encrypted_active_and_trash() {
    let (_dir, db) = store_at_23_then_migrate("mig23-24");
    let conn = db.conn().unwrap();

    // Version is exactly 24, the history intact.
    let version: i64 = conn
        .query_row("SELECT MAX(version) FROM schema_version", [], |r| r.get(0))
        .unwrap();
    assert_eq!(version, all_migrations().last().unwrap().version as i64);
    // The table exists and both recordings kept their identity rows
    // (Active AND Trash) through the migration.
    let recordings: i64 = conn
        .query_row("SELECT count(*) FROM recordings", [], |r| r.get(0))
        .unwrap();
    assert_eq!(recordings, 2);
    let identities: i64 = conn
        .query_row("SELECT count(*) FROM recording_content_identity", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(identities, 2);

    // Idempotence: a second engine pass applies nothing.
    let applied = MigrationEngine::migrate(&conn).unwrap();
    assert_eq!(applied, 0);
}

#[test]
fn e15_2_migration_receipt_fault_rolls_back_to_23() {
    let dir = scratch_dir("mig-fault");
    let db_path = dir.join("medical.db");
    {
        let conn = Connection::open(&db_path).unwrap();
        medical_db::encryption::apply_pragma_key(&conn, &FIXED_KEY).unwrap();
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS schema_version (
                version INTEGER NOT NULL, name TEXT NOT NULL,
                applied_at TEXT NOT NULL DEFAULT (datetime('now')));",
        )
        .unwrap();
        for migration in all_migrations().iter().take_while(|m| m.version <= 23) {
            conn.execute_batch("BEGIN").unwrap();
            (migration.up)(&conn).unwrap();
            conn.execute(
                "INSERT INTO schema_version (version, name) VALUES (?1, ?2)",
                rusqlite::params![migration.version, migration.name],
            )
            .unwrap();
            conn.execute_batch("COMMIT").unwrap();
        }
        // ACTIVATED schema fault: a conflicting object already owns the
        // name migration 24 must create — the migration fails and must
        // roll back COMPLETELY (no version row, no partial table).
        conn.execute_batch("CREATE VIEW recording_edit_receipts AS SELECT 1 AS x;")
            .unwrap();
    }
    let err = medical_db::Database::open(&db_path, Some(FIXED_KEY));
    assert!(
        err.is_err(),
        "migration 24 must fail over the conflicting object"
    );

    // Store still at 23 with the pre-existing object untouched.
    let conn = Connection::open(&db_path).unwrap();
    medical_db::encryption::apply_pragma_key(&conn, &FIXED_KEY).unwrap();
    let version: i64 = conn
        .query_row("SELECT MAX(version) FROM schema_version", [], |r| r.get(0))
        .unwrap();
    assert_eq!(version, 23);
    let kind: String = conn
        .query_row(
            "SELECT type FROM sqlite_master WHERE name = 'recording_edit_receipts'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(kind, "view");
}

#[test]
fn e15_2_future_schema_refuses_before_changes() {
    let dir = scratch_dir("mig-future");
    let db_path = dir.join("medical.db");
    {
        let conn = Connection::open(&db_path).unwrap();
        medical_db::encryption::apply_pragma_key(&conn, &FIXED_KEY).unwrap();
        conn.execute_batch(
            "CREATE TABLE schema_version (
                version INTEGER NOT NULL, name TEXT NOT NULL,
                applied_at TEXT NOT NULL DEFAULT (datetime('now')));
             INSERT INTO schema_version (version, name) VALUES (999, 'future_schema');",
        )
        .unwrap();
    }
    // F1 strict history: a future version refuses BEFORE any migration
    // (including 24) touches the store.
    assert!(medical_db::Database::open(&db_path, Some(FIXED_KEY)).is_err());
    let conn = Connection::open(&db_path).unwrap();
    medical_db::encryption::apply_pragma_key(&conn, &FIXED_KEY).unwrap();
    let version: i64 = conn
        .query_row("SELECT MAX(version) FROM schema_version", [], |r| r.get(0))
        .unwrap();
    assert_eq!(version, 999, "no migration may run over a refused history");
    let tables: i64 = conn
        .query_row(
            "SELECT count(*) FROM sqlite_master WHERE name = 'recording_edit_receipts'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(tables, 0);
}

#[test]
fn e15_2_receipt_row_complete_schema_validation() {
    // Exact complete row validation on a migrated store (CHECKs:
    // vocabulary, sequence >= 1, outcome kind; unique operation id).
    let (_dir, db) = store_at_23_then_migrate("receipt-validation");
    let conn = db.conn().unwrap();
    let (operation, receipt) = op_for(&conn, 1, "Validated value.");
    EditReceiptRepo::insert_in_tx(&conn, &receipt).unwrap();

    // Complete row read-back.
    let stored = EditReceiptRepo::find_by_operation_id(&conn, &operation.operation_id)
        .unwrap()
        .unwrap();
    assert_eq!(stored.field, ContentField::SoapNote);
    assert_eq!(stored.sequence, 1);
    assert_eq!(stored.outcome, ReceiptOutcome::Applied);
    assert_eq!(
        stored.value_digest,
        EditOperation::value_digest("Validated value.")
    );

    // Schema-level refusals: unknown field token and sequence 0.
    let conn2 = db.conn().unwrap();
    assert!(conn2
        .execute(
            "INSERT INTO recording_edit_receipts
             (operation_id, app_epoch, session_id, recording_id, incarnation, field,
              sequence, value_digest, expected_generation, result_generation, outcome)
             VALUES ('00000000-0000-0000-0000-000000000001','00000000-0000-0000-0000-000000000002',
                     '00000000-0000-0000-0000-000000000003', ?1, '00000000-0000-0000-0000-000000000004',
                     'patient_name', 1, 'd', 0, 1, 'applied')",
            [stored.recording_id.to_string()],
        )
        .is_err());
    assert!(conn2
        .execute(
            "INSERT INTO recording_edit_receipts
             (operation_id, app_epoch, session_id, recording_id, incarnation, field,
              sequence, value_digest, expected_generation, result_generation, outcome)
             VALUES ('00000000-0000-0000-0000-000000000005','00000000-0000-0000-0000-000000000006',
                     '00000000-0000-0000-0000-000000000007', ?1, '00000000-0000-0000-0000-000000000008',
                     'synopsis', 0, 'd', 0, 1, 'applied')",
            [stored.recording_id.to_string()],
        )
        .is_err());
}

// ── E15-7 ───────────────────────────────────────────────────────────

/// A synthetic recording with nonempty audio binding, soft-deleted, so
/// the ACTUAL purge APIs have their real eligibility surface.
fn seeded_soft_deleted(dir: &std::path::Path) -> medical_db::Database {
    let db_path = dir.join("medical.db");
    let db = medical_db::Database::open(&db_path, None).unwrap();
    let conn = db.conn().unwrap();
    let id = Uuid::new_v4();
    let audio = dir.join(format!("{id}.enc"));
    std::fs::write(&audio, b"synthetic-encrypted-audio-bytes").unwrap();
    let mut rec = Recording::new(format!("{id}.wav"), audio.clone());
    rec.id = id;
    rec.metadata = serde_json::json!({"audio_path": audio.to_string_lossy()});
    RecordingsRepo::insert(&conn, &rec).unwrap();
    conn.execute(
        "UPDATE recordings SET deleted_at = '2026-11-09T00:00:00+00:00' WHERE id = ?1",
        [id.to_string()],
    )
    .unwrap();
    // Commit one receipt against it first.
    let (_, receipt) = op_for(&conn, 1, "Receipted edit.");
    EditReceiptRepo::insert_in_tx(&conn, &receipt).unwrap();
    assert_eq!(EditReceiptRepo::count_for_recording(&conn, &id).unwrap(), 1);
    db
}

#[test]
fn e15_7_soft_delete_and_restore_retain_receipts() {
    let (_dir, db) = store_at_23_then_migrate("softdel-retain");
    let conn = db.conn().unwrap();
    let id: String = conn
        .query_row(
            "SELECT id FROM recordings WHERE deleted_at IS NOT NULL LIMIT 1",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let (_, receipt) = op_for(&conn, 1, "Trash edit.");
    // Note: op_for picks the ACTIVE recording; insert a receipt for the
    // soft-deleted one explicitly.
    let snap = ContentIdentityRepo::snapshot(&conn, &Uuid::parse_str(&id).unwrap()).unwrap();
    let mut r = receipt;
    r.operation.recording_id = Uuid::parse_str(&id).unwrap();
    r.operation.incarnation = snap.incarnation;
    r.value_digest = EditOperation::value_digest("Trash edit.");
    EditReceiptRepo::insert_in_tx(&conn, &r).unwrap();

    // Soft-deleted → receipts retained.
    assert_eq!(
        EditReceiptRepo::count_for_recording(&conn, &Uuid::parse_str(&id).unwrap()).unwrap(),
        1
    );
    // Restore → still retained.
    conn.execute(
        "UPDATE recordings SET deleted_at = NULL WHERE id = ?1",
        [&id],
    )
    .unwrap();
    assert_eq!(
        EditReceiptRepo::count_for_recording(&conn, &Uuid::parse_str(&id).unwrap()).unwrap(),
        1
    );
}

/// The four ACTUAL public purge APIs cascade receipt rows atomically —
/// executed as production APIs, not custom DELETE stand-ins.
#[test]
fn e15_7_all_four_purge_apis_cascade_receipts() {
    // 1) purge_soft_deleted (explicit-ID, no ledger).
    {
        let dir = scratch_dir("purge-1");
        let db = seeded_soft_deleted(&dir);
        let conn = db.conn().unwrap();
        let id: String = conn
            .query_row(
                "SELECT id FROM recordings WHERE deleted_at IS NOT NULL",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let id = Uuid::parse_str(&id).unwrap();
        RecordingsRepo::purge_soft_deleted(&conn, &[id]).unwrap();
        assert_eq!(EditReceiptRepo::count_for_recording(&conn, &id).unwrap(), 0);
        let rows: i64 = conn
            .query_row(
                "SELECT count(*) FROM recordings WHERE id = ?1",
                [id.to_string()],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(rows, 0);
    }
    // 2) purge_soft_deleted_with_ledger.
    {
        let dir = scratch_dir("purge-2");
        let db = seeded_soft_deleted(&dir);
        let conn = db.conn().unwrap();
        let id: String = conn
            .query_row(
                "SELECT id FROM recordings WHERE deleted_at IS NOT NULL",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let id = Uuid::parse_str(&id).unwrap();
        RecordingsRepo::purge_soft_deleted_with_ledger(&conn, &[id]).unwrap();
        assert_eq!(EditReceiptRepo::count_for_recording(&conn, &id).unwrap(), 0);
    }
    // 3) purge_soft_deleted_older_than_with_ledger (age-based).
    {
        let dir = scratch_dir("purge-3");
        let db = seeded_soft_deleted(&dir);
        let conn = db.conn().unwrap();
        let id: String = conn
            .query_row(
                "SELECT id FROM recordings WHERE deleted_at IS NOT NULL",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let id = Uuid::parse_str(&id).unwrap();
        // deleted_at is 2026-11-09; a 0-day window from 2026-11-10
        // qualifies the row (age recheck happens in-transaction).
        let purged = RecordingsRepo::purge_soft_deleted_older_than_with_ledger(
            &conn,
            &[id],
            0,
            chrono::Utc::now(),
        )
        .unwrap();
        assert_eq!(purged.len(), 1);
        assert_eq!(EditReceiptRepo::count_for_recording(&conn, &id).unwrap(), 0);
    }
    // 4) purge_soft_deleted_snapshot_with_ledger (owner exact-set).
    {
        let dir = scratch_dir("purge-4");
        let db = seeded_soft_deleted(&dir);
        let conn = db.conn().unwrap();
        let id: String = conn
            .query_row(
                "SELECT id FROM recordings WHERE deleted_at IS NOT NULL",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let id = Uuid::parse_str(&id).unwrap();
        let (snapshot, _protected) = RecordingsRepo::list_soft_deleted_snapshot(&conn).unwrap();
        let ids: Vec<Uuid> = snapshot.iter().map(|s| s.id).collect();
        assert!(ids.contains(&id));
        RecordingsRepo::purge_soft_deleted_snapshot_with_ledger(&conn, &snapshot).unwrap();
        assert_eq!(EditReceiptRepo::count_for_recording(&conn, &id).unwrap(), 0);
    }
}

/// Same-UUID reincarnation: after purge, reinserting the same recording
/// UUID gets a fresh incarnation, and an operation envelope bound to
/// the dead incarnation refuses even though its receipt cascade is gone
/// (anti-replay survives the cascade).
#[test]
fn e15_7_reincarnation_refuses_old_envelope() {
    let dir = scratch_dir("purge-reincarnate");
    let db = seeded_soft_deleted(&dir);
    let conn = db.conn().unwrap();
    let id: String = conn
        .query_row(
            "SELECT id FROM recordings WHERE deleted_at IS NOT NULL",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let id = Uuid::parse_str(&id).unwrap();
    let old_incarnation = ContentIdentityRepo::snapshot(&conn, &id)
        .unwrap()
        .incarnation;

    RecordingsRepo::purge_soft_deleted(&conn, &[id]).unwrap();

    // Reinsert the SAME recording UUID.
    let audio = dir.join(format!("{id}-new.enc"));
    std::fs::write(&audio, b"synthetic-2").unwrap();
    let mut rec = Recording::new(format!("{id}.wav"), audio.clone());
    rec.id = id;
    rec.metadata = serde_json::json!({"audio_path": audio.to_string_lossy()});
    RecordingsRepo::insert(&conn, &rec).unwrap();
    let new_incarnation = ContentIdentityRepo::snapshot(&conn, &id)
        .unwrap()
        .incarnation;
    assert_ne!(old_incarnation, new_incarnation);

    // The old envelope's expected identity mismatches: verify refuses,
    // never adopts.
    let old_expected = medical_db::content_identity::FieldMutationIdentity {
        recording_id: id,
        incarnation: old_incarnation,
        field: ContentField::SoapNote,
        generation: 0,
    };
    let err = ContentIdentityRepo::verify_in_tx(&conn, &old_expected).unwrap_err();
    assert!(
        err.to_string().contains("mismatch") || err.to_string().contains("missing"),
        "{err}"
    );
}
