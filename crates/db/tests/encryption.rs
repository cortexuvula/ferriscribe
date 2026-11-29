use medical_db::encryption::{apply_pragma_key, is_plaintext_db, migrate_plaintext_to_encrypted};
use medical_db::family_transition::TransitionSecretStore;
use medical_db::ownership::LeaseMode;
use rusqlite::Connection;
use std::collections::HashMap;
use std::sync::Mutex;
use tempfile::tempdir;

const PRIMARY: &str = "db-key";

/// Synthetic in-memory protected store (the caller-supplied secret
/// operations layer; production wraps the OS keychain).
#[derive(Default)]
struct MemStore {
    secrets: Mutex<HashMap<String, [u8; 32]>>,
}

impl MemStore {
    fn primary(&self) -> Option<[u8; 32]> {
        self.secrets.lock().unwrap().get(PRIMARY).copied()
    }
}

impl TransitionSecretStore for MemStore {
    fn secret_get(&self, account: &str) -> Result<Option<[u8; 32]>, String> {
        Ok(self.secrets.lock().unwrap().get(account).copied())
    }
    fn secret_set(&self, account: &str, key: [u8; 32]) -> Result<(), String> {
        self.secrets
            .lock()
            .unwrap()
            .insert(account.to_string(), key);
        Ok(())
    }
    fn secret_delete(&self, account: &str) -> Result<(), String> {
        self.secrets.lock().unwrap().remove(account);
        Ok(())
    }
}

/// A data dir holding a plaintext `medical.db` plus a borrowed AppOwner
/// proof over it (startup semantics: the app already owns the directory
/// before the conversion; the migration BORROWS that proof and never
/// acquires a lease of its own).
fn fixture(db_seed_sql: &str) -> (tempfile::TempDir, std::path::PathBuf, MemStore) {
    let dir = tempdir().unwrap();
    let data = dir.path().join("data");
    std::fs::create_dir_all(&data).unwrap();
    let conn = Connection::open(data.join("medical.db")).unwrap();
    conn.execute_batch(db_seed_sql).unwrap();
    drop(conn);
    let store = MemStore::default();
    (dir, data, store)
}

fn app_owner(data: &std::path::Path) -> medical_db::ownership::DataDirLease {
    medical_db::ownership::try_acquire_exclusive(data, LeaseMode::AppOwner)
        .expect("borrowed AppOwner proof over the fixture data dir")
}

#[test]
fn migration_happy_path_preserves_row_counts() {
    let (_dir, data, store) = fixture(
        "CREATE TABLE recordings (id TEXT, transcript TEXT);
         INSERT INTO recordings VALUES ('r1', 'hello'), ('r2', 'world');
         CREATE TABLE notes (id INTEGER, body TEXT);
         INSERT INTO notes VALUES (1, 'note one'), (2, 'note two'), (3, 'note three');",
    );
    let db_path = data.join("medical.db");
    let lease = app_owner(&data);

    let outcome =
        migrate_plaintext_to_encrypted(&db_path, &lease, &store, PRIMARY).expect("migration");
    assert_eq!(outcome.encrypted_path, db_path);
    assert!(!is_plaintext_db(&db_path).unwrap(), "encrypted now");

    // Open with the RETURNED candidate key, verify row counts and content.
    let conn = Connection::open(&db_path).unwrap();
    apply_pragma_key(&conn, &outcome.db_key).unwrap();
    let recordings_count: i64 = conn
        .query_row("SELECT count(*) FROM recordings", [], |row| row.get(0))
        .unwrap();
    assert_eq!(recordings_count, 2);
    let notes_count: i64 = conn
        .query_row("SELECT count(*) FROM notes", [], |row| row.get(0))
        .unwrap();
    assert_eq!(notes_count, 3);

    // Verify a row's content too — make sure we're not just counting empty rows.
    let transcript: String = conn
        .query_row(
            "SELECT transcript FROM recordings WHERE id = 'r1'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(transcript, "hello");

    // D4 (Stage12): the private plaintext recovery copy is deliberately
    // RETAINED (backup_deleted=false) and the primary key was committed.
    assert!(!outcome.backup_deleted);
    assert!(outcome.plaintext_recovery_copy.is_some());
    assert_eq!(store.primary(), Some(outcome.db_key));
}

#[test]
fn migration_is_idempotent_check_via_is_plaintext_db() {
    // Migration is gated by the boot flow on is_plaintext_db. After encryption,
    // is_plaintext_db returns false, so the boot flow won't re-migrate.
    let (_dir, data, store) = fixture("CREATE TABLE t (x); INSERT INTO t VALUES (1);");
    let db_path = data.join("medical.db");
    let lease = app_owner(&data);
    migrate_plaintext_to_encrypted(&db_path, &lease, &store, PRIMARY).expect("first migration");
    assert!(!is_plaintext_db(&db_path).unwrap(), "encrypted now");
    // The boot flow uses is_plaintext_db() to decide whether to migrate, so
    // the second-launch behavior is "skip migration entirely". We verify the
    // signal here rather than calling migrate again (which would fail because
    // the DB is no longer plaintext).
}

#[test]
fn migration_preserves_indices_and_views() {
    let (_dir, data, store) = fixture(
        "CREATE TABLE recordings (id TEXT PRIMARY KEY, transcript TEXT);
         CREATE INDEX idx_recordings_transcript ON recordings(transcript);
         CREATE VIEW recordings_view AS SELECT id FROM recordings;
         INSERT INTO recordings VALUES ('r1', 'hello world');",
    );
    let db_path = data.join("medical.db");
    let lease = app_owner(&data);
    let outcome =
        migrate_plaintext_to_encrypted(&db_path, &lease, &store, PRIMARY).expect("migration");

    let conn = Connection::open(&db_path).unwrap();
    apply_pragma_key(&conn, &outcome.db_key).unwrap();

    // Index survived — query plan check.
    let mut stmt = conn
        .prepare("SELECT name FROM sqlite_master WHERE type='index' AND tbl_name='recordings'")
        .unwrap();
    let indices: Vec<String> = stmt
        .query_map([], |row| row.get::<_, String>(0))
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert!(
        indices.iter().any(|n| n == "idx_recordings_transcript"),
        "index should survive migration; got: {indices:?}"
    );

    // View survived.
    let view_count: i64 = conn
        .query_row("SELECT count(*) FROM recordings_view", [], |row| row.get(0))
        .unwrap();
    assert_eq!(view_count, 1);
}

/// Q2/D2: a mismatched proof (a lease over a DIFFERENT canonical
/// directory) must refuse before any mutation — the migration borrows the
/// caller's exclusive proof and never acquires its own.
#[test]
fn migration_with_mismatched_proof_refuses_without_mutation() {
    let (_dir, data, store) = fixture("CREATE TABLE t (x); INSERT INTO t VALUES (1);");
    let other = tempdir().unwrap();
    let wrong_lease =
        medical_db::ownership::try_acquire_exclusive(other.path(), LeaseMode::AppOwner).unwrap();
    let db_path = data.join("medical.db");
    let before = std::fs::read(&db_path).unwrap();
    let result = migrate_plaintext_to_encrypted(&db_path, &wrong_lease, &store, PRIMARY);
    assert!(result.is_err(), "a proof from another data dir must refuse");
    assert_eq!(
        std::fs::read(&db_path).unwrap(),
        before,
        "nothing was mutated under a mismatched proof"
    );
    assert_eq!(store.primary(), None, "no key committed");
}
