//! SQLite connection pool with WAL mode and sensible defaults.

use std::path::Path;
use std::sync::Arc;

use r2d2::Pool;
use r2d2_sqlite::SqliteConnectionManager;
use rusqlite::Connection;
use zeroize::{Zeroize, Zeroizing};

use crate::durability::DurabilityPolicy;
use crate::{DbError, DbResult};

/// Shared connection pool type.
///
/// Wraps `r2d2::Pool<SqliteConnectionManager>`. File-backed pools use
/// `max_size=8`; in-memory pools use `max_size=1`.
pub type DbPool = Pool<SqliteConnectionManager>;

/// A pooled connection checked out from [`DbPool`].
///
/// Automatically returns to the pool when dropped. Bound to the thread that
/// checked it out.
pub type PooledConnection = r2d2::PooledConnection<SqliteConnectionManager>;

fn apply_pragmas(conn: &Connection, policy: DurabilityPolicy) -> Result<(), rusqlite::Error> {
    conn.execute_batch(
        "PRAGMA busy_timeout=5000;
         PRAGMA journal_mode=WAL;
         PRAGMA foreign_keys=ON;
         PRAGMA secure_delete=ON;
         PRAGMA temp_store=MEMORY;",
    )?;
    conn.pragma_update(None, "synchronous", policy.synchronous())
}

/// Create a file-backed connection pool with WAL mode enabled.
///
/// When `db_key` is `Some`, the pool applies `PRAGMA key="x'<hex>'"` on every
/// new connection before the standard pragmas, so the file is opened as a
/// SQLCipher-encrypted database.
///
/// Standard pragmas applied to every connection:
/// - `journal_mode=WAL`
/// - `synchronous=NORMAL`
/// - `foreign_keys=ON`
/// - `busy_timeout=5000`
/// - `secure_delete=ON`
///
/// # Errors
///
/// Returns [`DbError::Pool`] if the pool cannot be built.
pub fn create_pool(db_path: &Path, db_key: Option<[u8; 32]>) -> DbResult<DbPool> {
    create_pool_with_durability(db_path, db_key, DurabilityPolicy::WalNormal)
}

/// Explicit writer policy, applied after the key on every new/replacement
/// connection. This does not select a live preference or change the default.
pub fn create_pool_with_durability(
    db_path: &Path,
    db_key: Option<[u8; 32]>,
    policy: DurabilityPolicy,
) -> DbResult<DbPool> {
    let manager = file_manager(db_path, db_key, policy);
    let pool = Pool::builder()
        .max_size(8)
        .build(manager)
        .map_err(DbError::Pool)?;
    Ok(pool)
}

/// Run on every fresh connection: apply the encryption key first (if any),
/// then the standard pragmas. The key is held in a shared `Zeroizing` buffer
/// rather than a `Copy` array so it is scrubbed when the pool drops.
fn file_manager(
    db_path: &Path,
    mut db_key: Option<[u8; 32]>,
    policy: DurabilityPolicy,
) -> SqliteConnectionManager {
    let shared_key: Option<Arc<Zeroizing<[u8; 32]>>> = db_key.take().map(|mut k| {
        let wrapped = Arc::new(Zeroizing::new(k));
        k.zeroize();
        wrapped
    });
    SqliteConnectionManager::file(db_path).with_init(move |conn| {
        let key_ref = shared_key.as_deref().map(|z| &**z);
        apply_init(conn, key_ref, policy)
    })
}

fn apply_init(
    conn: &Connection,
    db_key: Option<&[u8; 32]>,
    policy: DurabilityPolicy,
) -> rusqlite::Result<()> {
    if let Some(key) = db_key {
        crate::encryption::apply_pragma_key(conn, key)?;
    }
    apply_pragmas(conn, policy)
}

/// Create an in-memory connection pool (useful for tests).
///
/// Uses `max_size=1` because each SQLite in-memory connection is a separate
/// database. Standard pragmas (WAL, foreign keys, busy timeout) are still
/// applied.
///
/// # Errors
///
/// Returns [`DbError::Pool`] if the pool cannot be built.
pub fn create_memory_pool() -> DbResult<DbPool> {
    let manager = SqliteConnectionManager::memory()
        .with_init(|conn| apply_pragmas(conn, DurabilityPolicy::WalNormal));
    let pool = Pool::builder()
        .max_size(1)
        .build(manager)
        .map_err(DbError::Pool)?;
    Ok(pool)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn e18_replacement_uses_same_production_manager_and_key_order() {
        use r2d2::ManageConnection;
        use std::sync::{
            Arc,
            atomic::{AtomicBool, AtomicUsize, Ordering},
        };
        struct RetiringManager {
            real: SqliteConnectionManager,
            retire: Arc<AtomicBool>,
            opened: Arc<AtomicUsize>,
        }
        impl ManageConnection for RetiringManager {
            type Connection = Connection;
            type Error = rusqlite::Error;
            fn connect(&self) -> Result<Connection, Self::Error> {
                let conn = self.real.connect()?;
                self.opened.fetch_add(1, Ordering::SeqCst);
                Ok(conn)
            }
            fn is_valid(&self, conn: &mut Connection) -> Result<(), Self::Error> {
                self.real.is_valid(conn)
            }
            fn has_broken(&self, _: &mut Connection) -> bool {
                self.retire.swap(false, Ordering::SeqCst)
            }
        }
        for policy in [DurabilityPolicy::WalNormal, DurabilityPolicy::WalFull] {
            let dir = tempdir().unwrap();
            let path = dir.path().join("synthetic-replacement.db");
            let retire = Arc::new(AtomicBool::new(false));
            let opened = Arc::new(AtomicUsize::new(0));
            let manager = RetiringManager {
                real: file_manager(&path, Some([0x18; 32]), policy),
                retire: Arc::clone(&retire),
                opened: Arc::clone(&opened),
            };
            // Only test retirement differs; every physical open delegates to
            // the EXACT manager factory used by create_pool_with_durability.
            let pool = Pool::builder().max_size(1).build(manager).unwrap();
            let conn = pool.get().unwrap();
            conn.execute_batch("CREATE TABLE marker(value); INSERT INTO marker VALUES (18); CREATE TEMP TABLE connection_only(value);").unwrap();
            retire.store(true, Ordering::SeqCst);
            drop(conn);
            let replacement = pool.get().unwrap();
            assert_eq!(
                opened.load(Ordering::SeqCst),
                2,
                "physical replacement, not checkout reuse"
            );
            let synchronous: i64 = replacement
                .query_row("PRAGMA synchronous", [], |r| r.get(0))
                .unwrap();
            assert_eq!(
                synchronous,
                policy.synchronous(),
                "E18_REPLACEMENT_POLICY_REQUIRED"
            );
            assert_eq!(
                replacement
                    .query_row("SELECT value FROM marker", [], |r| r.get::<_, i64>(0))
                    .unwrap(),
                18
            );
            assert!(
                replacement
                    .prepare("SELECT * FROM connection_only")
                    .is_err()
            );
        }
    }

    #[test]
    fn memory_pool_creates_and_connects() {
        let pool = create_memory_pool().expect("memory pool should be created");
        let conn = pool.get().expect("should get connection");
        let result: i64 = conn
            .query_row("SELECT 1", [], |r| r.get(0))
            .expect("simple query should work");
        assert_eq!(result, 1);
    }

    #[test]
    fn foreign_keys_enabled() {
        let pool = create_memory_pool().expect("pool");
        let conn = pool.get().expect("conn");
        let fk: i64 = conn
            .query_row("PRAGMA foreign_keys", [], |r| r.get(0))
            .expect("pragma query");
        assert_eq!(fk, 1, "foreign_keys must be ON");
    }

    #[test]
    fn file_pool_wal_mode() {
        let dir = tempdir().expect("tempdir");
        let db_path = dir.path().join("test.db");
        let pool = create_pool(&db_path, None).expect("file pool");
        let conn = pool.get().expect("conn");
        let mode: String = conn
            .query_row("PRAGMA journal_mode", [], |r| r.get(0))
            .expect("journal_mode pragma");
        assert_eq!(mode, "wal", "journal mode must be WAL");
    }

    #[test]
    fn secure_delete_enabled() {
        let mem_pool = create_memory_pool().expect("memory pool");
        let mem_conn = mem_pool.get().expect("mem conn");
        let mem_sd: i64 = mem_conn
            .query_row("PRAGMA secure_delete", [], |r| r.get(0))
            .expect("pragma secure_delete");
        assert_eq!(mem_sd, 1, "secure_delete must be ON for memory pools");

        let dir = tempdir().expect("tempdir");
        let db_path = dir.path().join("sd.db");
        let file_pool = create_pool(&db_path, None).expect("file pool");
        let file_conn = file_pool.get().expect("file conn");
        let file_sd: i64 = file_conn
            .query_row("PRAGMA secure_delete", [], |r| r.get(0))
            .expect("pragma secure_delete");
        assert_eq!(file_sd, 1, "secure_delete must be ON for file pools");
    }

    #[test]
    fn temp_store_is_memory() {
        // SQLite PRAGMA temp_store values: 0 = DEFAULT, 1 = FILE, 2 = MEMORY.
        let mem_pool = create_memory_pool().expect("memory pool");
        let mem_conn = mem_pool.get().expect("mem conn");
        let mem_ts: i64 = mem_conn
            .query_row("PRAGMA temp_store", [], |r| r.get(0))
            .expect("pragma temp_store");
        assert_eq!(mem_ts, 2, "temp_store must be MEMORY for memory pools");

        let dir = tempdir().expect("tempdir");
        let db_path = dir.path().join("ts.db");
        let file_pool = create_pool(&db_path, None).expect("file pool");
        let file_conn = file_pool.get().expect("file conn");
        let file_ts: i64 = file_conn
            .query_row("PRAGMA temp_store", [], |r| r.get(0))
            .expect("pragma temp_store");
        assert_eq!(file_ts, 2, "temp_store must be MEMORY for file pools");
    }

    #[test]
    fn pool_init_waits_for_active_writer_via_busy_timeout_before_wal() {
        use std::sync::{Arc, Barrier};
        use std::time::Duration;

        let dir = tempdir().expect("tempdir");
        let db_path = dir.path().join("contended.db");

        // Seed a non-WAL (default rollback-journal) file so the new pool's
        // `PRAGMA journal_mode=WAL` actually requires a write lock on init.
        let holder = Connection::open(&db_path).expect("open holder");
        holder
            .execute_batch("CREATE TABLE t(x INTEGER); INSERT INTO t VALUES (1);")
            .expect("seed table");
        holder.execute_batch("BEGIN EXCLUSIVE").expect("lock db");

        let barrier = Arc::new(Barrier::new(2));
        let barrier_bg = Arc::clone(&barrier);
        let db_path_bg = db_path.clone();

        let init_thread = std::thread::spawn(move || {
            barrier_bg.wait();
            let pool = create_pool(&db_path_bg, None)?;
            let conn = pool.get()?;
            let mode: String = conn.query_row("PRAGMA journal_mode", [], |r| r.get(0))?;
            Ok::<String, DbError>(mode)
        });

        // Synchronize start, keep the exclusive lock briefly so the pool init
        // hits SQLITE_BUSY and must rely on busy_timeout running before WAL.
        barrier.wait();
        std::thread::sleep(Duration::from_millis(120));
        holder.execute_batch("COMMIT").expect("release lock");
        drop(holder);

        let mode = init_thread
            .join()
            .expect("join init thread")
            .expect("pool init should wait for busy_timeout instead of failing SQLITE_BUSY");
        assert_eq!(mode, "wal");
    }
}
