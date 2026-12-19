//! m026: partial index on `user_dictionary(deleted_at)` for tombstone pruning.
//!
//! `UserDictionaryRepo::prune_tombstones` deletes rows where
//! `deleted_at IS NOT NULL AND deleted_at < ?1`. Without this partial index
//! every prune performs a full table scan of `user_dictionary`. With it,
//! SQLite uses an index range scan over tombstones only (O(log N + K),
//! zero active rows scanned).

use rusqlite::Connection;

use crate::DbResult;

pub fn up(conn: &Connection) -> DbResult<()> {
    conn.execute(
        "CREATE INDEX IF NOT EXISTS idx_user_dictionary_deleted_at
            ON user_dictionary (deleted_at)
            WHERE deleted_at IS NOT NULL",
        [],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use crate::migrations::MigrationEngine;
    use rusqlite::Connection;

    #[test]
    fn prune_tombstones_uses_deleted_at_partial_index() {
        let conn = Connection::open_in_memory().unwrap();
        MigrationEngine::migrate(&conn).expect("migrate");

        let mut stmt = conn
            .prepare(
                "EXPLAIN QUERY PLAN
                 DELETE FROM user_dictionary
                 WHERE deleted_at IS NOT NULL AND deleted_at < ?1",
            )
            .expect("explain");
        let plan_lines: Vec<String> = stmt
            .query_map(["2026-01-01T00:00:00.000Z"], |row| row.get::<_, String>(3))
            .expect("query_map")
            .collect::<rusqlite::Result<Vec<_>>>()
            .expect("collect plan");
        assert!(
            plan_lines
                .iter()
                .any(|line| line.contains("idx_user_dictionary_deleted_at")),
            "expected EXPLAIN QUERY PLAN to use idx_user_dictionary_deleted_at, got: {plan_lines:?}"
        );
    }
}
