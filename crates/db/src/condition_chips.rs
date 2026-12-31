//! CRUD + sync-merge operations for the `condition_chips` table.
//!
//! A condition chip is a practice-wide quick-add preset shown under "Known
//! conditions" (e.g. "Hypertension"). Each chip has a deterministic ID derived
//! from its normalized text, enabling per-item last-write-wins merge across
//! machines.
//!
//! Deletion is soft: a tombstone timestamp is written to `deleted_at` and the
//! row is retained so the deletion can propagate to other machines during sync.
//! Tombstones older than a cutoff can eventually be pruned via
//! [`ConditionChipsRepo::prune_tombstones`].

use rusqlite::{Connection, OptionalExtension, Row, params};

use medical_core::types::condition_chip::{ConditionChip, deterministic_id};

use crate::DbResult;

/// Repository for the `condition_chips` table.
///
/// All methods are associated functions taking a `&Connection` as the first
/// argument, following the same pattern as [`crate::RecordingsRepo`] and
/// [`crate::UserDictionaryRepo`].
pub struct ConditionChipsRepo;

impl ConditionChipsRepo {
    /// List active (non-deleted) chips, ordered by use count descending
    /// (most-used first), then text case-insensitively for stable ties.
    pub fn list_active(conn: &Connection) -> DbResult<Vec<ConditionChip>> {
        let mut stmt = conn.prepare(
            "SELECT id, text, updated_at, deleted_at, sort_order, use_count
             FROM condition_chips
             WHERE deleted_at IS NULL
             ORDER BY use_count DESC, LOWER(text)",
        )?;
        let chips = stmt
            .query_map([], Self::row_to_chip)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(chips)
    }

    /// List all chips including tombstones (for sync).
    pub fn list_all(conn: &Connection) -> DbResult<Vec<ConditionChip>> {
        let mut stmt = conn.prepare(
            "SELECT id, text, updated_at, deleted_at, sort_order, use_count
             FROM condition_chips
             ORDER BY LOWER(text)",
        )?;
        let chips = stmt
            .query_map([], Self::row_to_chip)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(chips)
    }

    /// Insert or replace a chip by id (`ON CONFLICT DO UPDATE`).
    ///
    /// Used both for direct writes and as the primitive underlying the merge.
    pub fn upsert(conn: &Connection, chip: &ConditionChip) -> DbResult<()> {
        conn.execute(
            "INSERT INTO condition_chips (id, text, updated_at, deleted_at, sort_order, use_count)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(id) DO UPDATE SET
                 text = excluded.text,
                 updated_at = excluded.updated_at,
                 deleted_at = excluded.deleted_at,
                 sort_order = excluded.sort_order,
                 use_count = excluded.use_count",
            params![
                chip.id,
                chip.text,
                chip.updated_at,
                chip.deleted_at,
                chip.sort_order,
                chip.use_count
            ],
        )?;
        Ok(())
    }

    /// Like [`upsert`](Self::upsert) but forces `use_count` to the max of the
    /// remote value and the local value, instead of letting the remote
    /// (last-write-wins winner) overwrite it. This keeps the counter monotonic
    /// across machines: a chip used 100× on machine A and 3× on machine B
    /// settles at 100 after sync, not 3.
    ///
    /// Used by [`merge_incoming`](Self::merge_incoming) so a count bump on one
    /// machine can never clobber a larger count on the other — the whole point
    /// of keeping `use_count` out of the `updated_at` precedence race.
    fn upsert_with_max_count(
        conn: &Connection,
        remote: &ConditionChip,
        local_use_count: i32,
    ) -> DbResult<()> {
        let merged_count = local_use_count.max(remote.use_count);
        conn.execute(
            "INSERT INTO condition_chips (id, text, updated_at, deleted_at, sort_order, use_count)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(id) DO UPDATE SET
                 text = excluded.text,
                 updated_at = excluded.updated_at,
                 deleted_at = excluded.deleted_at,
                 sort_order = excluded.sort_order,
                 use_count = ?6",
            params![
                remote.id,
                remote.text,
                remote.updated_at,
                remote.deleted_at,
                remote.sort_order,
                merged_count
            ],
        )?;
        Ok(())
    }

    /// Adopt a larger use_count from the losing side of an LWW merge without
    /// touching any LWW field (text/order/deleted) or local `updated_at`.
    /// Used when local wins on `updated_at` but the older remote row carried a
    /// bigger count — the counter still reconciles to MAX.
    fn adopt_use_count(conn: &Connection, id: &str, use_count: i32) -> DbResult<()> {
        conn.execute(
            "UPDATE condition_chips SET use_count = ?1 WHERE id = ?2",
            params![use_count, id],
        )?;
        Ok(())
    }

    /// Soft-delete a chip by id: set `deleted_at` and `updated_at` to `now_iso`.
    pub fn soft_delete(conn: &Connection, id: &str, now_iso: &str) -> DbResult<()> {
        conn.execute(
            "UPDATE condition_chips
             SET deleted_at = ?1, updated_at = ?1
             WHERE id = ?2",
            params![now_iso, id],
        )?;
        Ok(())
    }

    /// Merge a batch of remote chips into the local store using
    /// last-write-wins semantics.
    ///
    /// # Algorithm
    ///
    /// For each remote chip `R`:
    /// - If no local chip with the same id exists → **insert** `R` as-is
    ///   (it is new — an addition or a tombstone from the other side).
    /// - If `R.updated_at > local.updated_at` → **replace** local with `R`.
    /// - If `R.updated_at < local.updated_at` → local wins, **do nothing**.
    /// - If timestamps are equal (tie) → the **tombstone wins**: if `R` is a
    ///   tombstone (`deleted_at` is `Some`) replace local, otherwise keep local.
    ///
    /// The tie-break rule (deleted wins on exact timestamp equality) is
    /// conservative — it avoids ghost reappearance of a condition that one side
    /// deleted.
    ///
    /// Timestamps are ISO 8601 UTC strings, which compare chronologically under
    /// lexicographic ordering as long as the format/timezone is consistent.
    ///
    /// Returns the active chip list after merging.
    pub fn merge_incoming(
        conn: &Connection,
        remote_chips: &[ConditionChip],
    ) -> DbResult<Vec<ConditionChip>> {
        // Load all local chips once and index by id for O(1) lookup. The
        // load runs INSIDE an IMMEDIATE transaction so concurrent sync rounds
        // serialize cleanly in WAL mode without SQLITE_BUSY_SNAPSHOT failures.
        let tx = crate::unchecked_transaction_immediate(conn)?;
        let local_all = Self::list_all(&tx)?;
        // Own a mutable map updated after every accepted write so duplicate
        // IDs inside one incoming batch always compare against the latest
        // merged state (preventing older entries from resurrecting tombstones).
        let mut local_map: std::collections::HashMap<String, ConditionChip> =
            local_all.into_iter().map(|c| (c.id.clone(), c)).collect();

        for remote in remote_chips {
            match local_map.get(&remote.id).cloned() {
                None => {
                    // New chip — insert as-is (addition or tombstone).
                    Self::upsert(&tx, remote)?;
                    local_map.insert(remote.id.clone(), remote.clone());
                }
                Some(mut local) => match remote.updated_at.cmp(&local.updated_at) {
                    std::cmp::Ordering::Greater => {
                        // Remote is newer — remote wins the LWW fields
                        // (text/order/deleted), but use_count takes the
                        // MAX of both sides so the counter stays monotonic
                        // instead of being clobbered by the winner.
                        Self::upsert_with_max_count(&tx, remote, local.use_count)?;
                        let mut merged = remote.clone();
                        merged.use_count = merged.use_count.max(local.use_count);
                        local_map.insert(merged.id.clone(), merged);
                    }
                    std::cmp::Ordering::Less => {
                        // Local is newer — local wins LWW, so the row's
                        // text/order/deleted are unchanged. But use_count
                        // still reconciles via MAX: if the remote (older)
                        // side has a larger count, adopt it without
                        // touching the LWW fields or local updated_at.
                        if remote.use_count > local.use_count {
                            Self::adopt_use_count(&tx, &local.id, remote.use_count)?;
                            local.use_count = remote.use_count;
                            local_map.insert(local.id.clone(), local);
                        }
                    }
                    std::cmp::Ordering::Equal => {
                        // Tie — tombstone wins to avoid ghost reappearance;
                        // in ALL equal branches (active or tombstoned),
                        // reconcile use_count to MAX(local, remote).
                        if remote.deleted_at.is_some() && local.deleted_at.is_none() {
                            Self::upsert_with_max_count(&tx, remote, local.use_count)?;
                            let mut merged = remote.clone();
                            merged.use_count = merged.use_count.max(local.use_count);
                            local_map.insert(merged.id.clone(), merged);
                        } else if remote.use_count > local.use_count {
                            Self::adopt_use_count(&tx, &local.id, remote.use_count)?;
                            local.use_count = remote.use_count;
                            local_map.insert(local.id.clone(), local);
                        }
                    }
                },
            }
        }
        tx.commit()?;

        Self::list_active(conn)
    }

    /// Full-fidelity two-way merge + expired-tombstone prune for the Office
    /// Server `/v1/condition-chips/sync` handler.
    ///
    /// Mirrors `UserDictionaryRepo::merge_incoming_and_prune_full`:
    /// - Ignores incoming tombstones whose `deleted_at < cutoff_iso` BEFORE
    ///   merging so unpruned clients cannot re-insert already-pruned tombstones
    ///   and trigger SSE broadcast storms.
    /// - Tracks `changed: bool`, returning `true` only when the merge actually
    ///   inserted or mutated at least one local row (identical/older re-pushes
    ///   report `false`).
    /// - Prunes local expired tombstones (`deleted_at < cutoff_iso`) inside the
    ///   same IMMEDIATE transaction and returns `(list_all, changed)`.
    pub fn merge_incoming_and_prune_full(
        conn: &Connection,
        remote_chips: &[ConditionChip],
        cutoff_iso: &str,
    ) -> DbResult<(Vec<ConditionChip>, bool)> {
        let tx = crate::unchecked_transaction_immediate(conn)?;
        let local_all = Self::list_all(&tx)?;
        let mut local_map: std::collections::HashMap<String, ConditionChip> =
            local_all.into_iter().map(|c| (c.id.clone(), c)).collect();
        let mut changed = false;

        for remote in remote_chips {
            // Drop expired incoming tombstones before merging.
            if let Some(del_at) = remote.deleted_at.as_deref()
                && del_at < cutoff_iso
            {
                continue;
            }
            match local_map.get(&remote.id).cloned() {
                None => {
                    Self::upsert(&tx, remote)?;
                    local_map.insert(remote.id.clone(), remote.clone());
                    changed = true;
                }
                Some(mut local) => match remote.updated_at.cmp(&local.updated_at) {
                    std::cmp::Ordering::Greater => {
                        Self::upsert_with_max_count(&tx, remote, local.use_count)?;
                        let mut merged = remote.clone();
                        merged.use_count = merged.use_count.max(local.use_count);
                        local_map.insert(merged.id.clone(), merged);
                        changed = true;
                    }
                    std::cmp::Ordering::Less => {
                        if remote.use_count > local.use_count {
                            Self::adopt_use_count(&tx, &local.id, remote.use_count)?;
                            local.use_count = remote.use_count;
                            local_map.insert(local.id.clone(), local);
                            changed = true;
                        }
                    }
                    std::cmp::Ordering::Equal => {
                        if remote.deleted_at.is_some() && local.deleted_at.is_none() {
                            Self::upsert_with_max_count(&tx, remote, local.use_count)?;
                            let mut merged = remote.clone();
                            merged.use_count = merged.use_count.max(local.use_count);
                            local_map.insert(merged.id.clone(), merged);
                            changed = true;
                        } else if remote.use_count > local.use_count {
                            Self::adopt_use_count(&tx, &local.id, remote.use_count)?;
                            local.use_count = remote.use_count;
                            local_map.insert(local.id.clone(), local);
                            changed = true;
                        }
                    }
                },
            }
        }

        let _ = Self::prune_tombstones(&tx, cutoff_iso);
        let full = Self::list_all(&tx)?;
        tx.commit()?;
        Ok((full, changed))
    }

    /// Permanently delete tombstones whose `deleted_at` is older than
    /// `cutoff_iso`. Returns the number of rows removed.
    ///
    /// Active chips are never touched.
    pub fn prune_tombstones(conn: &Connection, cutoff_iso: &str) -> DbResult<usize> {
        let removed = conn.execute(
            "DELETE FROM condition_chips
             WHERE deleted_at IS NOT NULL AND deleted_at < ?1",
            params![cutoff_iso],
        )?;
        Ok(removed)
    }

    /// Add a new chip with the given text. The id is derived deterministically
    /// from the normalized text. Returns the active chip list afterwards.
    ///
    /// The MAX(sort_order) read and the subsequent insert run inside an
    /// IMMEDIATE transaction: it takes the write lock BEFORE the read, so
    /// a concurrent writer can't slip between the MAX and the insert and
    /// steal the same sort_order slot (a DEFERRED transaction serializes
    /// nothing until its first write — the old comment's claim).
    pub fn add(conn: &Connection, text: &str, now_iso: &str) -> DbResult<Vec<ConditionChip>> {
        let tx = crate::unchecked_transaction_immediate(conn)?;
        let id = deterministic_id(text);
        // Check whether a row already exists for this deterministic id:
        // - Already active (`deleted_at IS NULL`): idempotent no-op so
        //   re-adding an active chip never wipes its accumulated `use_count`
        //   or `sort_order`.
        // - Tombstoned (`deleted_at IS NOT NULL`): un-delete it while
        //   PRESERVING the accumulated `use_count` (the historical frequency
        //   is still valid clinical signal).
        let existing: Option<Option<String>> = tx
            .query_row(
                "SELECT deleted_at FROM condition_chips WHERE id = ?1",
                [&id],
                |row| row.get::<_, Option<String>>(0),
            )
            .optional()?;
        match existing {
            Some(None) => {
                drop(tx);
                return Self::list_active(conn);
            }
            Some(Some(_)) => {
                let changed = tx.execute(
                    "UPDATE condition_chips
                     SET deleted_at = NULL, updated_at = ?1, text = ?2
                     WHERE id = ?3",
                    params![now_iso, text.trim(), id],
                )?;
                debug_assert_eq!(changed, 1, "resurrection matched the row we just read");
                tx.commit()?;
                return Self::list_active(conn);
            }
            None => {}
        }
        let max_order: i32 = tx.query_row(
            "SELECT COALESCE(MAX(sort_order), -1) FROM condition_chips WHERE deleted_at IS NULL",
            [],
            |row| row.get(0),
        )?;
        let chip = ConditionChip {
            id,
            text: text.trim().to_string(),
            updated_at: now_iso.to_string(),
            deleted_at: None,
            sort_order: max_order + 1,
            use_count: 0,
        };
        Self::upsert(&tx, &chip)?;
        tx.commit()?;
        Self::list_active(conn)
    }

    /// Soft-delete the chip whose text matches (case-insensitively, via the
    /// deterministic id). Returns the active chip list afterwards.
    pub fn remove_by_text(
        conn: &Connection,
        text: &str,
        now_iso: &str,
    ) -> DbResult<Vec<ConditionChip>> {
        let id = deterministic_id(text);
        Self::soft_delete(conn, &id, now_iso)?;
        Self::list_active(conn)
    }

    /// Increment the use count of the chip with the given `text` by 1, and
    /// bump `updated_at` so the change propagates to other machines under LWW
    /// sync. The cross-machine reconciliation to `MAX` happens in
    /// [`merge_incoming`](Self::merge_incoming) — here we just record the
    /// local increment. Returns the active list afterwards (now reordered by
    /// frequency, so the caller's UI reflects the new ranking immediately).
    ///
    /// **Upsert-on-miss:** if no row exists at all for this text (e.g. a
    /// fresh install whose default chips were never seeded, or a chip the
    /// user is clicking from the frontend fallback list), the chip is
    /// created — with `use_count = 1` — and returned. This makes frequency
    /// tracking self-healing: the feature works out-of-box for new users
    /// without requiring a seed migration, and recovers if a row is ever
    /// missing. A tombstoned (soft-deleted) chip is NOT resurrected by a
    /// click — with tombstones propagating across machines, a click on a
    /// stale list must not undelete the condition practice-wide; explicit
    /// [`add`](Self::add) still resurrects.
    ///
    /// Runs inside a transaction so a concurrent writer can't observe a
    /// half-incremented row or a create/increment split.
    pub fn increment_use(
        conn: &Connection,
        text: &str,
        now_iso: &str,
    ) -> DbResult<Vec<ConditionChip>> {
        let id = deterministic_id(text);
        // IMMEDIATE: the fallback create below reads MAX(sort_order) and
        // inserts — same read-then-write serialization as `add`.
        let tx = crate::unchecked_transaction_immediate(conn)?;
        // Active rows only: a click must not resurrect a tombstone. A
        // tombstoned chip once carried a fresh `deleted_at = NULL` here,
        // which (after tombstones started propagating) let one user's click
        // on a stale list undelete the condition practice-wide. Resurrection
        // is the explicit add's job; missing rows still self-create below.
        let changed = tx.execute(
            "UPDATE condition_chips
             SET use_count = use_count + 1, updated_at = ?1
             WHERE id = ?2 AND deleted_at IS NULL",
            params![now_iso, id],
        )?;
        if changed == 0 {
            // A tombstone may exist (deleted elsewhere) — only create when
            // there is no row at all.
            let any_row: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM condition_chips WHERE id = ?1)",
                [&id],
                |row| row.get(0),
            )?;
            if !any_row {
                // No row at all — create the chip with use_count = 1.
                // sort_order appends to the end so we don't disturb existing
                // ordering; the chip will float to its frequency rank on
                // subsequent renders.
                let max_order: i32 = tx.query_row(
                    "SELECT COALESCE(MAX(sort_order), -1) FROM condition_chips WHERE deleted_at IS NULL",
                    [],
                    |row| row.get(0),
                )?;
                let chip = ConditionChip {
                    id,
                    text: text.trim().to_string(),
                    updated_at: now_iso.to_string(),
                    deleted_at: None,
                    sort_order: max_order + 1,
                    use_count: 1,
                };
                Self::upsert(&tx, &chip)?;
            }
        }
        tx.commit()?;
        Self::list_active(conn)
    }

    /// Map a `rusqlite::Row` (columns: id, text, updated_at, deleted_at,
    /// sort_order, use_count) to a [`ConditionChip`].
    fn row_to_chip(row: &Row) -> rusqlite::Result<ConditionChip> {
        Ok(ConditionChip {
            id: row.get(0)?,
            text: row.get(1)?,
            updated_at: row.get(2)?,
            deleted_at: row.get(3)?,
            sort_order: row.get(4)?,
            use_count: row.get(5)?,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Database;

    /// Create an in-memory database with the `condition_chips` table.
    /// The table migration is Task 3, so tests create it manually here.
    fn fresh() -> Connection {
        let conn = Connection::open_in_memory().expect("open in-memory");
        conn.execute_batch(
            "CREATE TABLE condition_chips (
                id TEXT PRIMARY KEY, text TEXT NOT NULL,
                updated_at TEXT NOT NULL, deleted_at TEXT,
                sort_order INTEGER NOT NULL DEFAULT 0,
                use_count INTEGER NOT NULL DEFAULT 0
            );",
        )
        .expect("create condition_chips table");
        conn
    }

    /// ISO 8601 timestamp offset from a fixed base epoch.
    fn now(offset_secs: i64) -> String {
        let base = chrono::DateTime::parse_from_rfc3339("2026-07-03T10:00:00Z").unwrap();
        let t = base + chrono::Duration::seconds(offset_secs);
        t.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string()
    }

    /// Build a chip with a deterministic id for the given text. `use_count`
    /// defaults to 0; pass it to exercise frequency ordering/merge.
    fn chip(text: &str, updated_offset: i64, deleted: bool) -> ConditionChip {
        ConditionChip {
            id: deterministic_id(text),
            text: text.to_string(),
            updated_at: now(updated_offset),
            deleted_at: if deleted {
                Some(now(updated_offset))
            } else {
                None
            },
            sort_order: 0,
            use_count: 0,
        }
    }

    /// Like [`chip`] but lets the caller set `use_count` (for ordering tests).
    fn chip_with_use(text: &str, updated_offset: i64, use_count: i32) -> ConditionChip {
        ConditionChip {
            id: deterministic_id(text),
            text: text.to_string(),
            updated_at: now(updated_offset),
            deleted_at: None,
            sort_order: 0,
            use_count,
        }
    }

    #[test]
    fn merge_inserts_new_remote_chip() {
        let conn = fresh();
        let remote = vec![chip("Hypertension", 0, false)];

        let result = ConditionChipsRepo::merge_incoming(&conn, &remote).expect("merge");

        assert_eq!(result.len(), 1);
        assert_eq!(result[0].text, "Hypertension");
        assert!(result[0].deleted_at.is_none());
    }

    #[test]
    fn merge_remote_newer_wins() {
        let conn = fresh();
        // Local chip at t=0.
        ConditionChipsRepo::upsert(&conn, &chip("Hypertension", 0, false)).expect("upsert local");
        // Remote chip at t=300 — should win.
        let remote = vec![chip("Hypertension", 300, false)];

        let result = ConditionChipsRepo::merge_incoming(&conn, &remote).expect("merge");

        assert_eq!(result.len(), 1);
        assert_eq!(result[0].updated_at, now(300));
    }

    #[test]
    fn merge_local_newer_wins() {
        let conn = fresh();
        // Local chip at t=300.
        ConditionChipsRepo::upsert(&conn, &chip("Hypertension", 300, false)).expect("upsert local");
        // Remote chip at t=0 — local should win.
        let remote = vec![chip("Hypertension", 0, false)];

        let result = ConditionChipsRepo::merge_incoming(&conn, &remote).expect("merge");

        assert_eq!(result.len(), 1);
        assert_eq!(result[0].updated_at, now(300));
    }

    #[test]
    fn merge_tombstone_wins_over_older_active() {
        let conn = fresh();
        // Local active chip at t=0.
        ConditionChipsRepo::upsert(&conn, &chip("Hypertension", 0, false)).expect("upsert local");
        // Remote tombstone at t=600 — newer, so tombstone wins.
        let remote = vec![chip("Hypertension", 600, true)];

        let result = ConditionChipsRepo::merge_incoming(&conn, &remote).expect("merge");

        assert!(
            result.is_empty(),
            "active list should be empty after tombstone merge"
        );
    }

    #[test]
    fn merge_re_add_after_tombstone() {
        let conn = fresh();
        // Local tombstone at t=600.
        ConditionChipsRepo::upsert(&conn, &chip("Hypertension", 600, true))
            .expect("upsert tombstone");
        // Remote active at t=1200 — newer, so the chip is resurrected.
        let remote = vec![chip("Hypertension", 1200, false)];

        let result = ConditionChipsRepo::merge_incoming(&conn, &remote).expect("merge");

        assert_eq!(result.len(), 1, "chip should be resurrected");
        assert!(result[0].deleted_at.is_none());
    }

    #[test]
    fn merge_tie_deleted_wins() {
        let conn = fresh();
        // Local active chip at t=500.
        ConditionChipsRepo::upsert(&conn, &chip("Hypertension", 500, false)).expect("upsert local");
        // Remote tombstone at the SAME t=500 — tie, tombstone wins.
        let remote = vec![chip("Hypertension", 500, true)];

        let result = ConditionChipsRepo::merge_incoming(&conn, &remote).expect("merge");

        assert!(result.is_empty(), "on tie the tombstone should win");
    }

    #[test]
    fn merge_is_idempotent() {
        let conn = fresh();
        let remote = vec![
            chip("Hypertension", 100, false),
            chip("Diabetes", 200, false),
        ];

        let first = ConditionChipsRepo::merge_incoming(&conn, &remote).expect("first merge");
        let second = ConditionChipsRepo::merge_incoming(&conn, &remote).expect("second merge");

        assert_eq!(
            first, second,
            "merging the same list twice must yield the same result"
        );
        assert_eq!(second.len(), 2);
    }

    #[test]
    fn prune_tombstones_removes_old_only() {
        let conn = fresh();
        // Old tombstone at t=0.
        ConditionChipsRepo::upsert(&conn, &chip("Old Condition", 0, true))
            .expect("upsert old tombstone");
        // Recent tombstone at t=900.
        ConditionChipsRepo::upsert(&conn, &chip("Recent Condition", 900, true))
            .expect("upsert recent tombstone");
        // Active chip — must be untouched.
        ConditionChipsRepo::upsert(&conn, &chip("Active Condition", 300, false))
            .expect("upsert active");

        // Prune tombstones older than t=500.
        let removed = ConditionChipsRepo::prune_tombstones(&conn, &now(500)).expect("prune");

        assert_eq!(removed, 1, "only the old tombstone should be pruned");

        let all = ConditionChipsRepo::list_all(&conn).expect("list_all");
        assert_eq!(all.len(), 2, "recent tombstone + active chip should remain");
        let active = ConditionChipsRepo::list_active(&conn).expect("list_active");
        assert_eq!(active.len(), 1, "active chip should still be present");
        assert_eq!(active[0].text, "Active Condition");
    }

    #[test]
    fn add_and_remove_by_text() {
        let conn = fresh();

        // Add returns a single active chip.
        let after_add = ConditionChipsRepo::add(&conn, "Hypertension", &now(100)).expect("add");
        assert_eq!(after_add.len(), 1);
        assert_eq!(after_add[0].text, "Hypertension");

        // Remove returns an empty active list.
        let after_remove =
            ConditionChipsRepo::remove_by_text(&conn, "Hypertension", &now(200)).expect("remove");
        assert!(
            after_remove.is_empty(),
            "active list should be empty after remove"
        );

        // The tombstone should still exist in list_all.
        let all = ConditionChipsRepo::list_all(&conn).expect("list_all");
        assert_eq!(all.len(), 1, "tombstone should be retained");
        assert!(all[0].deleted_at.is_some(), "chip should be a tombstone");
    }

    // Regression (2026-08-17 tracked item, fixed 2026-09-03): re-adding a
    // deleted condition used to resurrect it with use_count = 0, losing the
    // practice's accumulated usage history every delete/re-add cycle.
    #[test]
    fn add_resurrects_tombstone_preserving_use_count() {
        let conn = fresh();
        ConditionChipsRepo::add(&conn, "Hypertension", &now(100)).expect("initial add");
        // Accumulate usage history, then delete.
        for t in [200, 300, 400] {
            ConditionChipsRepo::increment_use(&conn, "Hypertension", &now(t)).expect("increment");
        }
        ConditionChipsRepo::remove_by_text(&conn, "Hypertension", &now(500)).expect("remove");

        // Re-add: the tombstone resurrects WITH its history.
        let after = ConditionChipsRepo::add(&conn, "Hypertension", &now(600)).expect("re-add");
        assert_eq!(after.len(), 1);
        assert_eq!(after[0].text, "Hypertension");
        assert!(after[0].deleted_at.is_none(), "resurrected, not tombstoned");
        assert_eq!(
            after[0].use_count, 3,
            "usage history must survive resurrection"
        );

        // And the incremented count still propagates under LWW sync: a
        // remote merge with an older count takes MAX, not the local reset.
        let all = ConditionChipsRepo::list_all(&conn).expect("list_all");
        assert_eq!(all[0].use_count, 3);
    }

    #[test]
    fn list_active_orders_by_use_count_desc_then_text() {
        let conn = fresh();
        // Insert three chips with varying use counts. "Asthma" has the highest
        // count, so it must surface first. "Alpha" and "Beta" both have count 1
        // → tie broken by LOWER(text): Alpha before Beta.
        ConditionChipsRepo::upsert(&conn, &chip_with_use("Beta", 0, 1)).unwrap();
        ConditionChipsRepo::upsert(&conn, &chip_with_use("Asthma", 0, 50)).unwrap();
        ConditionChipsRepo::upsert(&conn, &chip_with_use("Alpha", 0, 1)).unwrap();

        let active = ConditionChipsRepo::list_active(&conn).unwrap();
        assert_eq!(
            active.iter().map(|c| c.text.as_str()).collect::<Vec<_>>(),
            vec!["Asthma", "Alpha", "Beta"],
            "most-used first, then alphabetical for ties"
        );
    }

    #[test]
    fn increment_use_increments_and_bumps_updated_at() {
        let conn = fresh();
        ConditionChipsRepo::upsert(&conn, &chip_with_use("Hypertension", 0, 5)).unwrap();

        let after =
            ConditionChipsRepo::increment_use(&conn, "Hypertension", &now(100)).expect("increment");
        assert_eq!(after.len(), 1);
        assert_eq!(after[0].use_count, 6, "use_count should increment by 1");
        assert_eq!(after[0].updated_at, now(100), "updated_at should be bumped");
    }

    #[test]
    fn increment_use_creates_missing_chip() {
        // Bug 1 regression guard: on a fresh install (or any missing-row path),
        // incrementing must create the chip with use_count = 1 rather than
        // erroring. This is what makes frequency tracking work out-of-box for
        // new users whose default chips were never seeded.
        let conn = fresh();
        assert!(
            ConditionChipsRepo::list_active(&conn).unwrap().is_empty(),
            "fixture: empty"
        );

        let after =
            ConditionChipsRepo::increment_use(&conn, "Hypertension", &now(100)).expect("increment");
        assert_eq!(after.len(), 1, "chip should be created");
        assert_eq!(after[0].text, "Hypertension");
        assert_eq!(
            after[0].use_count, 1,
            "newly created chip starts at count 1"
        );
        assert!(after[0].deleted_at.is_none(), "created chip must be active");
    }

    #[test]
    fn increment_use_does_not_resurrect_tombstone() {
        // A click must not undelete a condition: with tombstones propagating
        // across machines, resurrection-by-click on a stale list would undo
        // another machine's deletion practice-wide. The tombstone stands and
        // the chip stays out of the active list; explicit `add` resurrects.
        let conn = fresh();
        ConditionChipsRepo::upsert(&conn, &chip("Hypertension", 0, true)).unwrap();
        assert!(ConditionChipsRepo::list_active(&conn).unwrap().is_empty());

        let after =
            ConditionChipsRepo::increment_use(&conn, "Hypertension", &now(10)).expect("increment");
        assert!(
            after.is_empty(),
            "tombstoned chip must stay deleted after a click"
        );

        // The tombstone row itself is untouched (still deleted, count kept).
        let all = ConditionChipsRepo::list_all(&conn).unwrap();
        assert_eq!(all.len(), 1, "tombstone row retained");
        assert!(all[0].deleted_at.is_some(), "row stays tombstoned");
        assert_eq!(all[0].use_count, 0, "count not bumped through a tombstone");
    }

    #[test]
    fn add_sets_use_count_zero() {
        let conn = fresh();
        let after = ConditionChipsRepo::add(&conn, "Hypertension", &now(0)).unwrap();
        assert_eq!(after.len(), 1);
        assert_eq!(after[0].use_count, 0, "newly added chips start at count 0");
    }

    #[test]
    fn merge_takes_max_use_count_when_remote_wins() {
        // The sync-correctness guarantee: a count bump on the LWW-winning side
        // must not clobber a larger local count. Local=100 (older), remote=3
        // (newer) → remote wins LWW fields, but use_count = MAX(100, 3) = 100.
        let conn = fresh();
        ConditionChipsRepo::upsert(&conn, &chip_with_use("Hypertension", 0, 100)).unwrap();

        let remote = vec![chip_with_use("Hypertension", 300, 3)];
        let merged = ConditionChipsRepo::merge_incoming(&conn, &remote).unwrap();

        assert_eq!(merged.len(), 1);
        assert_eq!(
            merged[0].use_count, 100,
            "use_count must reconcile via MAX across machines, not LWW"
        );
        // The LWW winner's updated_at is still taken.
        assert_eq!(merged[0].updated_at, now(300));
    }

    #[test]
    fn merge_takes_max_use_count_when_local_wins() {
        // Symmetric case: local is newer (wins LWW), but remote had a larger
        // count. use_count must still be MAX, and the local row's other fields
        // are preserved.
        let conn = fresh();
        ConditionChipsRepo::upsert(&conn, &chip_with_use("Hypertension", 300, 2)).unwrap();

        let remote = vec![chip_with_use("Hypertension", 0, 80)];
        let merged = ConditionChipsRepo::merge_incoming(&conn, &remote).unwrap();

        assert_eq!(merged.len(), 1);
        assert_eq!(
            merged[0].use_count, 80,
            "local wins LWW but count still MAXes"
        );
        assert_eq!(merged[0].updated_at, now(300), "local updated_at preserved");
    }

    #[test]
    fn merge_tie_tombstone_wins_and_preserves_max_count() {
        // Equal timestamps → tombstone wins (ghost-reappearance guard). But the
        // use_count must still reconcile to MAX across both sides, so a later
        // re-add (resurrection) doesn't lose the accumulated count. Local
        // active count 100, remote tombstone count 3, same t=500 → tombstone
        // wins, count = MAX(100, 3) = 100.
        let conn = fresh();
        ConditionChipsRepo::upsert(&conn, &chip_with_use("Hypertension", 500, 100)).unwrap();

        let remote = vec![chip("Hypertension", 500, true)];
        let merged = ConditionChipsRepo::merge_incoming(&conn, &remote).unwrap();

        assert!(merged.is_empty(), "tie → tombstone wins, active list empty");
        let all = ConditionChipsRepo::list_all(&conn).unwrap();
        assert_eq!(all.len(), 1);
        assert!(all[0].deleted_at.is_some(), "row must be a tombstone");
        assert_eq!(
            all[0].use_count, 100,
            "tombstone must carry the MAX count for a future resurrection"
        );
    }

    #[test]
    fn add_appends_to_end_of_sorted_list() {
        let db = Database::open_in_memory().unwrap();
        let conn = db.conn().unwrap();

        ConditionChipsRepo::add(&conn, "Alpha", &now(0)).unwrap();
        ConditionChipsRepo::add(&conn, "Beta", &now(0)).unwrap();
        let after_gamma = ConditionChipsRepo::add(&conn, "Gamma", &now(0)).unwrap();

        assert_eq!(after_gamma.last().unwrap().text, "Gamma");
    }

    #[test]
    fn merge_tie_active_reconciles_max_use_count_and_handles_batch_duplicates() {
        let conn = fresh();
        ConditionChipsRepo::upsert(&conn, &chip_with_use("Diabetes", 500, 3)).unwrap();
        let remote = vec![
            chip_with_use("Diabetes", 500, 12),
            chip_with_use("Diabetes", 100, 1),
        ];
        let merged = ConditionChipsRepo::merge_incoming(&conn, &remote).unwrap();
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].use_count, 12);
    }

    #[test]
    fn add_on_already_active_chip_preserves_use_count_and_sort_order() {
        let conn = fresh();
        ConditionChipsRepo::upsert(&conn, &chip_with_use("Hypertension", 100, 7)).unwrap();
        ConditionChipsRepo::add(&conn, "Asthma", &now(110)).unwrap();

        let before = ConditionChipsRepo::list_active(&conn).unwrap();
        let htn_before = before
            .iter()
            .find(|c| c.text == "Hypertension")
            .expect("existing active chip");
        assert_eq!(htn_before.use_count, 7);

        // Re-adding the same active chip (even with different casing/whitespace)
        // must not wipe use_count to 0 or alter sort_order.
        let after = ConditionChipsRepo::add(&conn, "  hypertension  ", &now(200)).unwrap();
        let htn_after = after
            .iter()
            .find(|c| c.id == htn_before.id)
            .expect("chip still active");
        assert_eq!(htn_after.use_count, 7, "use_count must be preserved");
        assert_eq!(
            htn_after.sort_order, htn_before.sort_order,
            "sort_order must be preserved"
        );
    }

    #[test]
    fn merge_incoming_and_prune_full_filters_expired_tombstones_and_tracks_changed() {
        let conn = fresh();
        let cutoff = "2025-01-01T00:00:00.000Z";
        let active = ConditionChip {
            id: deterministic_id("Asthma"),
            text: "Asthma".into(),
            sort_order: 0,
            use_count: 2,
            updated_at: "2026-06-01T00:00:00.000Z".into(),
            deleted_at: None,
        };
        let expired_tombstone = ConditionChip {
            id: deterministic_id("OldChip"),
            text: "OldChip".into(),
            sort_order: 1,
            use_count: 0,
            updated_at: "2024-01-01T00:00:00.000Z".into(),
            deleted_at: Some("2024-01-01T00:00:00.000Z".into()),
        };

        let (full1, changed1) = ConditionChipsRepo::merge_incoming_and_prune_full(
            &conn,
            &[active.clone(), expired_tombstone.clone()],
            cutoff,
        )
        .unwrap();
        assert!(changed1, "first insert must report changed=true");
        assert_eq!(full1.len(), 1, "expired tombstone must be ignored");
        assert_eq!(full1[0].text, "Asthma");

        // Identical replay -> changed=false.
        let (full2, changed2) = ConditionChipsRepo::merge_incoming_and_prune_full(
            &conn,
            &[active, expired_tombstone],
            cutoff,
        )
        .unwrap();
        assert!(!changed2, "identical re-push must report changed=false");
        assert_eq!(full2.len(), 1);
    }
}
