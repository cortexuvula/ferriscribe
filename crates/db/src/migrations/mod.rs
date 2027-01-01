//! Migration engine for the medical-db crate.
//!
//! Migrations are identified by a monotonically-increasing version number.
//! Applied migrations are recorded in the `schema_version` table so that
//! re-running the engine is idempotent.

pub mod m001_initial;
pub mod m002_rag_tables;
pub mod m003_vocabulary;
pub mod m004_generations;
pub mod m005_user_dictionary;
pub mod m006_letter_audiences;
pub mod m007_processing_queue_indexes;
pub mod m008_peer_discussion;
pub mod m009_soft_delete;
pub mod m010_condition_chips;
pub mod m011_condition_chip_order;
pub mod m012_encryption_pending;
pub mod m013_recording_updated_at;
pub mod m014_field_revisions;
pub mod m015_sync_state;
pub mod m016_user_dictionary_sync;
pub mod m017_condition_chip_use_count;
pub mod m018_purge_ledger;
pub mod m019_recordings_sync_cursor_index;
pub mod m020_generation_provenance;
pub mod m021_local_trash_clock;
pub mod m022_audio_artifacts;
pub mod m023_content_identities;
pub mod m024_recording_edit_receipts;
pub mod m025_recording_generated_drafts;
pub mod m026_user_dictionary_deleted_at_index;
pub mod m027_harden_builtin_letter_audiences;
pub mod m028_purge_indexes_and_ledger_watermark;

use rusqlite::Connection;

use crate::DbResult;

/// A single schema migration.
///
/// Each migration has a monotonically increasing `version` number, a
/// human-readable `name`, and an `up` function that applies the schema
/// changes. Migrations are applied in version order by
/// [`MigrationEngine::migrate`].
pub struct Migration {
    pub version: u32,
    pub name: &'static str,
    pub up: fn(&Connection) -> DbResult<()>,
}

/// Returns the complete ordered list of all known migrations.
///
/// New migrations must be appended here with the next available version
/// number. The returned slice is `'static` so it can be iterated without
/// lifetime concerns.
pub fn all_migrations() -> &'static [Migration] {
    &[
        Migration {
            version: 1,
            name: "initial_schema",
            up: m001_initial::up,
        },
        Migration {
            version: 2,
            name: "rag_tables",
            up: m002_rag_tables::up,
        },
        Migration {
            version: 3,
            name: "vocabulary",
            up: m003_vocabulary::up,
        },
        Migration {
            version: 4,
            name: "generations",
            up: m004_generations::up,
        },
        Migration {
            version: 5,
            name: "user_dictionary",
            up: m005_user_dictionary::up,
        },
        Migration {
            version: 6,
            name: "letter_audiences",
            up: m006_letter_audiences::up,
        },
        Migration {
            version: 7,
            name: "processing_queue_indexes",
            up: m007_processing_queue_indexes::up,
        },
        Migration {
            version: 8,
            name: "peer_discussion",
            up: m008_peer_discussion::up,
        },
        Migration {
            version: 9,
            name: "soft_delete",
            up: m009_soft_delete::up,
        },
        Migration {
            version: 10,
            name: "condition_chips",
            up: m010_condition_chips::up,
        },
        Migration {
            version: 11,
            name: "condition_chip_order",
            up: m011_condition_chip_order::up,
        },
        Migration {
            version: 12,
            name: "encryption_pending",
            up: m012_encryption_pending::up,
        },
        Migration {
            version: 13,
            name: "recording_updated_at",
            up: m013_recording_updated_at::up,
        },
        Migration {
            version: 14,
            name: "field_revisions",
            up: m014_field_revisions::up,
        },
        Migration {
            version: 15,
            name: "sync_state",
            up: m015_sync_state::up,
        },
        Migration {
            version: 16,
            name: "user_dictionary_sync",
            up: m016_user_dictionary_sync::up,
        },
        Migration {
            version: 17,
            name: "condition_chip_use_count",
            up: m017_condition_chip_use_count::up,
        },
        Migration {
            version: 18,
            name: "purge_ledger",
            up: m018_purge_ledger::up,
        },
        Migration {
            version: 19,
            name: "recordings_sync_cursor_index",
            up: m019_recordings_sync_cursor_index::up,
        },
        Migration {
            version: 20,
            name: "generation_provenance",
            up: m020_generation_provenance::up,
        },
        Migration {
            version: 21,
            name: "local_trash_clock",
            up: m021_local_trash_clock::up,
        },
        Migration {
            version: 22,
            name: "audio_artifacts",
            up: m022_audio_artifacts::up,
        },
        Migration {
            version: 23,
            name: "content_identities",
            up: m023_content_identities::up,
        },
        Migration {
            version: 24,
            name: "recording_edit_receipts",
            up: m024_recording_edit_receipts::up,
        },
        Migration {
            version: 25,
            name: "recording_generated_drafts",
            up: m025_recording_generated_drafts::up,
        },
        Migration {
            version: 26,
            name: "user_dictionary_deleted_at_index",
            up: m026_user_dictionary_deleted_at_index::up,
        },
        Migration {
            version: 27,
            name: "harden_builtin_letter_audiences",
            up: m027_harden_builtin_letter_audiences::up,
        },
        Migration {
            version: 28,
            name: "purge_indexes_and_ledger_watermark",
            up: m028_purge_indexes_and_ledger_watermark::up,
        },
    ]
}

/// Manages applying pending migrations in order.
///
/// The engine records applied migration versions in the `schema_version`
/// table, making re-runs idempotent. Call [`migrate`](Self::migrate) once
/// at application startup.
pub struct MigrationEngine;

impl MigrationEngine {
    /// Ensure the `schema_version` table exists, then apply every migration
    /// whose version is greater than the currently recorded version.
    ///
    /// Returns the number of newly applied migrations (0 if already
    /// up-to-date).
    ///
    /// # Errors
    ///
    /// Returns [`DbError::Sqlite`](crate::DbError::Sqlite) or
    /// [`DbError::Migration`](crate::DbError::Migration) if any migration
    /// fails. Each migration runs inside a transaction; a mid-migration
    /// failure rolls back so the DB is never left half-applied.
    pub fn migrate(conn: &Connection) -> DbResult<u32> {
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS schema_version (
                version     INTEGER NOT NULL,
                name        TEXT NOT NULL,
                applied_at  TEXT NOT NULL DEFAULT (datetime('now'))
            );",
        )?;

        // F1 (DB-safety plan 2026-11-05): validate the recorded history
        // BEFORE deriving the current version or applying anything. A
        // future version, an unknown version, a name that disagrees with
        // this registry, or duplicate rows mean the store was written by a
        // different (newer/foreign) binary and must be refused rather than
        // "migrated" — re-running old migrations over a newer schema, or
        // silently accepting a lying history, both risk clinical data.
        Self::validate_applied_history(conn)?;

        let current = Self::current_version(conn)?;
        let mut applied = 0u32;

        for migration in all_migrations() {
            if migration.version > current {
                // Wrap each migration in an RAII-guarded IMMEDIATE transaction
                // (or nested SAVEPOINT when already inside an outer tx) so a
                // mid-batch failure, commit failure, or panic rolls back
                // cleanly without poisoning a pooled connection.
                crate::with_immediate_tx_or_savepoint(conn, "fs_apply_migration", |tx_conn| {
                    (migration.up)(tx_conn)?;
                    tx_conn.execute(
                        "INSERT INTO schema_version (version, name) VALUES (?1, ?2)",
                        rusqlite::params![migration.version, migration.name],
                    )?;
                    Ok(())
                })?;
                applied += 1;
            }
        }

        Ok(applied)
    }

    /// Returns the highest migration version that has been successfully
    /// applied, or `0` if the database is empty / the table has no rows.
    ///
    /// F1 (DB-safety plan 2026-11-05): errors from BOTH the schema-table
    /// existence probe and the `MAX(version)` read propagate to the
    /// caller. Previously each was masked with `unwrap_or`, which turned a
    /// corrupt, unreadable, or wrong-key store into "version 0 — fresh
    /// database" and made the engine re-run every migration against a
    /// database it could not actually read.
    pub fn current_version(conn: &Connection) -> DbResult<u32> {
        Self::current_version_diagnosed(conn)
            .map_err(crate::diagnostics::DiagnosticFailure::into_source)
    }

    /// Read the real history with a bounded safe projection on read failure.
    /// A genuinely absent history remains fresh; invalid/future histories are
    /// still separately refused by validate_applied_history.
    pub fn current_version_diagnosed(
        conn: &Connection,
    ) -> Result<u32, crate::diagnostics::DiagnosticFailure> {
        Self::read_current_version(conn).map_err(|error| {
            crate::diagnostics::DiagnosticFailure::new(
                crate::diagnostics::DiagnosticCategory::UnreadableHistory,
                error,
            )
        })
    }

    fn read_current_version(conn: &Connection) -> DbResult<u32> {
        // If the schema_version table doesn't exist yet this is a genuinely
        // fresh store — that single case maps to 0. Any ERROR reading
        // sqlite_master (wrong key, corruption, I/O) propagates.
        let exists: bool = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='schema_version'",
                [],
                |r| r.get::<_, i64>(0),
            )
            .map_err(|e| {
                crate::DbError::Migration(format!(
                    "cannot read sqlite_master to locate schema_version: {e}"
                ))
            })
            .map(|n| n > 0)?;

        if !exists {
            return Ok(0);
        }

        let version: u32 = conn
            .query_row(
                "SELECT COALESCE(MAX(version), 0) FROM schema_version",
                [],
                |r| r.get(0),
            )
            .map_err(|e| {
                crate::DbError::Migration(format!("cannot read MAX(version) from schema_version — the schema history is corrupt or unreadable: {e}"))
            })?;

        Ok(version)
    }

    /// Validate the recorded migration history against this binary's
    /// registry (F1, DB-safety plan 2026-11-05).
    ///
    /// Refuses, with [`DbError::Migration`]:
    /// - any recorded version NEWER than the newest known migration
    ///   (the store was written by a newer binary; this binary must not
    ///   open or "upgrade" it — downgrades are unsupported);
    /// - any recorded version this registry does not know at all;
    /// - a known version recorded under a different name than the
    ///   registry (history disagrees with this binary about what ran);
    /// - duplicate rows for the same version.
    ///
    /// A truly empty table (no rows) and any valid older prefix of the
    /// registry are accepted.
    pub fn validate_applied_history(conn: &Connection) -> DbResult<()> {
        let exists: bool = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='schema_version'",
                [],
                |r| r.get::<_, i64>(0),
            )
            .map_err(|e| {
                crate::DbError::Migration(format!(
                    "cannot read sqlite_master to locate schema_version: {e}"
                ))
            })
            .map(|n| n > 0)?;
        if !exists {
            return Ok(());
        }

        let mut stmt = conn
            .prepare("SELECT version, name FROM schema_version ORDER BY version")
            .map_err(|e| {
                crate::DbError::Migration(format!("cannot read schema_version history: {e}"))
            })?;
        let rows: Vec<(i64, String)> = stmt
            .query_map([], |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
            })
            .map_err(|e| {
                crate::DbError::Migration(format!("cannot read schema_version history: {e}"))
            })?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| {
                crate::DbError::Migration(format!("cannot read schema_version history: {e}"))
            })?;

        let registry = all_migrations();
        let max_known = registry
            .last()
            .map(|m| m.version)
            .expect("registry is non-empty by construction");

        let mut seen: std::collections::HashSet<u32> = std::collections::HashSet::new();
        for (idx, (version, name)) in rows.iter().enumerate() {
            let version_u32 = u32::try_from(*version).map_err(|_| {
                crate::DbError::Migration(format!(
                    "schema_version row has non-positive-integer version {version}"
                ))
            })?;
            if !seen.insert(version_u32) {
                return Err(crate::DbError::Migration(format!(
                    "schema_version has duplicate rows for version {version_u32}; the history is corrupt"
                )));
            }
            if version_u32 > max_known {
                return Err(crate::DbError::Migration(format!(
                    "database schema version {version_u32} is newer than this binary supports ({max_known}); \
                     it was created by a newer FerriScribe. Upgrade FerriScribe (or restore a backup made by a \
                     matching version) instead of opening it with an older one."
                )));
            }
            // Enforce contiguous prefix: row `idx` must match registry[idx]
            // (every version 1..=max applied with no skipped gaps).
            let Some(expected) = registry.get(idx) else {
                return Err(crate::DbError::Migration(format!(
                    "schema_version records unexpected version {version_u32}; \
                     this binary does not know that migration"
                )));
            };
            if expected.version != version_u32 {
                return Err(crate::DbError::Migration(format!(
                    "schema_version history has a gap or out-of-sequence version {version_u32} \
                     (expected contiguous version {} '{}'); the schema history is inconsistent",
                    expected.version, expected.name
                )));
            }
            if expected.name != name {
                // Never interpolate the untrusted stored `name` into errors/logs (AGENTS.md PHI rule).
                return Err(crate::DbError::Migration(format!(
                    "schema_version records version {version_u32} with a name that disagrees with \
                     this binary's registry entry '{}'; the schema history does not match this binary",
                    expected.name
                )));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::Connection;

    fn fresh() -> Connection {
        Connection::open_in_memory().unwrap()
    }

    #[test]
    fn fresh_db_version_zero() {
        let conn = fresh();
        let v = MigrationEngine::current_version(&conn).expect("version");
        assert_eq!(v, 0);
    }

    #[test]
    fn migrate_applies_all() {
        let conn = fresh();
        let applied = MigrationEngine::migrate(&conn).expect("migrate");
        assert_eq!(applied, all_migrations().len() as u32);
    }

    #[test]
    fn idempotent() {
        let conn = fresh();
        MigrationEngine::migrate(&conn).expect("first migrate");
        let second = MigrationEngine::migrate(&conn).expect("second migrate");
        assert_eq!(second, 0, "no migrations should be applied the second time");
    }

    #[test]
    fn tracks_in_schema_version() {
        let conn = fresh();
        MigrationEngine::migrate(&conn).expect("migrate");
        let v = MigrationEngine::current_version(&conn).expect("version");
        assert_eq!(v, all_migrations().last().unwrap().version);
    }

    // ── F1 (DB-safety plan 2026-11-05): strict schema diagnostics ────────
    //
    // A corrupt/unreadable schema_version must surface as an error, never
    // be silently treated as "fresh database" (version 0) — that caused
    // the engine to re-run every migration against a store it could not
    // actually read.

    #[test]
    fn current_version_propagates_corrupt_schema_table_error() {
        let conn = fresh();
        // A schema_version table with unexpected columns: the MAX(version)
        // read fails. This is the corrupt-metadata fault, not a fresh DB.
        conn.execute_batch("CREATE TABLE schema_version (bogus_column TEXT NOT NULL); INSERT INTO schema_version VALUES ('SYNTHETIC_E18_NOTE_ID_PATH_SQL_KEY_ERROR');")
            .unwrap();
        let safe = MigrationEngine::current_version_diagnosed(&conn)
            .unwrap_err()
            .diagnostic;
        assert_eq!(
            serde_json::to_value(safe).unwrap(),
            serde_json::json!({"category":"unreadable_history","count":1}),
            "E18_HISTORY_NO_RAW_FIELDS"
        );
        let err = MigrationEngine::current_version(&conn);
        assert!(
            err.is_err(),
            "a schema_version table whose version column cannot be read must error, not read as 0"
        );
    }

    #[test]
    fn migrate_refuses_future_schema_version() {
        let conn = fresh();
        conn.execute_batch(
            "CREATE TABLE schema_version (version INTEGER NOT NULL, name TEXT NOT NULL, applied_at TEXT NOT NULL DEFAULT (datetime('now')));
             INSERT INTO schema_version (version, name) VALUES (999, 'future_schema');",
        )
        .unwrap();
        let err = MigrationEngine::migrate(&conn);
        assert!(
            err.is_err(),
            "a database at schema version 999 (newer than this binary) must be refused"
        );
    }

    #[test]
    fn migrate_refuses_known_version_name_mismatch() {
        let conn = fresh();
        conn.execute_batch(
            "CREATE TABLE schema_version (version INTEGER NOT NULL, name TEXT NOT NULL, applied_at TEXT NOT NULL DEFAULT (datetime('now')));
             INSERT INTO schema_version (version, name) VALUES (1, 'not_the_initial_schema');",
        )
        .unwrap();
        let err = MigrationEngine::migrate(&conn);
        assert!(
            err.is_err(),
            "version 1 recorded under a different name than the registry must be refused"
        );
    }

    #[test]
    fn migrate_refuses_duplicate_version_rows() {
        let conn = fresh();
        conn.execute_batch(
            "CREATE TABLE schema_version (version INTEGER NOT NULL, name TEXT NOT NULL, applied_at TEXT NOT NULL DEFAULT (datetime('now')));
             INSERT INTO schema_version (version, name) VALUES (1, 'initial_schema');
             INSERT INTO schema_version (version, name) VALUES (1, 'initial_schema');",
        )
        .unwrap();
        let err = MigrationEngine::migrate(&conn);
        assert!(
            err.is_err(),
            "duplicate rows for the same version mean the history is corrupt and must be refused"
        );
    }

    #[test]
    fn current_version_propagates_wrong_key_error_on_encrypted_db() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("enc.db");
        let key_a = [0x11u8; 32];
        {
            let conn = Connection::open(&path).unwrap();
            crate::encryption::apply_pragma_key(&conn, &key_a).unwrap();
            MigrationEngine::migrate(&conn).expect("migrate under correct key");
        }
        // Re-open with the WRONG key: every read — including the
        // sqlite_master existence probe — fails. That must surface as an
        // error, not "fresh database, version 0".
        let wrong = Connection::open(&path).unwrap();
        crate::encryption::apply_pragma_key(&wrong, &[0x22u8; 32]).unwrap();
        let err = MigrationEngine::current_version(&wrong);
        let safe = MigrationEngine::current_version_diagnosed(&wrong)
            .unwrap_err()
            .diagnostic;
        assert_eq!(
            serde_json::to_value(safe).unwrap(),
            serde_json::json!({"category":"unreadable_history","count":1})
        );
        assert!(
            err.is_err(),
            "an unreadable (wrong-key) encrypted store must error, not read as a fresh DB"
        );
    }

    #[test]
    fn encrypted_fresh_store_migrates_and_reports_latest_version() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("enc.db");
        let key = [0x33u8; 32];
        {
            let conn = Connection::open(&path).unwrap();
            crate::encryption::apply_pragma_key(&conn, &key).unwrap();
            let applied = MigrationEngine::migrate(&conn).expect("encrypted migrate");
            assert_eq!(applied, all_migrations().len() as u32);
            let v = MigrationEngine::current_version(&conn).expect("version");
            assert_eq!(v, all_migrations().last().unwrap().version);
        }
        // Re-open with the correct key: idempotent, still at latest.
        let conn = Connection::open(&path).unwrap();
        crate::encryption::apply_pragma_key(&conn, &key).unwrap();
        let applied = MigrationEngine::migrate(&conn).expect("re-migrate");
        assert_eq!(
            applied, 0,
            "already-migrated encrypted store must be a no-op"
        );
        let v = MigrationEngine::current_version(&conn).expect("version");
        assert_eq!(v, all_migrations().last().unwrap().version);
    }

    #[test]
    fn migrate_commit_failure_does_not_poison_connection() {
        let mut conn = Connection::open_in_memory().unwrap();
        // Pre-create schema_version so the commit hook triggers on the first
        // migration's COMMIT rather than on CREATE TABLE IF NOT EXISTS.
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS schema_version (
                version     INTEGER NOT NULL,
                name        TEXT NOT NULL,
                applied_at  TEXT NOT NULL DEFAULT (datetime('now'))
            );",
        )
        .unwrap();

        conn.commit_hook(Some(|| true)).unwrap();
        assert!(
            MigrationEngine::migrate(&conn).is_err(),
            "commit hook rejection must fail migrate"
        );
        assert!(
            conn.is_autocommit(),
            "failed migration commit must roll back and leave conn in autocommit mode"
        );

        // Clearing the hook and retrying on the same connection must succeed cleanly.
        conn.commit_hook(None::<fn() -> bool>).unwrap();
        let applied = MigrationEngine::migrate(&conn).expect("retry migrate succeeds");
        assert_eq!(applied, all_migrations().len() as u32);
    }
}
