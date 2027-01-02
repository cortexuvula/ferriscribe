//! Migration 028: purge performance index on `recordings(audio_path)` and
//! separate arrival watermark (`recorded_at`) on `purged_recordings`.
//!
//! - `idx_recordings_audio_path`: partial index covering non-empty
//!   `audio_path` values so `merge_cleanup_intent`'s surviving-owner check
//!   (`SELECT COUNT(*) FROM recordings WHERE audio_path = ?1`) runs in
//!   O(log N) instead of a full table scan per purged recording inside the
//!   `BEGIN IMMEDIATE` purge transaction.
//! - `purged_recordings.recorded_at`: local/server arrival timestamp
//!   (RFC 3339 UTC) distinct from the logical LWW `purged_at` timestamp, so
//!   delayed/offline `PurgedRef` pushes arriving with an older `purged_at`
//!   still sort after existing peer pull cursors without distorting LWW
//!   semantics or letting a fast-clock peer starve future local purges.
//!   Nullable for backward compatibility (`COALESCE(recorded_at, purged_at)`).

use rusqlite::Connection;

use crate::DbResult;

pub fn up(conn: &Connection) -> DbResult<()> {
    conn.execute_batch(
        "CREATE INDEX IF NOT EXISTS idx_recordings_audio_path
            ON recordings(audio_path)
            WHERE audio_path IS NOT NULL AND audio_path != '';

         ALTER TABLE purged_recordings ADD COLUMN recorded_at TEXT;",
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use crate::migrations::{MigrationEngine, all_migrations};
    use rusqlite::Connection;

    #[test]
    fn adds_audio_path_index_and_recorded_at_column() {
        let conn = Connection::open_in_memory().unwrap();
        MigrationEngine::migrate(&conn).unwrap();

        let has_idx: bool = conn
            .query_row(
                "SELECT EXISTS(
                    SELECT 1 FROM sqlite_master
                    WHERE type = 'index' AND name = 'idx_recordings_audio_path'
                 )",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(has_idx, "idx_recordings_audio_path must exist");

        let has_col: bool = {
            let mut stmt = conn
                .prepare("PRAGMA table_info(purged_recordings)")
                .unwrap();
            let cols: Vec<String> = stmt
                .query_map([], |r| r.get::<_, String>(1))
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap();
            cols.iter().any(|c| c == "recorded_at")
        };
        assert!(has_col, "purged_recordings.recorded_at must exist");
    }

    #[test]
    fn upgrades_from_v27_preserving_existing_purged_rows() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE schema_version (
                version INTEGER NOT NULL,
                name TEXT NOT NULL,
                applied_at TEXT NOT NULL DEFAULT (datetime('now'))
            );",
        )
        .unwrap();
        for m in all_migrations().iter().filter(|m| m.version <= 27) {
            (m.up)(&conn).unwrap();
            conn.execute(
                "INSERT INTO schema_version (version, name) VALUES (?1, ?2)",
                rusqlite::params![m.version, m.name],
            )
            .unwrap();
        }
        conn.execute(
            "INSERT INTO purged_recordings (id, purged_at) VALUES ('legacy-id', '2026-06-01T00:00:00Z')",
            [],
        )
        .unwrap();

        let applied = MigrationEngine::migrate(&conn).unwrap();
        assert_eq!(
            applied,
            all_migrations().iter().filter(|m| m.version > 27).count() as u32
        );

        let (purged_at, recorded_at): (String, Option<String>) = conn
            .query_row(
                "SELECT purged_at, recorded_at FROM purged_recordings WHERE id = 'legacy-id'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(purged_at, "2026-06-01T00:00:00Z");
        assert_eq!(recorded_at, None);
    }
}
