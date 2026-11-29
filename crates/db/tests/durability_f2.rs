//! Synthetic encrypted file-backed Stage18 witnesses. No clinical paths/keys.
use medical_db::{
    Connection,
    durability::DurabilityPolicy,
    pool::{create_pool, create_pool_with_durability},
};

fn observe(conn: &Connection, expected: i64) {
    let synchronous: i64 = conn
        .query_row("PRAGMA synchronous", [], |r| r.get(0))
        .unwrap();
    assert_eq!(synchronous, expected, "E18_FULL_FRESH_CONNECTION_REQUIRED");
    let journal: String = conn
        .query_row("PRAGMA journal_mode", [], |r| r.get(0))
        .unwrap();
    assert_eq!(journal, "wal");
    let foreign: i64 = conn
        .query_row("PRAGMA foreign_keys", [], |r| r.get(0))
        .unwrap();
    let timeout: i64 = conn
        .query_row("PRAGMA busy_timeout", [], |r| r.get(0))
        .unwrap();
    let cipher: String = conn
        .query_row("PRAGMA cipher_version", [], |r| r.get(0))
        .unwrap();
    assert_eq!((foreign, timeout), (1, 5000));
    assert!(!cipher.is_empty());
}

#[test]
fn e18_full_policy_all_eight_connections() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("synthetic.db");
    for policy in [DurabilityPolicy::WalNormal, DurabilityPolicy::WalFull] {
        let pool = create_pool_with_durability(&path, Some([0x18; 32]), policy).unwrap();
        let connections: Vec<_> = (0..8).map(|_| pool.get().unwrap()).collect();
        assert_eq!(connections.len(), 8);
        for conn in &connections {
            observe(conn, policy.synchronous());
            let _: i64 = conn
                .query_row("SELECT count(*) FROM sqlite_master", [], |r| r.get(0))
                .unwrap();
        }
        connections[0].execute_batch("CREATE TABLE IF NOT EXISTS marker(value TEXT); INSERT INTO marker VALUES ('SYNTHETIC_E18_NOTE');").unwrap();
        drop(connections);
        drop(pool);
        let reopened = create_pool_with_durability(&path, Some([0x18; 32]), policy).unwrap();
        observe(&reopened.get().unwrap(), policy.synchronous());
    }
    assert_ne!(&std::fs::read(&path).unwrap()[..16], b"SQLite format 3\0");
    let no_key =
        Connection::open_with_flags(&path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    assert!(
        no_key
            .query_row("SELECT count(*) FROM marker", [], |r| r.get::<_, i64>(0))
            .is_err()
    );
    let wrong =
        Connection::open_with_flags(&path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    medical_db::encryption::apply_pragma_key(&wrong, &[0x19; 32]).unwrap();
    assert!(
        wrong
            .query_row("SELECT count(*) FROM marker", [], |r| r.get::<_, i64>(0))
            .is_err()
    );
}

#[test]
fn e18_wrapper_preserves_observed_normal_baseline() {
    let dir = tempfile::tempdir().unwrap();
    let pool = create_pool(&dir.path().join("baseline.db"), Some([0x18; 32])).unwrap();
    let connections: Vec<_> = (0..8).map(|_| pool.get().unwrap()).collect();
    for conn in &connections {
        observe(conn, 1);
    }
    let memory = medical_db::pool::create_memory_pool().unwrap();
    let conn = memory.get().unwrap();
    let mode: String = conn
        .query_row("PRAGMA journal_mode", [], |r| r.get(0))
        .unwrap();
    assert_eq!(
        mode, "memory",
        "in-memory is not a file-backed WAL durability proof"
    );
}

#[test]
fn e18_unknown_policy_decode_refuses() {
    assert_eq!(
        serde_json::to_string(&DurabilityPolicy::WalNormal).unwrap(),
        "\"wal_normal\""
    );
    assert_eq!(
        serde_json::to_string(&DurabilityPolicy::WalFull).unwrap(),
        "\"wal_full\""
    );
    for invalid in ["\"full\"", "\"NORMAL\"", "\"wal_off\"", "null", "0", "{}"] {
        assert!(serde_json::from_str::<DurabilityPolicy>(invalid).is_err());
    }
}
