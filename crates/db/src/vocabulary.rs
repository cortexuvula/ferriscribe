//! CRUD operations for the `vocabulary_entries` table.
//!
//! Vocabulary entries are find-and-replace rules applied to transcripts.
//! Each entry maps `find_text` to `replacement`, with support for categories,
//! case sensitivity, priority ordering, and enable/disable toggling.

use rusqlite::Connection;
use uuid::Uuid;

use medical_core::types::vocabulary::{VocabularyCategory, VocabularyEntry};

use crate::{DbError, DbResult};

/// Repository for medical vocabulary substitution rules.
///
/// All methods are associated functions that take a `&Connection`. Entries
/// are ordered by priority (descending) then by `find_text` length
/// (descending, so longer matches take precedence).
pub struct VocabularyRepo;

impl VocabularyRepo {
    /// List all vocabulary entries, ordered by priority DESC then
    /// `find_text` length DESC.
    pub fn list_all(conn: &Connection) -> DbResult<Vec<VocabularyEntry>> {
        let mut stmt = conn.prepare(
            "SELECT id, find_text, replacement, category, case_sensitive, priority, enabled, created_at, updated_at
             FROM vocabulary_entries
             ORDER BY priority DESC, length(find_text) DESC"
        )?;
        let rows = stmt.query_map([], Self::row_to_entry)?;
        let mut entries = Vec::new();
        for row in rows {
            entries.push(row?);
        }
        Ok(entries)
    }

    /// List only enabled vocabulary entries, ordered by priority DESC then
    /// `find_text` length DESC.
    pub fn list_enabled(conn: &Connection) -> DbResult<Vec<VocabularyEntry>> {
        let mut stmt = conn.prepare(
            "SELECT id, find_text, replacement, category, case_sensitive, priority, enabled, created_at, updated_at
             FROM vocabulary_entries
             WHERE enabled = 1
             ORDER BY priority DESC, length(find_text) DESC"
        )?;
        let rows = stmt.query_map([], Self::row_to_entry)?;
        let mut entries = Vec::new();
        for row in rows {
            entries.push(row?);
        }
        Ok(entries)
    }

    /// List entries belonging to a specific category.
    pub fn list_by_category(
        conn: &Connection,
        category: &VocabularyCategory,
    ) -> DbResult<Vec<VocabularyEntry>> {
        let mut stmt = conn.prepare(
            "SELECT id, find_text, replacement, category, case_sensitive, priority, enabled, created_at, updated_at
             FROM vocabulary_entries
             WHERE category = ?1
             ORDER BY priority DESC, length(find_text) DESC"
        )?;
        let rows = stmt.query_map([category.as_str()], Self::row_to_entry)?;
        let mut entries = Vec::new();
        for row in rows {
            entries.push(row?);
        }
        Ok(entries)
    }

    /// List only enabled entries belonging to a specific category.
    pub fn list_by_category_enabled(
        conn: &Connection,
        category: &VocabularyCategory,
    ) -> DbResult<Vec<VocabularyEntry>> {
        let mut stmt = conn.prepare(
            "SELECT id, find_text, replacement, category, case_sensitive, priority, enabled, created_at, updated_at
             FROM vocabulary_entries
             WHERE category = ?1 AND enabled = 1
             ORDER BY priority DESC, length(find_text) DESC"
        )?;
        let rows = stmt.query_map([category.as_str()], Self::row_to_entry)?;
        let mut entries = Vec::new();
        for row in rows {
            entries.push(row?);
        }
        Ok(entries)
    }

    /// Fetch a single vocabulary entry by its unique `find_text` (uses
    /// `idx_vocabulary_find_text` in O(log N) instead of scanning the table).
    ///
    /// # Errors
    ///
    /// Returns [`DbError::NotFound`] if no entry with the given `find_text` exists.
    pub fn get_by_find_text(conn: &Connection, find_text: &str) -> DbResult<VocabularyEntry> {
        conn.query_row(
            "SELECT id, find_text, replacement, category, case_sensitive, priority, enabled, created_at, updated_at
             FROM vocabulary_entries WHERE find_text = ?1",
            [find_text],
            Self::row_to_entry,
        )
        .map_err(|e| match e {
            rusqlite::Error::QueryReturnedNoRows => {
                DbError::NotFound("vocabulary entry by find_text".into())
            }
            other => DbError::Sqlite(other),
        })
    }

    /// Fetch a single vocabulary entry by its UUID.
    ///
    /// # Errors
    ///
    /// Returns [`DbError::NotFound`] if no entry with the given ID exists.
    pub fn get_by_id(conn: &Connection, id: &Uuid) -> DbResult<VocabularyEntry> {
        conn.query_row(
            "SELECT id, find_text, replacement, category, case_sensitive, priority, enabled, created_at, updated_at
             FROM vocabulary_entries WHERE id = ?1",
            [id.to_string()],
            Self::row_to_entry,
        )
        .map_err(|e| match e {
            rusqlite::Error::QueryReturnedNoRows => {
                DbError::NotFound(format!("vocabulary entry {id}"))
            }
            other => DbError::Sqlite(other),
        })
    }

    /// Insert a new vocabulary entry.
    ///
    /// # Errors
    ///
    /// Returns [`DbError::Sqlite`] on unique
    /// constraint violation (duplicate `find_text`).
    pub fn insert(conn: &Connection, entry: &VocabularyEntry) -> DbResult<()> {
        conn.execute(
            "INSERT INTO vocabulary_entries (id, find_text, replacement, category, case_sensitive, priority, enabled, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            rusqlite::params![
                entry.id.to_string(),
                entry.find_text,
                entry.replacement,
                entry.category.as_str(),
                entry.case_sensitive as i32,
                entry.priority,
                entry.enabled as i32,
                entry.created_at.to_rfc3339(),
                entry.updated_at.to_rfc3339(),
            ],
        )?;
        Ok(())
    }

    /// Insert or update a vocabulary entry, keyed on `find_text`.
    ///
    /// If an entry with the same `find_text` already exists, its replacement,
    /// category, case sensitivity, priority, enabled flag, and `updated_at`
    /// are overwritten.
    pub fn upsert(conn: &Connection, entry: &VocabularyEntry) -> DbResult<()> {
        conn.execute(
            "INSERT INTO vocabulary_entries (id, find_text, replacement, category, case_sensitive, priority, enabled, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
             ON CONFLICT(find_text) DO UPDATE SET
                 replacement = excluded.replacement,
                 category = excluded.category,
                 case_sensitive = excluded.case_sensitive,
                 priority = excluded.priority,
                 enabled = excluded.enabled,
                 updated_at = excluded.updated_at",
            rusqlite::params![
                entry.id.to_string(),
                entry.find_text,
                entry.replacement,
                entry.category.as_str(),
                entry.case_sensitive as i32,
                entry.priority,
                entry.enabled as i32,
                entry.created_at.to_rfc3339(),
                entry.updated_at.to_rfc3339(),
            ],
        )?;
        Ok(())
    }

    /// Insert or update a vocabulary entry, keyed on `find_text`, and return
    /// the persisted row (preserving the existing `id` and `created_at` on
    /// conflict) in a single SQLite statement without a follow-up table scan.
    pub fn upsert_returning(
        conn: &Connection,
        entry: &VocabularyEntry,
    ) -> DbResult<VocabularyEntry> {
        conn.query_row(
            "INSERT INTO vocabulary_entries (id, find_text, replacement, category, case_sensitive, priority, enabled, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
             ON CONFLICT(find_text) DO UPDATE SET
                 replacement = excluded.replacement,
                 category = excluded.category,
                 case_sensitive = excluded.case_sensitive,
                 priority = excluded.priority,
                 enabled = excluded.enabled,
                 updated_at = excluded.updated_at
             RETURNING id, find_text, replacement, category, case_sensitive, priority, enabled, created_at, updated_at",
            rusqlite::params![
                entry.id.to_string(),
                entry.find_text,
                entry.replacement,
                entry.category.as_str(),
                entry.case_sensitive as i32,
                entry.priority,
                entry.enabled as i32,
                entry.created_at.to_rfc3339(),
                entry.updated_at.to_rfc3339(),
            ],
            Self::row_to_entry,
        )
        .map_err(DbError::Sqlite)
    }

    /// Batch-upsert multiple vocabulary entries inside a single SQLite
    /// transaction using one prepared statement (instead of N autocommit
    /// transactions). Joins an existing transaction if one is already open.
    pub fn bulk_upsert(conn: &Connection, entries: &[VocabularyEntry]) -> DbResult<usize> {
        if entries.is_empty() {
            return Ok(0);
        }
        if conn.is_autocommit() {
            let tx = crate::unchecked_transaction_immediate(conn)?;
            Self::bulk_upsert_inner(&tx, entries)?;
            tx.commit()?;
        } else {
            Self::bulk_upsert_inner(conn, entries)?;
        }
        Ok(entries.len())
    }

    fn bulk_upsert_inner(conn: &Connection, entries: &[VocabularyEntry]) -> DbResult<()> {
        let mut stmt = conn.prepare(
            "INSERT INTO vocabulary_entries (id, find_text, replacement, category, case_sensitive, priority, enabled, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
             ON CONFLICT(find_text) DO UPDATE SET
                 replacement = excluded.replacement,
                 category = excluded.category,
                 case_sensitive = excluded.case_sensitive,
                 priority = excluded.priority,
                 enabled = excluded.enabled,
                 updated_at = excluded.updated_at",
        )?;
        for entry in entries {
            stmt.execute(rusqlite::params![
                entry.id.to_string(),
                entry.find_text,
                entry.replacement,
                entry.category.as_str(),
                entry.case_sensitive as i32,
                entry.priority,
                entry.enabled as i32,
                entry.created_at.to_rfc3339(),
                entry.updated_at.to_rfc3339(),
            ])?;
        }
        Ok(())
    }

    /// Update all fields of an existing vocabulary entry by ID.
    ///
    /// # Errors
    ///
    /// Returns [`DbError::NotFound`] if no entry with the given ID exists.
    pub fn update(conn: &Connection, entry: &VocabularyEntry) -> DbResult<()> {
        let rows = conn.execute(
            "UPDATE vocabulary_entries SET find_text = ?1, replacement = ?2, category = ?3, case_sensitive = ?4, priority = ?5, enabled = ?6, updated_at = ?7
             WHERE id = ?8",
            rusqlite::params![
                entry.find_text,
                entry.replacement,
                entry.category.as_str(),
                entry.case_sensitive as i32,
                entry.priority,
                entry.enabled as i32,
                entry.updated_at.to_rfc3339(),
                entry.id.to_string(),
            ],
        )?;
        if rows == 0 {
            return Err(DbError::NotFound(format!("vocabulary entry {}", entry.id)));
        }
        Ok(())
    }

    /// Delete a vocabulary entry by ID.
    ///
    /// # Errors
    ///
    /// Returns [`DbError::NotFound`] if the entry does not exist.
    pub fn delete(conn: &Connection, id: &Uuid) -> DbResult<()> {
        let rows = conn.execute(
            "DELETE FROM vocabulary_entries WHERE id = ?1",
            [id.to_string()],
        )?;
        if rows == 0 {
            return Err(DbError::NotFound(format!("vocabulary entry {id}")));
        }
        Ok(())
    }

    /// Delete all vocabulary entries. Returns the number of rows removed.
    pub fn delete_all(conn: &Connection) -> DbResult<u32> {
        let rows = conn.execute("DELETE FROM vocabulary_entries", [])?;
        Ok(rows as u32)
    }

    /// Return `(total, enabled)` counts for the vocabulary table in a single
    /// pass (one atomic query instead of two table scans).
    pub fn count(conn: &Connection) -> DbResult<(u32, u32)> {
        let (total, enabled) = conn.query_row(
            "SELECT COUNT(*), COALESCE(SUM(CASE WHEN enabled != 0 THEN 1 ELSE 0 END), 0)
             FROM vocabulary_entries",
            [],
            |r| Ok((r.get::<_, u32>(0)?, r.get::<_, u32>(1)?)),
        )?;
        Ok((total, enabled))
    }

    fn row_to_entry(row: &rusqlite::Row<'_>) -> rusqlite::Result<VocabularyEntry> {
        let id_str: String = row.get(0)?;
        let category_str: String = row.get(3)?;
        let case_sensitive_int: i32 = row.get(4)?;
        let enabled_int: i32 = row.get(6)?;
        let created_str: String = row.get(7)?;
        let updated_str: String = row.get(8)?;

        Ok(VocabularyEntry {
            id: Uuid::parse_str(&id_str).map_err(|e| {
                tracing::error!(
                    table = "vocabulary_entries",
                    id_len = id_str.len(),
                    category = "invalid_uuid",
                    "corrupt vocabulary id in DB"
                );
                rusqlite::Error::FromSqlConversionFailure(
                    0,
                    rusqlite::types::Type::Text,
                    Box::new(e),
                )
            })?,
            find_text: row.get(1)?,
            replacement: row.get(2)?,
            category: VocabularyCategory::from_str(&category_str),
            case_sensitive: case_sensitive_int != 0,
            priority: row.get(5)?,
            enabled: enabled_int != 0,
            created_at: crate::parse_db_timestamp(
                7,
                &created_str,
                "vocabulary_entries.created_at",
            )?,
            updated_at: crate::parse_db_timestamp(
                8,
                &updated_str,
                "vocabulary_entries.updated_at",
            )?,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_entry(find_text: &str) -> VocabularyEntry {
        VocabularyEntry {
            id: Uuid::new_v4(),
            find_text: find_text.to_string(),
            replacement: format!("replacement for {find_text}"),
            category: VocabularyCategory::from_str("general"),
            case_sensitive: false,
            priority: 0,
            enabled: true,
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
        }
    }

    #[test]
    fn duplicate_insert_is_flagged_as_unique_violation() {
        let db = crate::Database::open_in_memory().expect("db");
        let conn = db.conn().expect("conn");

        VocabularyRepo::insert(&conn, &test_entry("htn")).expect("first insert");
        let err =
            VocabularyRepo::insert(&conn, &test_entry("htn")).expect_err("duplicate rejected");
        assert!(
            err.is_unique_violation(),
            "duplicate find_text must map to a unique violation, got: {err}"
        );
    }

    #[test]
    fn non_unique_constraint_violations_are_not_duplicates() {
        // NOT NULL shares the primary ConstraintViolation code with UNIQUE;
        // only the extended code distinguishes them. A NOT NULL failure must
        // NOT be reported to the user as "already exists".
        let db = crate::Database::open_in_memory().expect("db");
        let conn = db.conn().expect("conn");

        let err = conn
            .execute("INSERT INTO vocabulary_entries (id) VALUES (NULL)", [])
            .expect_err("NOT NULL violation");
        let err = crate::DbError::from(err);
        assert!(
            !err.is_unique_violation(),
            "NOT NULL failure misclassified as duplicate: {err}"
        );
    }

    #[test]
    fn count_reports_total_and_enabled_in_single_query() {
        let db = crate::Database::open_in_memory().expect("db");
        let conn = db.conn().expect("conn");

        assert_eq!(VocabularyRepo::count(&conn).expect("empty count"), (0, 0));

        let mut e1 = test_entry("htn");
        e1.enabled = true;
        let mut e2 = test_entry("sob");
        e2.enabled = false;
        let mut e3 = test_entry("dm");
        e3.enabled = true;
        VocabularyRepo::insert(&conn, &e1).expect("insert e1");
        VocabularyRepo::insert(&conn, &e2).expect("insert e2");
        VocabularyRepo::insert(&conn, &e3).expect("insert e3");

        assert_eq!(VocabularyRepo::count(&conn).expect("mixed count"), (3, 2));
    }

    #[test]
    fn get_by_find_text_and_upsert_returning_preserve_existing_id_and_created_at() {
        let db = crate::Database::open_in_memory().expect("db");
        let conn = db.conn().expect("conn");

        assert!(matches!(
            VocabularyRepo::get_by_find_text(&conn, "missing"),
            Err(DbError::NotFound(_))
        ));

        let original = test_entry("htn");
        let inserted = VocabularyRepo::upsert_returning(&conn, &original).expect("initial upsert");
        assert_eq!(inserted.id, original.id);
        assert_eq!(inserted.replacement, original.replacement);

        let mut updated = test_entry("htn");
        updated.replacement = "essential hypertension".into();
        updated.priority = 7;
        updated.enabled = false;
        let returned = VocabularyRepo::upsert_returning(&conn, &updated).expect("conflict upsert");
        assert_eq!(
            returned.id, original.id,
            "conflict upsert must preserve existing id"
        );
        assert_eq!(
            returned.created_at, original.created_at,
            "conflict upsert must preserve original created_at"
        );
        assert_eq!(returned.replacement, "essential hypertension");
        assert_eq!(returned.priority, 7);
        assert!(!returned.enabled);

        let fetched = VocabularyRepo::get_by_find_text(&conn, "htn").expect("get_by_find_text");
        assert_eq!(fetched.id, original.id);
        assert_eq!(fetched.replacement, "essential hypertension");
    }

    #[test]
    fn bulk_upsert_inserts_and_updates_atomically_in_one_transaction() {
        let db = crate::Database::open_in_memory().expect("db");
        let conn = db.conn().expect("conn");

        assert_eq!(VocabularyRepo::bulk_upsert(&conn, &[]).expect("empty"), 0);

        let e1 = test_entry("htn");
        let e2 = test_entry("dm");
        let written = VocabularyRepo::bulk_upsert(&conn, &[e1.clone(), e2.clone()]).expect("bulk");
        assert_eq!(written, 2);
        assert_eq!(VocabularyRepo::count(&conn).expect("count"), (2, 2));

        // Re-upserting with updated replacement + a new entry preserves existing id.
        let mut e1_updated = test_entry("htn");
        e1_updated.replacement = "hypertension".into();
        let mut e3 = test_entry("cad");
        e3.enabled = false;
        let written2 = VocabularyRepo::bulk_upsert(&conn, &[e1_updated, e3]).expect("second bulk");
        assert_eq!(written2, 2);
        assert_eq!(VocabularyRepo::count(&conn).expect("count2"), (3, 2));

        let fetched = VocabularyRepo::get_by_find_text(&conn, "htn").expect("htn");
        assert_eq!(fetched.id, e1.id);
        assert_eq!(fetched.replacement, "hypertension");
    }

    #[test]
    fn list_by_category_enabled_filters_both_category_and_enabled() {
        let db = crate::Database::open_in_memory().expect("db");
        let conn = db.conn().expect("conn");

        let mut med_on = test_entry("lisinopril");
        med_on.category = VocabularyCategory::MedicationNames;
        med_on.enabled = true;
        let mut med_off = test_entry("atenolol");
        med_off.category = VocabularyCategory::MedicationNames;
        med_off.enabled = false;
        let mut abbr_on = test_entry("htn");
        abbr_on.category = VocabularyCategory::Abbreviations;
        abbr_on.enabled = true;

        VocabularyRepo::bulk_upsert(&conn, &[med_on, med_off, abbr_on]).expect("seed");

        let meds =
            VocabularyRepo::list_by_category_enabled(&conn, &VocabularyCategory::MedicationNames)
                .expect("list_by_category_enabled");
        assert_eq!(meds.len(), 1);
        assert_eq!(meds[0].find_text, "lisinopril");
    }
}
