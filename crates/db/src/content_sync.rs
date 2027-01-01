//! Content-sync repository: per-field last-write-wins merge for recordings.
//!
//! This module implements the wire-format types and the merge algorithm used
//! by the bidirectional content-sync layer. It mirrors the pattern of
//! [`crate::condition_chips`] but operates at the granularity of individual
//! text fields on a recording row (transcript, soap_note, referral, ...)
//! rather than whole rows.
//!
//! # Wire format
//!
//! [`SyncRecording`] is the transport type exchanged between machines. It
//! carries only sparse field data (`HashMap<String, SyncFieldValue>`) plus
//! enough recording metadata to insert a brand-new row. PHI-bearing text
//! never appears in this module's logs — see the HIPAA note below.
//!
//! # Merge algorithm
//!
//! [`ContentSyncRepo::merge_incoming`] compares each remote field revision
//! against the local one stored in `recording_field_revisions` and applies
//! the newer value, or records a [`MergeConflict`] when the local side wins.
//!
//! # HIPAA note
//!
//! No transcript, SOAP, referral, letter, or chat content is ever logged by
//! this module. Logging is restricted to counts, IDs, and field names.

use std::collections::HashMap;

use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};

use crate::cleanup_intent::CleanupIntent;
use crate::content_identity::{ContentField, ContentIdentityRepo};
use crate::{DbError, DbResult};

/// Read the row's CURRENT logical synopsis off its metadata column
/// (Stage14 E1a). Absent row / absent key / empty string all read as
/// `None` — the same normalization the product reader applies.
fn current_synopsis(conn: &Connection, id_str: &str) -> DbResult<Option<String>> {
    Ok(conn
        .query_row(
            "SELECT metadata FROM recordings WHERE id = ?1",
            [id_str],
            |row| {
                let raw: Option<String> = row.get(0)?;
                Ok(raw
                    .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
                    .and_then(|md| crate::recordings::synopsis_of_metadata(&md)))
            },
        )
        .unwrap_or(None))
}

/// RAII rollback guard for
/// [`ContentSyncRepo::update_pending_file_removals`]: unless defused by a
/// successful COMMIT, it issues a best-effort ROLLBACK on scope exit —
/// covering closure errors, COMMIT failures, AND panics — so a pooled
/// connection is never handed back inside an open transaction (Codie R-B).
/// A rollback failure can only be logged (Drop has no return path) and
/// never masks the original error.
struct QueueRmwRollbackGuard<'a> {
    conn: &'a Connection,
    defused: bool,
}

impl Drop for QueueRmwRollbackGuard<'_> {
    fn drop(&mut self) {
        if !self.defused
            && !self.conn.is_autocommit()
            && let Err(e) = self.conn.execute_batch("ROLLBACK")
        {
            tracing::warn!(
                error_kind = crate::sqlite_error_category(&e),
                "queue RMW rollback failed — connection transaction state needs recovery"
            );
        }
    }
}

/// Parse a stored timestamp for LWW decisions. Accepts both legitimate
/// stored formats: RFC 3339 (with any offset) and SQLite's space-separated
/// `datetime('now')` format. Returns `None` for anything else.
fn parse_lww_timestamp(s: &str) -> Option<chrono::DateTime<chrono::Utc>> {
    if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(s) {
        return Some(dt.with_timezone(&chrono::Utc));
    }
    chrono::NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M:%S")
        .ok()
        .map(|naive| naive.and_utc())
}

/// Chronological comparison for LWW decisions. String comparison is wrong
/// across the two stored formats (`' '` < `T`, `Z` vs `+00:00`), so both
/// sides are parsed. Unparseable timestamps sort as the OLDEST value —
/// legacy or corrupt data must not win delete/restore decisions.
/// Validate that a wire timestamp string parses as RFC 3339 or SQLite UTC
/// `YYYY-MM-DD HH:MM:SS` before persisting it. Never interpolates the rejected
/// value into the error message (AGENTS.md PHI rule).
fn validate_sync_timestamp(ts: &str, label: &'static str) -> DbResult<()> {
    if chrono::DateTime::parse_from_rfc3339(ts).is_ok()
        || chrono::NaiveDateTime::parse_from_str(ts, "%Y-%m-%d %H:%M:%S").is_ok()
    {
        Ok(())
    } else {
        Err(DbError::Constraint(format!(
            "invalid sync timestamp format in {label}"
        )))
    }
}

pub fn cmp_lww_timestamps(a: &str, b: &str) -> std::cmp::Ordering {
    match (parse_lww_timestamp(a), parse_lww_timestamp(b)) {
        (Some(x), Some(y)) => x.cmp(&y),
        (None, None) => std::cmp::Ordering::Equal,
        (None, Some(_)) => std::cmp::Ordering::Less,
        (Some(_), None) => std::cmp::Ordering::Greater,
    }
}

/// The set of recording fields that participate in per-field LWW sync.
///
/// Each name maps directly to a column on the `recordings` table. The
/// `apply_field` helper dispatches on these names when building UPDATE
/// statements.
pub const SYNCABLE_FIELDS: &[&str] = &[
    "transcript",
    "soap_note",
    "referral",
    "letter",
    "peer_discussion",
    "chat",
    "patient_name",
    "tags",
    "metadata",
    "processing_status",
];

/// A single field-level revision row.
///
/// One of these exists per `(recording_id, field)` pair in the
/// `recording_field_revisions` table. `updated_at` is an RFC 3339 string so
/// lexicographic ordering matches chronological ordering.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FieldRevision {
    /// Name of the syncable field (one of [`SYNCABLE_FIELDS`]).
    pub field: String,
    /// When this field value was last written (RFC 3339 UTC string).
    pub updated_at: String,
    /// Machine that produced the write, if known.
    pub origin_device: Option<String>,
}

/// Persisted cursor state for incremental sync pulls.
///
/// `cursor` is the opaque server cursor — a composite keyset watermark
/// `<updated_at>|<last-delivered-id>` (see [`split_cursor`]; a plain
/// timestamp without `|` is the legacy shape); `last_pull` is the wall-clock
/// time of the most recent successful pull, used for diagnostics and backoff
/// heuristics.
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
pub struct SyncCursor {
    /// Opaque cursor marking the position in the server's update stream.
    pub cursor: Option<String>,
    /// RFC 3339 timestamp of the last successful pull.
    pub last_pull: Option<String>,
}

/// Split a content-sync cursor into its `(timestamp, id)` components.
///
/// The cursor format is `<rfc3339_ts>|<last-delivered-id>`, where the id is
/// the recording that closed the last batch at that timestamp (a composite
/// keyset cursor — a bare timestamp cannot page past rows sharing it, and
/// bulk writers like `soft_delete_all` stamp whole batches with one shared
/// `updated_at`). A legacy cursor without `|` parses with an empty id, which
/// [`ContentSyncRepo::changed_since`] treats as "re-deliver everything at or
/// after the timestamp": the LWW merges make re-delivery safe, and the
/// alternative (strictly-greater) would permanently strand same-timestamp
/// rows under every legacy cursor in the fleet.
pub fn split_cursor(cursor: &str) -> (&str, &str) {
    match cursor.split_once('|') {
        Some((ts, id)) => (ts, id),
        None => (cursor, ""),
    }
}

/// Sparse field-value payload carried over the wire for one field.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SyncFieldValue {
    /// The field value as JSON (text fields use `Value::String`).
    pub value: serde_json::Value,
    /// When this value was last written (RFC 3339 UTC string).
    pub updated_at: String,
    /// Machine that produced the write, if known.
    pub origin_device: Option<String>,
}

/// Optional versioned audio declaration on the sync envelope (Stage02
/// B1a, selected-backup-contract.md wire rules).
///
/// Carries obligation and PRODUCER finalization ONLY — never local
/// paths, local placement, generations, leases or capability
/// credentials. Rules:
///
/// - OMITTED declaration (every legacy peer) means UNKNOWN — never
///   NONE, never confirmed-remote.
/// - An unsupported `version` is not applied (stays UNKNOWN) and is
///   logged, not silently reinterpreted.
/// - A malformed declaration fails envelope deserialization loudly —
///   it can never degrade into NONE or a confirmed remote copy.
/// - A recognized REQUIRED declaration arriving without a local blob
///   may set intentional REMOTE_DEFERRED, which is a device-policy
///   statement, NOT proof that a remote recoverable copy exists.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AudioDeclarationV1 {
    /// Wire declaration version; only `1` is understood.
    pub version: u8,
    /// Producer-stated audio obligation.
    pub obligation: AudioObligationWire,
    /// Whether the PRODUCER finalized its own audio work. This is the
    /// producer's statement about its side only.
    pub producer_finalized: bool,
}

/// Obligation values allowed on the wire. Smaller than the persisted
/// model on purpose: UNKNOWN is not a wire value (it is the omission).
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub enum AudioObligationWire {
    #[serde(rename = "required")]
    Required,
    #[serde(rename = "explicit_none")]
    ExplicitNone,
}

impl AudioObligationWire {
    /// Map to the persisted local-only model.
    pub fn to_persisted(self) -> crate::audio_artifacts::AudioObligation {
        match self {
            AudioObligationWire::Required => crate::audio_artifacts::AudioObligation::Required,
            AudioObligationWire::ExplicitNone => {
                crate::audio_artifacts::AudioObligation::ExplicitNone
            }
        }
    }
}

/// Wire-format recording exchanged between machines during sync.
///
/// `fields` is sparse — only fields that the remote side has a value for are
/// present. Fields absent from the map are not considered for merge on this
/// round-trip.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SyncRecording {
    /// Recording UUID as a string.
    pub id: String,
    /// Original audio filename.
    pub filename: String,
    /// Creation timestamp (RFC 3339).
    pub created_at: String,
    /// Whole-row modification timestamp (RFC 3339).
    pub updated_at: String,
    /// Soft-delete tombstone timestamp, if deleted.
    pub deleted_at: Option<String>,
    /// Optional patient name.
    pub patient_name: Option<String>,
    /// Audio duration in seconds.
    pub duration_seconds: Option<f64>,
    /// Audio file size in bytes.
    pub file_size_bytes: Option<u64>,
    /// STT provider name, if any.
    pub stt_provider: Option<String>,
    /// AI provider name, if any.
    pub ai_provider: Option<String>,
    /// Sparse field map (field name → value + timestamp).
    pub fields: HashMap<String, SyncFieldValue>,
    /// Optional versioned audio declaration (see [`AudioDeclarationV1`]).
    /// Omitted by legacy peers = UNKNOWN.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio: Option<AudioDeclarationV1>,
}

/// A field where the local and remote revisions disagree and local won.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MergeConflict {
    /// The conflicting field name.
    pub field: String,
    /// Local revision timestamp (RFC 3339).
    pub local_updated_at: String,
    /// Remote revision timestamp (RFC 3339).
    pub remote_updated_at: String,
}

/// Outcome of merging a batch of remote recordings.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct MergeResult {
    /// Fields where local won; caller may surface these to the user.
    pub conflicts: Vec<MergeConflict>,
    /// Local recording IDs whose data changed during this merge.
    pub changed_recording_ids: Vec<String>,
}

/// A purge notification travelling on the pull response: the server
/// permanently deleted this recording; clients holding a stale live copy
/// tombstone it locally. Carries the recording id and purge timestamp only
/// — never content (HIPAA).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PurgedRef {
    /// Recording UUID as a string.
    pub id: String,
    /// When the server purged the recording (RFC 3339 UTC string).
    pub purged_at: String,
}

/// Repository for content-sync operations.
///
/// Stateles, associated-function style matching the other repos in this crate.
/// All methods take a `&Connection` as the first argument.
pub struct ContentSyncRepo;

/// Outcome of applying incoming `PurgedRef` entries inside a transaction.
///
/// Tracks BOTH newly tombstoned recording rows AND purge-ledger insertions or
/// timestamp advances (which can occur for absent or already-tombstoned rows
/// and must still propagate to other paired peers).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PurgeApplyOutcome {
    pub tombstoned_recording_ids: Vec<String>,
    pub ledger_changed_count: usize,
}

impl PurgeApplyOutcome {
    /// True when either at least one local recording was newly tombstoned or
    /// at least one `purged_recordings` ledger entry was inserted or advanced.
    pub fn any_changed(&self) -> bool {
        !self.tombstoned_recording_ids.is_empty() || self.ledger_changed_count > 0
    }
}

/// Validate a batch of incoming `SyncRecording` payloads before opening any
/// write transaction (bounded counts, sizes, UUIDs, and timestamps).
fn validate_merge_incoming_batch(remotes: &[SyncRecording]) -> DbResult<()> {
    const MAX_SYNC_BATCH_RECORDINGS: usize = 500;
    const MAX_SYNC_FIELDS_PER_RECORDING: usize = 32;
    const MAX_SYNC_FIELD_VALUE_BYTES: usize = 4 * 1024 * 1024;
    if remotes.len() > MAX_SYNC_BATCH_RECORDINGS {
        return Err(DbError::Constraint(format!(
            "sync batch exceeds maximum recording count ({MAX_SYNC_BATCH_RECORDINGS})"
        )));
    }
    for remote in remotes {
        if let Err(e) = uuid::Uuid::parse_str(&remote.id) {
            return Err(DbError::UuidParse(
                e.to_string(),
                "SyncRecording.id".to_string(),
            ));
        }
        if remote.fields.len() > MAX_SYNC_FIELDS_PER_RECORDING {
            return Err(DbError::Constraint(format!(
                "sync recording exceeds maximum field count ({MAX_SYNC_FIELDS_PER_RECORDING})"
            )));
        }
        validate_sync_timestamp(&remote.created_at, "created_at")?;
        validate_sync_timestamp(&remote.updated_at, "updated_at")?;
        if let Some(del) = remote.deleted_at.as_deref() {
            validate_sync_timestamp(del, "deleted_at")?;
        }
        for fv in remote.fields.values() {
            validate_sync_timestamp(&fv.updated_at, "field.updated_at")?;
            let approx_bytes = match &fv.value {
                serde_json::Value::String(s) => s.len(),
                other => other.to_string().len(),
            };
            if approx_bytes > MAX_SYNC_FIELD_VALUE_BYTES {
                return Err(DbError::Constraint(format!(
                    "sync field value exceeds maximum size ({MAX_SYNC_FIELD_VALUE_BYTES} bytes)"
                )));
            }
        }
    }
    Ok(())
}

/// Validate a batch of incoming `PurgedRef` notifications before opening any
/// write transaction.
fn validate_purged_refs_batch(purged: &[PurgedRef]) -> DbResult<()> {
    const MAX_PURGED_REFS_BATCH: usize = 500;
    if purged.len() > MAX_PURGED_REFS_BATCH {
        return Err(DbError::Constraint(format!(
            "purged refs batch exceeds maximum count ({MAX_PURGED_REFS_BATCH})"
        )));
    }
    for p in purged {
        if let Err(e) = uuid::Uuid::parse_str(&p.id) {
            return Err(DbError::UuidParse(
                e.to_string(),
                "PurgedRef.id".to_string(),
            ));
        }
        validate_sync_timestamp(&p.purged_at, "purged_at")?;
    }
    Ok(())
}

impl ContentSyncRepo {
    /// Insert or update a single field-revision row.
    ///
    /// Uses `INSERT ... ON CONFLICT(recording_id, field) DO UPDATE` so the row
    /// is created on first write and the timestamp/device overwritten on
    /// subsequent writes.
    pub fn upsert_revision(
        conn: &Connection,
        recording_id: &uuid::Uuid,
        field: &str,
        updated_at: &str,
        origin_device: Option<&str>,
    ) -> DbResult<()> {
        conn.execute(
            "INSERT INTO recording_field_revisions
                (recording_id, field, updated_at, origin_device)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(recording_id, field) DO UPDATE SET
                updated_at    = excluded.updated_at,
                origin_device = excluded.origin_device",
            params![recording_id.to_string(), field, updated_at, origin_device,],
        )?;
        Ok(())
    }

    /// Load all field revisions for a single recording.
    pub fn revisions_for(
        conn: &Connection,
        recording_id: &uuid::Uuid,
    ) -> DbResult<Vec<FieldRevision>> {
        let mut stmt = conn.prepare(
            "SELECT field, updated_at, origin_device
             FROM recording_field_revisions
             WHERE recording_id = ?1",
        )?;
        let rows = stmt
            .query_map([recording_id.to_string()], |row| {
                Ok(FieldRevision {
                    field: row.get(0)?,
                    updated_at: row.get(1)?,
                    origin_device: row.get(2)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// Bulk-load field revisions for many recordings in one query.
    ///
    /// Recordings with no revisions are simply absent from the result map.
    /// An empty input slice returns an empty map without touching the DB.
    pub fn revisions_for_batch(
        conn: &Connection,
        recording_ids: &[uuid::Uuid],
    ) -> DbResult<HashMap<String, Vec<FieldRevision>>> {
        let mut out: HashMap<String, Vec<FieldRevision>> = HashMap::new();
        if recording_ids.is_empty() {
            return Ok(out);
        }
        let placeholders = vec!["?"; recording_ids.len()].join(",");
        let sql = format!(
            "SELECT recording_id, field, updated_at, origin_device
             FROM recording_field_revisions
             WHERE recording_id IN ({placeholders})"
        );
        let id_strings: Vec<String> = recording_ids.iter().map(|u| u.to_string()).collect();
        let params: Vec<&dyn rusqlite::ToSql> = id_strings
            .iter()
            .map(|s| s as &dyn rusqlite::ToSql)
            .collect();
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(params.as_slice(), |row| {
            let recording_id: String = row.get(0)?;
            Ok((
                recording_id,
                FieldRevision {
                    field: row.get(1)?,
                    updated_at: row.get(2)?,
                    origin_device: row.get(3)?,
                },
            ))
        })?;
        for r in rows {
            let (recording_id, revision) = r?;
            out.entry(recording_id).or_default().push(revision);
        }
        Ok(out)
    }

    /// Read the persisted sync cursor from the `sync_state` table.
    ///
    /// Returns a default (empty) cursor if the keys are NULL (first run).
    /// Propagates actual DB errors rather than masking them as "first run,"
    /// which would cause silent full re-pulls on transient failures.
    pub fn get_cursor(conn: &Connection) -> DbResult<SyncCursor> {
        // The migration seeds rows with NULL values. We need to handle
        // both "row not found" (shouldn't happen post-migration) and
        // "row exists but value is NULL" (first run). Using `row.get`
        // on a NULL column returns InvalidColumnType, so we use
        // `row.get::<_, Option<String>>` which maps NULL → None.
        //
        // QueryResultNoRows (row missing entirely) is treated as first run.
        // Other errors (SQLITE_BUSY, disk I/O, corruption) are propagated.
        let cursor: Option<String> = match conn.query_row(
            "SELECT value FROM sync_state WHERE key = 'content_sync_cursor'",
            [],
            |row| row.get::<_, Option<String>>(0),
        ) {
            Ok(v) => v,
            Err(rusqlite::Error::QueryReturnedNoRows) => None,
            Err(e) => return Err(DbError::from(e)),
        };
        let last_pull: Option<String> = match conn.query_row(
            "SELECT value FROM sync_state WHERE key = 'content_sync_last_pull'",
            [],
            |row| row.get::<_, Option<String>>(0),
        ) {
            Ok(v) => v,
            Err(rusqlite::Error::QueryReturnedNoRows) => None,
            Err(e) => return Err(DbError::from(e)),
        };
        Ok(SyncCursor { cursor, last_pull })
    }

    /// Persist the sync cursor and stamp `last_pull` to now (UTC RFC 3339).
    pub fn set_cursor(conn: &Connection, cursor: Option<&str>) -> DbResult<()> {
        let now = chrono::Utc::now().to_rfc3339();
        conn.execute(
            "UPDATE sync_state SET value = ?1 WHERE key = 'content_sync_cursor'",
            params![cursor],
        )?;
        conn.execute(
            "UPDATE sync_state SET value = ?1 WHERE key = 'content_sync_last_pull'",
            params![now],
        )?;
        Ok(())
    }

    /// Read the push cursor — a separate watermark tracking the newest
    /// `updated_at` of recordings that have been successfully pushed to the
    /// server. Independent from the pull cursor so that:
    ///   - Pulling server recordings doesn't mark local recordings as "pushed"
    ///   - Local recordings created before the first pull still get pushed
    ///
    /// Returns `None` on first run (nothing pushed yet → push everything).
    ///
    /// Includes a one-time reset: if `content_sync_push_v3_reset` is not set,
    /// the push cursor is cleared (set to NULL) so that the first push after
    /// upgrading to the separate-push-cursor version sends ALL local
    /// recordings. Without this, recordings created before the push cursor
    /// was introduced would never sync.
    pub fn get_push_cursor(conn: &Connection) -> DbResult<Option<String>> {
        // One-time reset: clear any stale push cursor left by earlier
        // versions that conflated pull and push cursors. Uses a versioned
        // sentinel key so each version bump can trigger a fresh full re-push.
        let needs_reset: bool = match conn.query_row(
            "SELECT COUNT(*) FROM sync_state WHERE key = 'content_sync_push_v3_reset'",
            [],
            |row| row.get::<_, i64>(0),
        ) {
            Ok(0) => true,
            Ok(_) => false,
            // Row should always exist (COUNT always returns a row), but if
            // something goes wrong, skip the reset rather than failing.
            Err(_) => false,
        };
        if needs_reset {
            conn.execute(
                "INSERT OR REPLACE INTO sync_state (key, value) VALUES ('content_sync_push_v3_reset', '1')",
                [],
            )?;
            conn.execute(
                "UPDATE sync_state SET value = NULL WHERE key = 'content_sync_push_cursor'",
                [],
            )?;
            tracing::info!("push cursor reset (one-time v3 migration): forcing full re-push");
            return Ok(None);
        }

        let cursor: Option<String> = match conn.query_row(
            "SELECT value FROM sync_state WHERE key = 'content_sync_push_cursor'",
            [],
            |row| row.get::<_, Option<String>>(0),
        ) {
            Ok(v) => v,
            Err(rusqlite::Error::QueryReturnedNoRows) => None,
            Err(e) => return Err(DbError::from(e)),
        };
        Ok(cursor)
    }

    /// Persist the push cursor after a successful push batch.
    pub fn set_push_cursor(conn: &Connection, cursor: &str) -> DbResult<()> {
        // INSERT OR IGNORE ensures the row exists; UPDATE sets the value.
        conn.execute(
            "INSERT OR IGNORE INTO sync_state (key, value) VALUES ('content_sync_push_cursor', NULL)",
            [],
        )?;
        conn.execute(
            "UPDATE sync_state SET value = ?1 WHERE key = 'content_sync_push_cursor'",
            params![cursor],
        )?;
        Ok(())
    }

    /// Recording IDs whose audio still needs uploading to the sync server.
    ///
    /// The push loop enqueues EVERY successfully pushed recording (the audio
    /// upload itself is capped per cycle for latency), drains a slice per
    /// cycle, and removes an id on upload success or when it can never
    /// upload (row gone, no local audio) — transient failures keep their id
    /// so the next cycle retries. Stored as a JSON array of id strings under
    /// the `pending_audio_uploads` sync-state key, created on demand (the
    /// old migration SEED for this key was dead and removed 2026-09-02;
    /// databases migrated before then may carry a harmless NULL row, which
    /// reads as an empty queue).
    pub fn get_pending_audio_uploads(conn: &Connection) -> DbResult<Vec<String>> {
        let value: Option<String> = match conn.query_row(
            "SELECT value FROM sync_state WHERE key = 'pending_audio_uploads'",
            [],
            |row| row.get::<_, Option<String>>(0),
        ) {
            Ok(v) => v,
            Err(rusqlite::Error::QueryReturnedNoRows) => None,
            Err(e) => return Err(DbError::from(e)),
        };
        let Some(json) = value else {
            return Ok(Vec::new());
        };
        match serde_json::from_str(&json) {
            Ok(ids) => Ok(ids),
            Err(_) => {
                // Reset rather than propagate: a corrupt queue must never
                // block syncing (the push cursor still re-enqueues every
                // newly pushed recording).
                tracing::warn!(
                    error_kind = "json_parse",
                    "pending audio upload queue unreadable — resetting"
                );
                Ok(Vec::new())
            }
        }
    }

    /// Persist the pending-audio upload queue (see
    /// [`get_pending_audio_uploads`]). Ids only — never audio or PHI.
    pub fn set_pending_audio_uploads(conn: &Connection, ids: &[String]) -> DbResult<()> {
        let json = serde_json::to_string(ids)
            .map_err(|e| DbError::Migration(format!("serialize audio queue: {e}")))?;
        conn.execute(
            "INSERT OR REPLACE INTO sync_state (key, value) VALUES ('pending_audio_uploads', ?1)",
            params![json],
        )?;
        Ok(())
    }

    /// Audio file paths whose removal was attempted during a tombstone
    /// purge but failed with a non-NotFound error.
    ///
    /// The purge deletes the DB row FIRST (purge-first ordering), so once a
    /// removal fails no later tombstone listing can ever re-see the id —
    /// without this queue a single transient IO error (locked file,
    /// permission blip) would strand the file forever. The retention sweep
    /// and the boot sweeps drain it: success or NotFound drops a path,
    /// other errors keep it for the next tick. Stored as a JSON array of
    /// path strings under the `pending_file_removals` sync-state key,
    /// created on demand. Paths are no more sensitive than the
    /// `recordings.audio_path` column in this same encrypted database;
    /// logs carry counts only, never paths.
    /// The durable cleanup-intent queue under the `pending_file_removals`
    /// sync-state key, STRICTLY decoded (Stage10 C2 / DB-02).
    ///
    /// - Missing key / SQL NULL → empty queue (no DB writes, no fresh ids).
    /// - A valid LEGACY array of path strings decodes to UNBOUND intents
    ///   with stable `legacy-sha256:` ids — the original bytes are the
    ///   caller's business (readers never rewrite them); they upgrade to
    ///   the v2 form only inside a real queue mutation.
    /// - `{"version":2,"intents":[…]}` decodes to typed intents with full
    ///   proof validation.
    /// - Anything malformed/unsupported is a bounded PHI-safe error
    ///   (static category + parser position only); the stored value is
    ///   never reset. Fail closed: a corrupt queue may hold unfulfilled
    ///   deletion intent for already-purged rows.
    pub fn get_pending_file_removals(conn: &Connection) -> DbResult<Vec<CleanupIntent>> {
        let value: Option<String> = match conn.query_row(
            "SELECT value FROM sync_state WHERE key = 'pending_file_removals'",
            [],
            |row| row.get::<_, Option<String>>(0),
        ) {
            Ok(v) => v,
            Err(rusqlite::Error::QueryReturnedNoRows) => None,
            Err(e) => return Err(DbError::from(e)),
        };
        crate::cleanup_intent::decode_queue(value.as_deref())
    }

    /// Persist the cleanup-intent queue (see
    /// [`ContentSyncRepo::get_pending_file_removals`]) in the canonical
    /// v2 form. Writers must own the mutation (their own transaction or
    /// the serialized RMW below); this method only serializes.
    pub fn set_pending_file_removals(conn: &Connection, intents: &[CleanupIntent]) -> DbResult<()> {
        let json = crate::cleanup_intent::encode_queue(intents)?;
        conn.execute(
            "INSERT OR REPLACE INTO sync_state (key, value) VALUES ('pending_file_removals', ?1)",
            params![json],
        )?;
        Ok(())
    }

    /// Serialize a cleanup-intent-queue read-modify-write. `BEGIN
    /// IMMEDIATE` takes SQLite's single write lock BEFORE the read, so no
    /// concurrent writer can interleave an enqueue between our read and
    /// our write — a lost update would silently drop unfulfilled deletion
    /// intent. Callers that are ALREADY inside a transaction must not use
    /// this (SQLite cannot nest); they read/set on their own transaction
    /// handle instead (the purge's outbox write does exactly that).
    ///
    /// The first successful mutation through here upgrades a legacy
    /// path-array to the v2 typed form, preserving EVERY legacy
    /// obligation as an unbound intent (never dropping entries).
    ///
    /// # Errors
    ///
    /// Propagates queue read/parse/write failures (the stored queue is
    /// left untouched — rolled back); a busy lock surfaces as an error the
    /// caller may treat as best-effort (the intent stays queued).
    pub fn update_pending_file_removals<F>(conn: &Connection, mutate: F) -> DbResult<()>
    where
        F: FnOnce(&mut Vec<CleanupIntent>) -> DbResult<()>,
    {
        conn.execute_batch("BEGIN IMMEDIATE")?;
        // RAII (Codie R-B): whatever happens between BEGIN and COMMIT —
        // closure Err, commit failure, or a panic — the guard issues a
        // best-effort ROLLBACK on scope exit so the (pooled) connection
        // is never returned inside an open transaction. The guard cannot
        // mask the original error: Drop only logs its own failure.
        let mut guard = QueueRmwRollbackGuard {
            conn,
            defused: false,
        };
        let result = (|| -> DbResult<()> {
            let mut queue = Self::get_pending_file_removals(conn)?;
            mutate(&mut queue)?;
            Self::set_pending_file_removals(conn, &queue)
        })();
        match result {
            Ok(()) => match conn.execute_batch("COMMIT") {
                Ok(()) => {
                    guard.defused = true;
                    Ok(())
                }
                // COMMIT failed (e.g. BUSY): propagate the commit error;
                // the guard rolls the transaction back on drop.
                Err(commit_err) => Err(DbError::from(commit_err)),
            },
            Err(e) => Err(e),
        }
    }

    /// Post-pull audio-fetch skip set: recording ids whose audio the sync
    /// loop has tried to fetch and the server answered "no audio on the
    /// server" — mapped to the consecutive-miss count (diagnostics; the
    /// presence of an entry is what excludes the id from selection).
    ///
    /// Without it, the fetch loop's `audio_path = ''` selection returns the
    /// same oldest rows forever, so a recording whose audio never arrives
    /// server-side head-of-line blocks every later row from ever being
    /// attempted. The list is ordered oldest-entry-first so the command
    /// layer can cap it by dropping the longest-tenured skips (bounded, and
    /// a dropped id simply gets re-attempted later). Stored as a JSON array
    /// of `[id, count]` pairs under the `audio_fetch_skips` sync-state key,
    /// created on demand; NULL and corrupt rows read as empty (a broken skip
    /// set must never block the fetch loop), mirroring the queue keys above.
    pub fn get_audio_fetch_skips(conn: &Connection) -> DbResult<Vec<(String, u64)>> {
        let value: Option<String> = match conn.query_row(
            "SELECT value FROM sync_state WHERE key = 'audio_fetch_skips'",
            [],
            |row| row.get::<_, Option<String>>(0),
        ) {
            Ok(v) => v,
            Err(rusqlite::Error::QueryReturnedNoRows) => None,
            Err(e) => return Err(DbError::from(e)),
        };
        let Some(json) = value else {
            return Ok(Vec::new());
        };
        match serde_json::from_str(&json) {
            Ok(skips) => Ok(skips),
            Err(_) => {
                // Reset rather than propagate: a corrupt skip set must never
                // block syncing (the cost is one redundant fetch attempt).
                tracing::warn!(
                    error_kind = "json_parse",
                    "audio fetch skip set unreadable — resetting"
                );
                Ok(Vec::new())
            }
        }
    }

    /// Persist the audio-fetch skip set (see [`get_audio_fetch_skips`]).
    /// Ids and counts only — never audio or PHI.
    pub fn set_audio_fetch_skips(conn: &Connection, skips: &[(String, u64)]) -> DbResult<()> {
        let json = serde_json::to_string(skips)
            .map_err(|e| DbError::Migration(format!("serialize audio fetch skips: {e}")))?;
        conn.execute(
            "INSERT OR REPLACE INTO sync_state (key, value) VALUES ('audio_fetch_skips', ?1)",
            params![json],
        )?;
        Ok(())
    }

    /// Delta query: return recording IDs modified since the given cursor.
    ///
    /// `since` is a composite keyset cursor `<updated_at>|<last-delivered-id>`
    /// (a plain timestamp parses as the legacy shape with an empty id —
    /// see [`split_cursor`]); `None` returns everything (used for the initial
    /// pull). Results are ordered by `updated_at` ascending (ties broken by
    /// `id`) and capped at `limit`. The boolean in the returned tuple is
    /// `true` when more rows are available.
    pub fn changed_since(
        conn: &Connection,
        since: Option<&str>,
        limit: u32,
    ) -> DbResult<(Vec<String>, bool)> {
        let limit_i64 = limit as i64;
        // Fetch limit+1 rows to detect "has_more" without a separate COUNT.
        let fetch = limit_i64 + 1;
        // `julianday` on both sides: `updated_at` mixes RFC 3339 (T-format,
        // +00:00) and legacy SQLite space-format stamps, and a plain string
        // `>` misorders them (a same-day space-format row sorts BEFORE any
        // T-format cursor of that day, so it can be permanently skipped once
        // the cursor passes the date). Parsed comparison matches
        // [`cmp_lww_timestamps`]; unparseable stamps compare NULL (row
        // excluded) — the same "unparseable is oldest" semantics.
        //
        // Keyset tiebreak: `julianday` has millisecond precision, so a bare
        // `>` arm strands every row sharing the cursor's millisecond (bulk
        // writers like `soft_delete_all` stamp 200+ rows with one identical
        // `updated_at`, so a batch limit strands the overflow forever). The
        // second arm pages within the julianday-equal bucket using the exact
        // `(updated_at, id)` tuple the ORDER BY sorts on, so the predicate
        // selects precisely the rows sorting AFTER the cursor position —
        // everything before it has been delivered. A legacy cursor (empty
        // id) re-delivers the whole bucket: idempotent merges make
        // re-delivery safe, under-selection is not.
        let ids: Vec<String> = if let Some(since) = since {
            let (ts, id) = split_cursor(since);
            let mut stmt = conn.prepare(
                "SELECT id FROM recordings
                 WHERE julianday(updated_at) > julianday(?1)
                    OR (julianday(updated_at) = julianday(?1)
                        AND (?2 = ''
                             OR updated_at > ?1
                             OR (updated_at = ?1 AND id > ?2)))
                 ORDER BY julianday(updated_at) ASC, updated_at ASC, id ASC
                 LIMIT ?3",
            )?;
            stmt.query_map(params![ts, id, fetch], |row| row.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?
        } else {
            let mut stmt = conn.prepare(
                "SELECT id FROM recordings
                 ORDER BY julianday(updated_at) ASC, updated_at ASC, id ASC
                 LIMIT ?1",
            )?;
            stmt.query_map(params![fetch], |row| row.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?
        };

        let has_more = ids.len() as i64 > limit_i64;
        let mut out = ids;
        if has_more {
            out.truncate(limit_i64 as usize);
        }
        Ok((out, has_more))
    }

    /// Ledger entries with `purged_at > since` (all entries when `since`
    /// is `None` — a fresh client's first pull), ordered by `purged_at`.
    ///
    /// `since` is the client's composite keyset cursor; only its timestamp
    /// component participates here (the ledger has no id ordering), so the
    /// `|id` suffix is stripped via [`split_cursor`] before comparing. Without
    /// the strip, a `purged_at` string-equal to the cursor's timestamp would
    /// compare LESS than `ts|id` (the suffix makes the cursor longer) and the
    /// notification would be silently dropped — the under-selection direction
    /// this method must never take.
    ///
    /// The comparison is a plain string `>` on `purged_at`. That is safe
    /// here even though [`cmp_lww_timestamps`] exists, because every row in
    /// `purged_recordings` is written by the purge path in `recordings.rs`
    /// (`purge_soft_deleted_with_ledger` / `purge_soft_deleted_core`) with a single-format
    /// `to_rfc3339()` timestamp (T-format, `+00:00` offset), so the table
    /// compares consistently with itself. The cursor is *normally* the
    /// client's `advance_cursor` output (the same format), but a legacy
    /// space-format value passes through `advance_cursor` unchanged — and
    /// in string comparison `' '` sorts before `'T'`, so such a cursor can
    /// only make the filter select MORE entries than strictly-newer, never
    /// fewer. Over-selection is harmless: re-delivering an already-applied
    /// purge ref is an idempotent no-op in [`Self::apply_purged_refs`]
    /// (already-tombstoned rows keep their `deleted_at`). The dangerous
    /// direction — under-selection, which would silently drop a purge
    /// notification — has no reachable cause: a `Z`-offset cursor never
    /// reaches this comparison because `advance_cursor` only ever forwards
    /// the batch's own stored timestamp string (or a clamped `to_rfc3339()`
    /// local-now value, `+00:00`), and the only non-T-format value that
    /// survives it (space format) can only make the cursor compare as
    /// older — which over-selects.
    pub fn purged_since(conn: &Connection, since: Option<&str>) -> DbResult<Vec<PurgedRef>> {
        let mut stmt =
            conn.prepare("SELECT id, purged_at FROM purged_recordings ORDER BY purged_at, id")?;
        let mut refs: Vec<PurgedRef> = stmt
            .query_map([], |r| {
                Ok(PurgedRef {
                    id: r.get(0)?,
                    purged_at: r.get(1)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        // Sort chronologically across mixed timestamp formats (Z vs +00:00 vs
        // space-separated) so peer-received PurgedRefs and local entries
        // compare identically under `cmp_lww_timestamps`.
        refs.sort_by(|a, b| {
            cmp_lww_timestamps(&a.purged_at, &b.purged_at).then_with(|| a.id.cmp(&b.id))
        });
        if let Some(since) = since {
            let (ts, _) = split_cursor(since);
            refs.retain(|r| cmp_lww_timestamps(&r.purged_at, ts) == std::cmp::Ordering::Greater);
        }
        Ok(refs)
    }

    /// Arrival-watermark query over `purged_recordings` (H3): returns every
    /// ledger entry whose local/server arrival watermark
    /// `COALESCE(recorded_at, purged_at)` is strictly newer than `since`
    /// (all entries when `since` is `None`), ordered chronologically by
    /// `(watermark, purged_at, id)`, together with the newest watermark
    /// observed (`Option<String>`).
    ///
    /// Separating `recorded_at` (local/server wall clock when the entry was
    /// committed) from `purged_at` (logical LWW deletion timestamp) closes
    /// two H3 failure modes:
    /// 1. Delayed/offline `PurgedRef` pushes arriving with `purged_at < T2`
    ///    receive `recorded_at = server_now > T2`, so peers pulling with
    ///    `since = T2` still receive the purge notification (with its
    ///    original logical `purged_at` intact for LWW).
    /// 2. Fast-clock peer `PurgedRef`s with `purged_at = now + 1h` receive
    ///    `recorded_at = local_now`, so advancing a push cursor to the
    ///    returned watermark never starves subsequent local purges.
    pub fn purged_since_recorded(
        conn: &Connection,
        since: Option<&str>,
    ) -> DbResult<(Vec<PurgedRef>, Option<String>)> {
        let mut stmt = conn.prepare(
            "SELECT id, purged_at, COALESCE(recorded_at, purged_at)
             FROM purged_recordings
             ORDER BY COALESCE(recorded_at, purged_at), purged_at, id",
        )?;
        let mut rows: Vec<(PurgedRef, String)> = stmt
            .query_map([], |r| {
                Ok((
                    PurgedRef {
                        id: r.get(0)?,
                        purged_at: r.get(1)?,
                    },
                    r.get::<_, String>(2)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows.sort_by(|(a, aw), (b, bw)| {
            cmp_lww_timestamps(aw, bw)
                .then_with(|| cmp_lww_timestamps(&a.purged_at, &b.purged_at))
                .then_with(|| a.id.cmp(&b.id))
        });
        if let Some(since) = since {
            let (ts, _) = split_cursor(since);
            rows.retain(|(_, w)| cmp_lww_timestamps(w, ts) == std::cmp::Ordering::Greater);
        }
        let max_watermark = rows.last().map(|(_, w)| w.clone());
        let refs = rows.into_iter().map(|(r, _)| r).collect();
        Ok((refs, max_watermark))
    }

    /// Return all entries in the local `purged_recordings` ledger ordered
    /// chronologically by `purged_at`, for client → server purge push
    /// (`POST /v1/content/sync`).
    pub fn list_purged_refs(conn: &Connection) -> DbResult<Vec<PurgedRef>> {
        Self::purged_since(conn, None)
    }

    // -----------------------------------------------------------------
    // Merge
    // -----------------------------------------------------------------

    /// Merge a batch of remote recordings into the local store using
    /// per-field last-write-wins.
    ///
    /// See the module docs for the wire format. The whole batch runs inside a
    /// single transaction; a failure rolls back all writes so the local store
    /// is never left half-merged.
    ///
    /// Returns the list of conflicts (local won) and the IDs of recordings
    /// whose local data changed.
    pub fn merge_incoming(conn: &Connection, remotes: &[SyncRecording]) -> DbResult<MergeResult> {
        validate_merge_incoming_batch(remotes)?;

        // Whole batch inside one IMMEDIATE transaction: acquires the WAL write
        // lock up front (avoiding `SQLITE_BUSY_SNAPSHOT` on read-then-write
        // upgrades) and rolls back all writes on any error.
        let tx = crate::unchecked_transaction_immediate(conn)?;
        let result = Self::merge_incoming_in_tx(&tx, remotes)?;
        tx.commit()?;

        tracing::info!(
            remote_count = remotes.len(),
            conflict_count = result.conflicts.len(),
            changed_count = result.changed_recording_ids.len(),
            "sync merge complete"
        );

        Ok(result)
    }

    /// Atomically merge incoming recordings AND apply incoming purge
    /// notifications inside ONE `BEGIN IMMEDIATE` transaction. Both batches
    /// are validated up front; any failure in either step rolls back the
    /// entire commit.
    pub fn merge_incoming_and_apply_purged_refs(
        conn: &Connection,
        remotes: &[SyncRecording],
        purged: &[PurgedRef],
    ) -> DbResult<(MergeResult, PurgeApplyOutcome)> {
        validate_merge_incoming_batch(remotes)?;
        validate_purged_refs_batch(purged)?;

        let tx = crate::unchecked_transaction_immediate(conn)?;
        let merge_result = Self::merge_incoming_in_tx(&tx, remotes)?;
        let purge_outcome = Self::apply_purged_refs_in_tx(&tx, purged)?;
        tx.commit()?;

        tracing::info!(
            remote_count = remotes.len(),
            purged_count = purged.len(),
            conflict_count = merge_result.conflicts.len(),
            changed_count = merge_result.changed_recording_ids.len(),
            tombstoned_count = purge_outcome.tombstoned_recording_ids.len(),
            ledger_changed_count = purge_outcome.ledger_changed_count,
            "sync merge+purge complete"
        );

        Ok((merge_result, purge_outcome))
    }

    /// Transaction-free core of [`Self::merge_incoming`]. Caller must hold an
    /// active `IMMEDIATE` transaction and have validated `remotes` via
    /// [`validate_merge_incoming_batch`].
    fn merge_incoming_in_tx(conn: &Connection, remotes: &[SyncRecording]) -> DbResult<MergeResult> {
        let mut conflicts: Vec<MergeConflict> = Vec::new();
        let mut changed: Vec<String> = Vec::new();

        for remote in remotes {
            let id_str = &remote.id;
            let id = match uuid::Uuid::parse_str(id_str) {
                Ok(u) => u,
                Err(e) => {
                    return Err(DbError::UuidParse(
                        e.to_string(),
                        "SyncRecording.id".to_string(),
                    ));
                }
            };

            let local_exists = local_recording_exists(conn, id_str)?;

            // ----- Deletion handling (whole-row tombstone) -----
            if let Some(remote_deleted) = &remote.deleted_at {
                if local_exists {
                    let (local_deleted, local_updated): (Option<String>, Option<String>) =
                        match conn.query_row(
                            "SELECT deleted_at, updated_at FROM recordings WHERE id = ?1",
                            [id_str],
                            |row| Ok((row.get(0)?, row.get(1)?)),
                        ) {
                            Ok(v) => v,
                            // Unreachable in practice (`local_exists` was
                            // checked inside this same transaction) — treat as
                            // nothing-to-do rather than failing the whole batch.
                            Err(rusqlite::Error::QueryReturnedNoRows) => continue,
                            Err(e) => return Err(DbError::from(e)),
                        };
                    match local_deleted {
                        None => {
                            // Local live, remote tombstoned → timestamped LWW.
                            // A remote deletion at or after the local edit
                            // tombstones the row (ties go to the tombstone —
                            // deletions win ties); a strictly newer local edit
                            // keeps the row live and will be pushed back to the
                            // deleting peer. A NULL local `updated_at` sorts
                            // oldest, so a legacy row never outlives a real
                            // deletion.
                            if cmp_lww_timestamps(
                                remote_deleted,
                                local_updated.as_deref().unwrap_or(""),
                            ) != std::cmp::Ordering::Less
                            {
                                Self::sync_tombstone(conn, id_str, remote_deleted)?;
                                changed.push(id_str.clone());
                                tracing::info!(
                                    recording_id = %id_str,
                                    "sync: applied remote tombstone (deletion at or after local edit)"
                                );
                            } else {
                                tracing::debug!(
                                    recording_id = %id_str,
                                    "sync: local edit newer than remote tombstone; keeping row live"
                                );
                            }
                        }
                        Some(local_ts) => {
                            // Both deleted — nothing to reconcile; the local
                            // tombstone always stands (even when the remote
                            // one is later). Any UPDATE here would fire the
                            // FTS update trigger's 'delete' against absent
                            // index state (tombstoned rows are de-indexed
                            // from `recordings_fts` → SQLITE_CORRUPT), so
                            // this is deliberately a conservative no-op:
                            // keeping the local timestamp just means purge
                            // waits a little longer, and peers converge —
                            // any peer holding the other tombstone keeps it
                            // by the same rule.
                            if cmp_lww_timestamps(remote_deleted, &local_ts)
                                == std::cmp::Ordering::Less
                            {
                                tracing::debug!(
                                    recording_id = %id_str,
                                    "sync: both sides deleted; peer holds an earlier tombstone (FTS-safe no-op)"
                                );
                            }
                        }
                    }
                    // Once deleted, skip field-level merge for this recording.
                    continue;
                } else {
                    // Remote is a tombstone for a recording we don't have —
                    // insert it as a tombstone so the deletion is durable,
                    // unless the purge ledger already records this id: the
                    // ledger row itself makes the deletion durable, and
                    // re-inserting would resurrect a purged recording's row.
                    if Self::purge_ledger_refuses(conn, id_str)? {
                        tracing::warn!(
                            recording_id = %id_str,
                            "sync: refused tombstone insert of purged recording"
                        );
                        continue;
                    }
                    Self::insert_remote_recording(conn, remote)?;
                    changed.push(id_str.clone());
                    continue;
                }
            }

            // ----- New recording (no local row) → insert + all revisions -----
            if !local_exists {
                if Self::purge_ledger_refuses(conn, id_str)? {
                    tracing::warn!(recording_id = %id_str,
                        "sync: refused re-insert of purged recording (stale copy from a machine that missed the deletion)");
                    continue;
                }
                Self::insert_remote_recording(conn, remote)?;
                for (field, value) in &remote.fields {
                    if Self::apply_field(conn, id_str, field, &value.value)? {
                        Self::upsert_revision(
                            conn,
                            &id,
                            field,
                            &value.updated_at,
                            value.origin_device.as_deref(),
                        )?;
                    }
                }
                // Stamp the synced_from marker AFTER the field merge loop,
                // so it survives even if the sender's metadata field
                // overwrites the initial value set by insert_remote_recording.
                // Non-fatal: the badge is cosmetic and must never block
                // the data sync from completing.
                if let Err(e) = Self::stamp_synced_origin(conn, id_str, remote) {
                    tracing::warn!(
                        recording_id = %id_str,
                        error_kind = e.phi_safe_category(),
                        "sync: stamp_synced_origin failed (non-fatal, badge will be missing)"
                    );
                }
                Self::apply_incoming_audio_declaration(conn, &id, remote)?;
                changed.push(id_str.clone());
                continue;
            }

            // ----- Existing recording → restore check, then per-field LWW -----
            // A local tombstone guards every field write (`apply_field`'s
            // `deleted_at IS NULL`), so a live incoming row must first beat
            // the tombstone's timestamp to matter: a strictly newer live row
            // means a peer restored the recording — revive it (FTS-safe) and
            // fall through so the field loop below can apply the peer's
            // edits. An older live row is a pre-delete copy — the tombstone
            // stands and the row is skipped entirely (fields stay guarded,
            // and we don't emit the apply_field 0-rows warning per field).
            let local_deleted: Option<String> = match conn.query_row(
                "SELECT deleted_at FROM recordings WHERE id = ?1",
                [id_str],
                |r| r.get(0),
            ) {
                Ok(v) => v,
                // Defensive: `local_exists` was checked inside this same
                // transaction, so a missing row here is a vanishing edge —
                // skip it rather than failing the whole batch. Real DB errors
                // (I/O, busy) are propagated; swallowing them would silently
                // skip a legitimate restore while the cursor advances.
                Err(rusqlite::Error::QueryReturnedNoRows) => continue,
                Err(e) => return Err(DbError::from(e)),
            };
            if let Some(local_del) = &local_deleted {
                // H3: Respect `purged_recordings` even when a local tombstone
                // row still exists (e.g. server or peer kept a local undo
                // tombstone after `apply_purged_refs`). A stale peer that was
                // offline across the purge and edited its copy at `T3 > T1`
                // must NEVER resurrect a permanently purged recording via
                // `sync_restore`. Only an explicit local user `restore()`
                // clears the local ledger entry.
                if Self::purge_ledger_refuses(conn, id_str)? {
                    tracing::warn!(
                        recording_id = %id_str,
                        "sync: refused remote restore of permanently purged recording"
                    );
                    continue;
                }
                if cmp_lww_timestamps(&remote.updated_at, local_del) == std::cmp::Ordering::Greater
                {
                    Self::sync_restore(conn, id_str, &remote.updated_at)?;
                    changed.push(id_str.clone());
                    tracing::info!(
                        recording_id = %id_str,
                        "sync: remote live row newer than local tombstone; restored"
                    );
                    // Fall through: the field loop is now unblocked.
                } else {
                    tracing::debug!(
                        recording_id = %id_str,
                        "sync: local tombstone newer than remote live row; staying deleted"
                    );
                    continue;
                }
            }

            let local_revisions = Self::revisions_for(conn, &id)?;
            let local_map: HashMap<&str, &FieldRevision> = local_revisions
                .iter()
                .map(|r| (r.field.as_str(), r))
                .collect();

            let mut row_changed = false;
            let mut applied_max_ts: Option<&str> = None;
            for (field, remote_value) in &remote.fields {
                // Stage14 E1a: for the metadata column, the logical synopsis
                // target's delta must be observed BEFORE the winning write
                // replaces the whole column.
                let synopsis_before: Option<String> = if field.as_str() == "metadata" {
                    current_synopsis(conn, id_str)?
                } else {
                    None
                };
                match local_map.get(field.as_str()) {
                    None => {
                        // No local revision → remote wins by default, ONLY if
                        // the field is recognized and accepted by `apply_field`.
                        if Self::apply_field(conn, id_str, field, &remote_value.value)? {
                            Self::upsert_revision(
                                conn,
                                &id,
                                field,
                                &remote_value.updated_at,
                                remote_value.origin_device.as_deref(),
                            )?;
                            Self::advance_identity_for_winning_field(
                                conn,
                                &id,
                                field.as_str(),
                                synopsis_before,
                            )?;
                            row_changed = true;
                            applied_max_ts = Some(match applied_max_ts {
                                Some(cur)
                                    if cmp_lww_timestamps(cur, &remote_value.updated_at)
                                        == std::cmp::Ordering::Greater =>
                                {
                                    cur
                                }
                                _ => remote_value.updated_at.as_str(),
                            });
                        }
                    }
                    Some(local_rev) => {
                        // `cmp_lww_timestamps`, not raw `.cmp()`: stored
                        // timestamps legitimately exist in both RFC-3339 and
                        // SQLite formats, and lexicographic compare orders
                        // them wrongly (' ' < 'T') — a stale side could win.
                        match cmp_lww_timestamps(&remote_value.updated_at, &local_rev.updated_at) {
                            std::cmp::Ordering::Greater => {
                                // Remote newer → remote wins ONLY if accepted.
                                if Self::apply_field(conn, id_str, field, &remote_value.value)? {
                                    Self::upsert_revision(
                                        conn,
                                        &id,
                                        field,
                                        &remote_value.updated_at,
                                        remote_value.origin_device.as_deref(),
                                    )?;
                                    Self::advance_identity_for_winning_field(
                                        conn,
                                        &id,
                                        field.as_str(),
                                        synopsis_before,
                                    )?;
                                    row_changed = true;
                                    applied_max_ts = Some(match applied_max_ts {
                                        Some(cur)
                                            if cmp_lww_timestamps(
                                                cur,
                                                &remote_value.updated_at,
                                            ) == std::cmp::Ordering::Greater =>
                                        {
                                            cur
                                        }
                                        _ => remote_value.updated_at.as_str(),
                                    });
                                }
                            }
                            std::cmp::Ordering::Less => {
                                // Local newer → local wins, report conflict.
                                conflicts.push(MergeConflict {
                                    field: field.clone(),
                                    local_updated_at: local_rev.updated_at.clone(),
                                    remote_updated_at: remote_value.updated_at.clone(),
                                });
                            }
                            std::cmp::Ordering::Equal => {
                                // Tie — keep local, no conflict.
                            }
                        }
                    }
                }
            }
            Self::apply_incoming_audio_declaration(conn, &id, remote)?;
            if row_changed {
                let max_ts = applied_max_ts.unwrap_or(remote.updated_at.as_str());
                let current: Option<String> = conn
                    .query_row(
                        "SELECT updated_at FROM recordings WHERE id = ?1 AND deleted_at IS NULL",
                        params![id_str],
                        |row| row.get(0),
                    )
                    .optional()?;
                let bump = match current.as_deref() {
                    Some(cur) => cmp_lww_timestamps(max_ts, cur) != std::cmp::Ordering::Less,
                    None => false, // row vanished/trashed mid-merge — nothing to bump
                };
                if bump {
                    conn.execute(
                        "UPDATE recordings SET updated_at = ?1
                         WHERE id = ?2 AND deleted_at IS NULL",
                        params![max_ts, id_str],
                    )?;
                }
                changed.push(id_str.clone());
            }
        }

        Ok(MergeResult {
            conflicts,
            changed_recording_ids: changed,
        })
    }

    /// True when the purge ledger records ANY row for this id.
    ///
    /// Id-only by design: a machine that was offline across the deletion can
    /// EDIT its stale copy, giving it a fresh `updated_at` that would pierce
    /// a `purged_at >= updated_at` comparison. Genuinely re-created content
    /// always gets a NEW UUID, so same-UUID + a ledger hit is always a stale
    /// copy of a recording the practice deleted and the server purged.
    ///
    /// Fails CLOSED on any DB read error (propagates `DbError`) so a transient
    /// SQLite failure can NEVER silently resurrect a permanently purged
    /// recording.
    fn purge_ledger_refuses(conn: &Connection, id: &str) -> DbResult<bool> {
        let count: i64 = conn.query_row(
            "SELECT COUNT(*) FROM purged_recordings WHERE id = ?1",
            [id],
            |r| r.get(0),
        )?;
        Ok(count > 0)
    }

    /// Stage14 E1a: advance LOCAL content identity for a remote field
    /// write that WON the per-field LWW comparison, inside the same batch
    /// transaction as the content write and revision stamp. Losing, equal
    /// and rejected fields never reach this. A winning content column
    /// always advances; the metadata column advances the logical synopsis
    /// target only when the synopsis actually changed across the write
    /// (overwrite or removal) — sibling metadata (stats/format/context)
    /// never stamps a text identity.
    fn advance_identity_for_winning_field(
        conn: &Connection,
        id: &uuid::Uuid,
        field: &str,
        synopsis_before: Option<String>,
    ) -> DbResult<()> {
        if let Some(content_field) =
            ContentField::from_str_exact(field).filter(|f| f.column().is_some())
        {
            ContentIdentityRepo::advance_in_tx(conn, id, content_field)?;
        } else if field == "metadata" {
            let after = current_synopsis(conn, &id.to_string())?;
            if after != synopsis_before {
                ContentIdentityRepo::advance_in_tx(conn, id, ContentField::Synopsis)?;
            }
        }
        Ok(())
    }

    /// Write a single field value to the `recordings` table.
    ///
    /// Dispatches on the field name to build a targeted UPDATE. Text fields
    /// accept a JSON string; `tags`, `metadata`, and `processing_status`
    /// store the JSON value directly (their columns are JSON text). Unknown
    /// field names are a no-op (logged) so a newer server field doesn't
    /// break an older client.
    ///
    /// The UPDATE is guarded with `deleted_at IS NULL`: a local tombstone
    /// wins over a peer's field edit (the recording is deleted locally, so
    /// the skipped edit is correct), and — critically — an UPDATE on a
    /// soft-deleted row would fire the `recordings_fts_update` trigger
    /// against a de-indexed row (SQLITE_CORRUPT). The guard makes the edit
    /// a clean no-op; the sync cursor still advances.
    fn apply_field(
        conn: &Connection,
        recording_id: &str,
        field: &str,
        value: &serde_json::Value,
    ) -> DbResult<bool> {
        // For text columns the wire payload is a JSON string; extract it.
        // For JSON columns (tags, metadata, processing_status) store the
        // serialized JSON as-is.
        let text_value: Option<String> = match value {
            serde_json::Value::Null => None,
            serde_json::Value::String(s) => Some(s.clone()),
            other => Some(other.to_string()),
        };

        // Validate against closed field allowlist first; NEVER log unknown
        // peer-supplied field keys verbatim (AGENTS.md PHI rule).
        let column = match field {
            "transcript" | "soap_note" | "referral" | "letter" | "peer_discussion" | "chat"
            | "patient_name" => field,
            "tags" | "metadata" | "processing_status" => field,
            _ => {
                tracing::warn!(
                    category = "unknown_sync_field",
                    "sync: ignoring unknown field"
                );
                return Ok(false);
            }
        };

        // Guard non-nullable JSON columns (`tags`, `metadata`) against explicit
        // `Value::Null` clears; nullable text columns allow `Value::Null` to
        // propagate field clears via LWW.
        if matches!(column, "tags" | "metadata") && value.is_null() {
            tracing::warn!(
                field = column,
                "sync: apply_field received null for non-nullable JSON field, skipping"
            );
            return Ok(false);
        }

        // Validate processing_status before writing — a malformed or NULL wire
        // value would either silently downgrade a Completed recording to Pending
        // or trip SQLite's NOT NULL constraint and roll back the entire sync batch.
        if column == "processing_status" {
            let valid = text_value.as_deref().is_some_and(|val_str| {
                serde_json::from_str::<medical_core::types::recording::ProcessingStatus>(val_str)
                    .is_ok()
            });
            if !valid {
                tracing::warn!(
                    field = column,
                    "sync: apply_field received invalid or null processing_status value, skipping to avoid constraint failure or silent downgrade"
                );
                return Ok(false);
            }
        }

        let sql =
            format!("UPDATE recordings SET {column} = ?1 WHERE id = ?2 AND deleted_at IS NULL");
        let changed = conn.execute(&sql, params![text_value, recording_id])?;
        if changed == 0 {
            tracing::warn!(
                recording_id = %recording_id,
                field = column,
                "sync: apply_field updated 0 rows (recording missing, or locally trashed — tombstone wins)"
            );
            return Ok(false);
        }
        Ok(true)
    }

    /// Insert a brand-new recording row from a `SyncRecording`.
    ///
    /// Used when a recording arrives that doesn't exist locally. Audio-path
    /// columns are set to safe defaults since the audio file is synced
    /// separately (the recordings table row must exist before field
    /// revisions can reference it).
    fn insert_remote_recording(conn: &Connection, remote: &SyncRecording) -> DbResult<()> {
        let tags_json = serde_json::json!([]).to_string();
        // Use the remote's actual processing_status if present and valid,
        // instead of a hardcoded "pending" that could silently downgrade
        // a Completed recording.
        let status_json = remote
            .fields
            .get("processing_status")
            .map(|v| v.value.to_string())
            .filter(|s| {
                serde_json::from_str::<medical_core::types::recording::ProcessingStatus>(s).is_ok()
            })
            .unwrap_or_else(|| serde_json::json!({"status": "pending"}).to_string());
        // Stamp metadata with a synced_from marker so the receiving machine
        // can display a "remote" badge. Uses the first field revision's
        // origin_device if available, otherwise "remote".
        let origin = remote
            .fields
            .values()
            .find_map(|v| v.origin_device.clone())
            .unwrap_or_else(|| "remote".to_string());
        let metadata_json = serde_json::json!({"synced_from": origin}).to_string();
        let local_deleted_at = remote
            .deleted_at
            .as_deref()
            .map(|_| chrono::Utc::now().to_rfc3339());
        // HIPAA (#7-MED-2): when inserting a remote tombstone for a recording
        // this device never owned, strip `patient_name` so PHI is not written
        // to disk solely to hold a deletion tombstone.
        let patient_name = if remote.deleted_at.is_some() {
            None
        } else {
            remote.patient_name.as_deref()
        };
        conn.execute(
            "INSERT INTO recordings (
                id, filename, transcript, soap_note, referral, letter, peer_discussion, chat,
                patient_name, audio_path, duration_seconds, file_size_bytes,
                stt_provider, ai_provider, tags, processing_status, created_at, metadata,
                updated_at, deleted_at, local_deleted_at
             ) VALUES (
                ?1, ?2, NULL, NULL, NULL, NULL, NULL, NULL,
                ?3, ?4, ?5, ?6,
                ?7, ?8, ?9, ?10, ?11, ?12,
                ?13, ?14, ?15
             )",
            params![
                remote.id,
                remote.filename,
                patient_name,
                "", // audio_path placeholder — real audio synced separately
                remote.duration_seconds,
                remote.file_size_bytes.map(|n| n as i64),
                remote.stt_provider,
                remote.ai_provider,
                tags_json,
                status_json,
                remote.created_at,
                metadata_json,
                remote.updated_at,
                remote.deleted_at,
                local_deleted_at,
            ],
        )?;

        // The INSERT above fires `recordings_fts_insert` unconditionally, so
        // a row inserted AS a tombstone (the insert-as-tombstone path in
        // `merge_incoming`) would otherwise sit indexed while tombstoned.
        // De-index immediately inside the caller's transaction and propagate
        // any FTS failure so a tombstoned row can never commit while still
        // indexed in `recordings_fts`.
        if remote.deleted_at.is_some() {
            conn.execute(
                "INSERT INTO recordings_fts(recordings_fts, rowid, id, filename, transcript, soap_note, referral, letter, patient_name)
                 SELECT 'delete', rowid, id, filename, transcript, soap_note, referral, letter, patient_name
                 FROM recordings WHERE id = ?1",
                [&remote.id],
            )?;
        }

        // Stage14 E1a: seed durable content identity for the newly inserted
        // row (fresh incarnation, all seven fields at generation 0) in this
        // same batch transaction. The remote fields applied by the caller
        // right after the insert are the row's INITIAL materialization —
        // they do not advance anything; identity generation 0 IS that
        // state. A later same-UUID reinsert (after purge) gets a fresh
        // incarnation by construction.
        let id = uuid::Uuid::parse_str(&remote.id).map_err(|e| {
            DbError::UuidParse(e.to_string(), format!("SyncRecording.id = {}", remote.id))
        })?;
        ContentIdentityRepo::initialize_recording_in_tx(conn, &id)?;
        Ok(())
    }

    /// Apply an incoming audio declaration to the local-only evidence
    /// (Stage02 B1a wire rules). Called from BOTH sync insert and
    /// existing-row merge paths. Semantics:
    ///
    /// - No declaration (legacy peer) → no state change (UNKNOWN).
    /// - Unsupported declaration version → no state change (UNKNOWN),
    ///   logged.
    /// - Recognized REQUIRED without local audio → intentional
    ///   REMOTE_DEFERRED (never proof of remote recoverability).
    /// - A locally FINALIZED verified binding is preserved: remote
    ///   metadata can never reset it (guard result logged, not an
    ///   error — keeping local evidence IS the correct merge outcome).
    /// - Any other evidence-write failure propagates so the merge
    ///   transaction rolls back (no half-merged state).
    // Also validate the timestamp helper used before sync writes.
    fn apply_incoming_audio_declaration(
        conn: &Connection,
        id: &uuid::Uuid,
        remote: &SyncRecording,
    ) -> DbResult<()> {
        let Some(declaration) = &remote.audio else {
            // Legacy/omitted declaration: stays UNKNOWN. Never NONE,
            // never confirmed-remote.
            return Ok(());
        };
        if declaration.version != 1 {
            tracing::warn!(
                recording_id = %id,
                version = declaration.version,
                "sync: unsupported audio declaration version; obligation stays UNKNOWN"
            );
            return Ok(());
        }
        let obligation = declaration.obligation.to_persisted();
        match crate::audio_artifacts::AudioArtifactsRepo::apply_remote_declaration(
            conn,
            id,
            obligation,
            remote.fields.values().find_map(|v| v.origin_device.clone()),
        ) {
            Ok(_) => Ok(()),
            Err(DbError::Constraint(msg))
                if msg.contains("cannot be downgraded by remote metadata") =>
            {
                // Local finalized evidence wins over remote metadata.
                tracing::debug!(
                    recording_id = %id,
                    "sync: kept local finalized audio evidence over remote declaration"
                );
                Ok(())
            }
            Err(e) => Err(e),
        }
    }

    /// Merge a `synced_from` key into the recording's metadata JSON after the
    /// per-field merge loop has applied the sender's metadata. This ensures
    /// the origin stamp survives even when the sender's metadata field
    /// overwrites the placeholder set by `insert_remote_recording`.
    fn stamp_synced_origin(conn: &Connection, id: &str, remote: &SyncRecording) -> DbResult<()> {
        // Read the current metadata (may have been updated by apply_field).
        let current: String = conn.query_row(
            "SELECT metadata FROM recordings WHERE id = ?1",
            [id],
            |row| row.get::<_, String>(0),
        )?;
        let mut meta: serde_json::Value =
            serde_json::from_str(&current).unwrap_or(serde_json::Value::Null);
        if meta.is_null() {
            meta = serde_json::json!({});
        }
        // Ensure metadata is a JSON object. If it's not (e.g. a string or
        // number from a malformed peer), wrap it to preserve the original
        // value rather than discarding it.
        if !meta.is_object() {
            meta = serde_json::json!({ "original": meta });
        }
        // After the above guards, meta is guaranteed to be a JSON object.
        let obj = meta
            .as_object_mut()
            .expect("metadata is object after guards");
        if !obj.contains_key("synced_from") {
            let origin = remote
                .fields
                .values()
                .find_map(|v| v.origin_device.clone())
                .unwrap_or_else(|| "remote".to_string());
            obj.insert("synced_from".to_string(), serde_json::json!(origin));
        }
        let updated = meta.to_string();
        conn.execute(
            "UPDATE recordings SET metadata = ?1 WHERE id = ?2",
            params![updated, id],
        )?;
        Ok(())
    }

    // -----------------------------------------------------------------
    // Sync-driven tombstone / restore primitives
    // -----------------------------------------------------------------

    /// Tombstone a live local row from a sync peer's deletion, with a
    /// separate local undo clock after the caller accepts the peer deletion.
    /// Preserve the peer's timestamp for LWW and outgoing sync. Mirrors
    /// `RecordingsRepo::soft_delete`'s FTS discipline: UPDATE first, then
    /// remove the FTS row with the *currently indexed* column values in ONE
    /// transaction (opening an IMMEDIATE transaction when called standalone).
    /// Errors from FTS de-indexing propagate and roll back the tombstone.
    /// Missing row / already-tombstoned → clean no-op.
    pub fn sync_tombstone(conn: &Connection, id: &str, deleted_at: &str) -> DbResult<()> {
        if conn.is_autocommit() {
            let tx = crate::unchecked_transaction_immediate(conn)?;
            Self::sync_tombstone_in_tx(&tx, id, deleted_at)?;
            tx.commit()?;
            Ok(())
        } else {
            Self::sync_tombstone_in_tx(conn, id, deleted_at)
        }
    }

    fn sync_tombstone_in_tx(conn: &Connection, id: &str, deleted_at: &str) -> DbResult<()> {
        let local_deleted_at = chrono::Utc::now().to_rfc3339();
        let changed = conn.execute(
            "UPDATE recordings SET deleted_at = ?1, updated_at = ?1, local_deleted_at = ?3
             WHERE id = ?2 AND deleted_at IS NULL",
            params![deleted_at, id, local_deleted_at],
        )?;
        // Only de-index when the UPDATE actually tombstoned the row. Unlike
        // `soft_delete` (which errors out on 0 rows and can therefore assume
        // it runs on live rows), the no-op case here must NOT fire the FTS
        // 'delete': the row was never indexed (missing) or is already
        // de-indexed (tombstoned). Propagate any FTS failure so the caller's
        // transaction rolls back rather than committing an indexed tombstone.
        if changed > 0 {
            conn.execute(
                "INSERT INTO recordings_fts(recordings_fts, rowid, id, filename, transcript, soap_note, referral, letter, patient_name)
                 SELECT 'delete', rowid, id, filename, transcript, soap_note, referral, letter, patient_name
                 FROM recordings WHERE id = ?1",
                [id],
            )?;
        }
        Ok(())
    }

    /// Record a received `PurgedRef` into the local `purged_recordings`
    /// ledger inside an active transaction, keeping the newer logical
    /// `purged_at` timestamp on conflict (idempotent — avoids sync ping-pong
    /// loops) and stamping `recorded_at` with local/server `Utc::now()` so
    /// delayed/offline purges advance the arrival watermark independently of
    /// peer clocks (H3).
    ///
    /// Returns `Ok(true)` when a new ledger row was inserted or an existing
    /// row's `purged_at` strictly advanced; `Ok(false)` on identical or older
    /// replay.
    fn record_purged_ref_in_tx(conn: &Connection, id: &str, purged_at: &str) -> DbResult<bool> {
        let existing: Option<String> = conn
            .query_row(
                "SELECT purged_at FROM purged_recordings WHERE id = ?1",
                [id],
                |r| r.get(0),
            )
            .optional()?;
        match existing {
            None => {
                let recorded_at = chrono::Utc::now().to_rfc3339();
                conn.execute(
                    "INSERT INTO purged_recordings (id, purged_at, recorded_at) VALUES (?1, ?2, ?3)",
                    params![id, purged_at, recorded_at],
                )?;
                Ok(true)
            }
            Some(cur) if cmp_lww_timestamps(purged_at, &cur) == std::cmp::Ordering::Greater => {
                let recorded_at = chrono::Utc::now().to_rfc3339();
                conn.execute(
                    "UPDATE purged_recordings SET purged_at = ?2, recorded_at = ?3 WHERE id = ?1",
                    params![id, purged_at, recorded_at],
                )?;
                Ok(true)
            }
            Some(_) => Ok(false),
        }
    }

    /// Apply purge notifications from a peer (pull response OR client push)
    /// atomically inside ONE `BEGIN IMMEDIATE` transaction:
    ///
    /// - Live local row with `local_updated > p.purged_at`: restored/edited
    ///   after the purge — kept live and NOT written to `purged_recordings`
    ///   so LWW semantics remain consistent.
    /// - Live local row with `local_updated <= p.purged_at`: tombstoned
    ///   (FTS-safe, with local undo window) AND recorded in `purged_recordings`.
    /// - Already-tombstoned or unknown id: existing tombstone (or absence in
    ///   `recordings`) is preserved, AND the id is recorded in local
    ///   `purged_recordings` so future stale re-inserts from other peers are
    ///   refused and purge notifications propagate onward.
    pub fn apply_purged_refs(conn: &Connection, purged: &[PurgedRef]) -> DbResult<()> {
        if purged.is_empty() {
            return Ok(());
        }
        validate_purged_refs_batch(purged)?;
        let tx = crate::unchecked_transaction_immediate(conn)?;
        let _ = Self::apply_purged_refs_in_tx(&tx, purged)?;
        tx.commit()?;
        Ok(())
    }

    /// Transaction-free core of [`Self::apply_purged_refs`]. Caller must hold
    /// an active `IMMEDIATE` transaction and have validated `purged` via
    /// [`validate_purged_refs_batch`].
    fn apply_purged_refs_in_tx(
        tx: &Connection,
        purged: &[PurgedRef],
    ) -> DbResult<PurgeApplyOutcome> {
        let mut outcome = PurgeApplyOutcome::default();
        for p in purged {
            let local_row: Option<(Option<String>, Option<String>)> = tx
                .query_row(
                    "SELECT deleted_at, updated_at FROM recordings WHERE id = ?1",
                    [&p.id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            match local_row {
                Some((None, local_updated)) => {
                    // Live copy exists locally. Compare timestamps with
                    // `cmp_lww_timestamps` (handles mixed formats; ties
                    // tombstone — deletions win ties).
                    if cmp_lww_timestamps(local_updated.as_deref().unwrap_or(""), &p.purged_at)
                        == std::cmp::Ordering::Greater
                    {
                        tracing::info!(
                            recording_id = %p.id,
                            "sync: purge notification older than live row — keeping restored recording live"
                        );
                        continue;
                    }
                    Self::sync_tombstone_in_tx(tx, &p.id, &p.purged_at)?;
                    outcome.tombstoned_recording_ids.push(p.id.clone());
                    if Self::record_purged_ref_in_tx(tx, &p.id, &p.purged_at)? {
                        outcome.ledger_changed_count += 1;
                    }
                    tracing::info!(
                        recording_id = %p.id,
                        "sync: tombstoned local copy of purged recording"
                    );
                }
                Some((Some(_), _)) | None => {
                    // Already tombstoned (keeps its own `deleted_at`) or
                    // unseen locally (not inserted into `recordings`): record
                    // in `purged_recordings` so stale copies cannot resurrect
                    // it later and the purge propagates to other peers.
                    if Self::record_purged_ref_in_tx(tx, &p.id, &p.purged_at)? {
                        outcome.ledger_changed_count += 1;
                    }
                }
            }
        }
        Ok(outcome)
    }

    /// Revive a tombstoned local row from a sync peer's newer restore, with
    /// the restore's `updated_at`. Mirrors `RecordingsRepo::restore`'s FTS
    /// discipline: re-index BEFORE the UPDATE (the update trigger fires a
    /// 'delete' for the old values that must match indexed state). Does NOT
    /// stamp `retention_exempt` — the origin machine's restore stamped it
    /// and it travels in the synced `metadata` field. Missing / live row →
    /// clean no-op.
    pub fn sync_restore(conn: &Connection, id: &str, updated_at: &str) -> DbResult<()> {
        // EXISTS always returns exactly one row, so any error here is a
        // genuine DB failure — propagate it. Swallowing it as "not
        // tombstoned" (.unwrap_or(false)) would silently skip the restore
        // while the sync cursor advances, permanently losing the peer's
        // restore.
        let tombstoned: bool = match conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM recordings WHERE id = ?1 AND deleted_at IS NOT NULL)",
            [id],
            |r| r.get(0),
        ) {
            Ok(v) => v,
            // Theoretically unreachable (EXISTS always yields a row); treat
            // it as not-tombstoned rather than failing the sync batch.
            Err(rusqlite::Error::QueryReturnedNoRows) => false,
            Err(e) => return Err(DbError::from(e)),
        };
        if !tombstoned {
            return Ok(());
        }
        // Membership probe before the re-index: a tombstoned row can
        // ALREADY be indexed (`set_encryption_done` re-indexes trashed
        // rows unconditionally), and an unconditional insert here would
        // double-index it — duplicate search results and index drift. A
        // probe error falls back to inserting (the historical behavior;
        // skipping on a failed probe could leave a restored row
        // unfindable). See `RecordingsRepo::fts_row_indexed`.
        match crate::recordings::RecordingsRepo::fts_row_indexed(conn, id) {
            Ok(true) => {}
            probe => {
                if let Err(e) = probe {
                    tracing::warn!(
                        error_kind = e.phi_safe_category(),
                        "sync_restore: FTS membership probe failed; re-indexing anyway"
                    );
                }
                conn.execute(
                    "INSERT INTO recordings_fts(rowid, id, filename, transcript, soap_note, referral, letter, patient_name)
                     SELECT rowid, id, filename, transcript, soap_note, referral, letter, patient_name
                     FROM recordings WHERE id = ?1",
                    [id],
                )?;
            }
        }
        let changed = conn.execute(
            "UPDATE recordings SET deleted_at = NULL, local_deleted_at = NULL, updated_at = ?1
             WHERE id = ?2 AND deleted_at IS NOT NULL",
            params![updated_at, id],
        )?;
        // Close the probe→UPDATE TOCTOU. If the row flipped to live or was
        // purged between the EXISTS probe and this UPDATE (0 rows changed),
        // the re-insert above either added a duplicate index entry (row went
        // live: it was already indexed) or inserted nothing (row gone).
        // Remove exactly one entry with the mirror 'delete' so a concurrent
        // flip can't leave a duplicate; it is a no-op when nothing was
        // inserted.
        if changed == 0
            && let Err(e) = conn.execute(
                "INSERT INTO recordings_fts(recordings_fts, rowid, id, filename, transcript, soap_note, referral, letter, patient_name)
                 SELECT 'delete', rowid, id, filename, transcript, soap_note, referral, letter, patient_name
                 FROM recordings WHERE id = ?1",
                [id],
            )
        {
            tracing::warn!(
                error_kind = crate::sqlite_error_category(&e),
                "sync_restore: failed to roll back stray FTS re-index"
            );
        }
        Ok(())
    }
}

/// Return `true` if a recording with the given id exists locally (regardless
/// of soft-delete state). Looks only at presence, not content.
fn local_recording_exists(conn: &Connection, id: &str) -> DbResult<bool> {
    let count: i64 = conn.query_row(
        "SELECT COUNT(*) FROM recordings WHERE id = ?1",
        [id],
        |row| row.get(0),
    )?;
    Ok(count > 0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Database;

    /// Typed-queue test helper: an unbound intent for a path.
    fn q_intent(path: &str) -> CleanupIntent {
        use crate::cleanup_intent::{CleanupIntent, CleanupTarget};
        CleanupIntent {
            intent_id: CleanupIntent::mint_intent_id(),
            recording_id: None,
            path: path.to_string(),
            generation: None,
            target: CleanupTarget::Unbound,
            authorized_evidence: None,
        }
    }

    #[test]
    fn cursor_round_trips_through_sync_state() {
        let db = Database::open_in_memory().expect("db");
        let conn = db.conn().expect("conn");

        // Default cursor is empty on a fresh DB.
        let initial = ContentSyncRepo::get_cursor(&conn).expect("get");
        assert!(initial.cursor.is_none());
        assert!(initial.last_pull.is_none());

        ContentSyncRepo::set_cursor(&conn, Some("2026-07-10T00:00:00Z")).expect("set");

        let after = ContentSyncRepo::get_cursor(&conn).expect("get");
        assert_eq!(after.cursor.as_deref(), Some("2026-07-10T00:00:00Z"));
        assert!(after.last_pull.is_some(), "last_pull should be stamped");
    }

    #[test]
    fn pending_audio_queue_round_trips_and_tolerates_bad_state() {
        let db = Database::open_in_memory().expect("db");
        let conn = db.conn().expect("conn");

        // Fresh DB (no row at all) → empty.
        assert!(
            ContentSyncRepo::get_pending_audio_uploads(&conn)
                .expect("get")
                .is_empty()
        );

        // Round-trip.
        let ids = vec!["a".to_string(), "b".to_string()];
        ContentSyncRepo::set_pending_audio_uploads(&conn, &ids).expect("set");
        assert_eq!(
            ContentSyncRepo::get_pending_audio_uploads(&conn).expect("get"),
            ids
        );

        // Clearing is just an empty array write.
        ContentSyncRepo::set_pending_audio_uploads(&conn, &[]).expect("clear");
        assert!(
            ContentSyncRepo::get_pending_audio_uploads(&conn)
                .expect("get")
                .is_empty()
        );

        // The pre-2026-09 migration seeded this key with NULL — must read
        // as empty, not error.
        conn.execute(
            "INSERT OR REPLACE INTO sync_state (key, value) VALUES ('pending_audio_uploads', NULL)",
            [],
        )
        .expect("seed null");
        assert!(
            ContentSyncRepo::get_pending_audio_uploads(&conn)
                .expect("null reads empty")
                .is_empty()
        );

        // Corrupt JSON resets to empty rather than blocking sync.
        conn.execute(
            "UPDATE sync_state SET value = '{not json' WHERE key = 'pending_audio_uploads'",
            [],
        )
        .expect("corrupt");
        assert!(
            ContentSyncRepo::get_pending_audio_uploads(&conn)
                .expect("corrupt reads empty")
                .is_empty()
        );
    }

    #[test]
    fn pending_file_removals_round_trips_and_tolerates_bad_state() {
        let db = Database::open_in_memory().expect("db");
        let conn = db.conn().expect("conn");

        // Fresh DB (no row at all) → empty.
        assert!(
            ContentSyncRepo::get_pending_file_removals(&conn)
                .expect("get")
                .is_empty()
        );

        // Round-trip (v2 typed form, Stage10 C2).
        let intents = vec![q_intent("/recordings/a.wav"), q_intent("/recordings/b.enc")];
        ContentSyncRepo::set_pending_file_removals(&conn, &intents).expect("set");
        assert_eq!(
            ContentSyncRepo::get_pending_file_removals(&conn).expect("get"),
            intents
        );

        // A LEGACY path-array decodes strictly to unbound intents with
        // stable legacy ids — bytes untouched by the read.
        conn.execute(
            "INSERT OR REPLACE INTO sync_state (key, value) VALUES ('pending_file_removals', '[\"/recordings/legacy.enc\"]')",
            [],
        )
        .expect("seed legacy");
        let legacy = ContentSyncRepo::get_pending_file_removals(&conn).expect("legacy get");
        assert_eq!(legacy.len(), 1);
        assert_eq!(legacy[0].path, "/recordings/legacy.enc");
        assert_eq!(
            legacy[0].target,
            crate::cleanup_intent::CleanupTarget::Unbound
        );
        assert!(legacy[0].intent_id.starts_with("legacy-sha256:"));

        // A NULL row (the legacy shape the audio queue tolerates) reads empty.
        conn.execute(
            "INSERT OR REPLACE INTO sync_state (key, value) VALUES ('pending_file_removals', NULL)",
            [],
        )
        .expect("seed null");
        assert!(
            ContentSyncRepo::get_pending_file_removals(&conn)
                .expect("null reads empty")
                .is_empty()
        );

        // Corrupt JSON FAILS CLOSED (durable-cleanup contract): the queue
        // may hold unfulfilled deletion intent, so it must never be reset.
        conn.execute(
            "UPDATE sync_state SET value = '{not json' WHERE key = 'pending_file_removals'",
            [],
        )
        .expect("corrupt");
        assert!(
            ContentSyncRepo::get_pending_file_removals(&conn).is_err(),
            "corrupt queue must error, never silently reset"
        );
        let raw: String = conn
            .query_row(
                "SELECT value FROM sync_state WHERE key = 'pending_file_removals'",
                [],
                |r| r.get(0),
            )
            .expect("stored value untouched");
        assert_eq!(raw, "{not json", "corrupt value preserved byte-for-byte");
    }

    // Regression (2026-09-02 bug review): a legacy space-format
    // `updated_at` sorts BEFORE a same-day T-format cursor as a raw string
    // (' ' < 'T'), so a string `>` filter would permanently skip the row
    // even when it is chronologically NEWER than the cursor. The parsed
    // (julianday) comparison must include it.
    #[test]
    fn changed_since_compares_mixed_format_stamps_parsed() {
        let db = Database::open_in_memory().expect("db");
        let conn = db.conn().expect("conn");

        conn.execute(
            "INSERT INTO recordings (id, filename, audio_path, created_at, updated_at)
             VALUES ('00000000-0000-0000-0000-0000000000aa', 'legacy.wav', '',
                     '2026-07-01 09:00:00', '2026-07-01 23:00:00')",
            [],
        )
        .expect("insert legacy space-format row (23:00)");

        // T-format cursor EARLIER the same day (10:00). String compare:
        // '2026-07-01 23:00:00' < '2026-07-01T10:00:00+00:00' → wrongly
        // skipped. Parsed compare: 23:00 > 10:00 → included.
        let (ids, _) =
            ContentSyncRepo::changed_since(&conn, Some("2026-07-01T10:00:00+00:00"), 100)
                .expect("query");
        assert!(
            ids.contains(&"00000000-0000-0000-0000-0000000000aa".to_string()),
            "chronologically-newer space-format row must not be skipped; got {ids:?}"
        );

        // And a later T-format cursor correctly excludes it.
        let (ids, _) =
            ContentSyncRepo::changed_since(&conn, Some("2026-07-02T00:00:00+00:00"), 100)
                .expect("query");
        assert!(!ids.contains(&"00000000-0000-0000-0000-0000000000aa".to_string()));
    }

    #[test]
    fn changed_since_returns_all_when_no_cursor() {
        let db = Database::open_in_memory().expect("db");
        let conn = db.conn().expect("conn");

        // Seed two recordings with distinct updated_at timestamps.
        for i in 0..2 {
            conn.execute(
                "INSERT INTO recordings (id, filename, audio_path, created_at, updated_at)
                 VALUES (?1, ?2, '', ?3, ?3)",
                params![
                    format!("00000000-0000-0000-0000-00000000000{i}"),
                    format!("f{i}.wav"),
                    format!("2026-07-0{i}T10:00:00Z"),
                ],
            )
            .expect("insert");
        }

        let (ids, has_more) = ContentSyncRepo::changed_since(&conn, None, 100).expect("query");
        assert_eq!(ids.len(), 2);
        assert!(!has_more);

        let (ids, has_more) = ContentSyncRepo::changed_since(&conn, None, 1).expect("query");
        assert_eq!(ids.len(), 1);
        assert!(has_more, "fetching fewer than total should report has_more");
    }

    #[test]
    fn changed_since_filters_by_cursor() {
        let db = Database::open_in_memory().expect("db");
        let conn = db.conn().expect("conn");

        conn.execute(
            "INSERT INTO recordings (id, filename, audio_path, created_at, updated_at)
             VALUES ('old', 'old.wav', '', '2026-06-30T00:00:00Z', '2026-06-30T00:00:00Z')",
            [],
        )
        .expect("insert older");
        conn.execute(
            "INSERT INTO recordings (id, filename, audio_path, created_at, updated_at)
             VALUES ('a', 'a.wav', '', '2026-07-01T00:00:00Z', '2026-07-01T00:00:00Z')",
            [],
        )
        .expect("insert at-cursor");
        conn.execute(
            "INSERT INTO recordings (id, filename, audio_path, created_at, updated_at)
             VALUES ('b', 'b.wav', '', '2026-07-02T00:00:00Z', '2026-07-02T00:00:00Z')",
            [],
        )
        .expect("insert newer");

        // Legacy plain-timestamp cursor (no `|id` component): the row AT the
        // cursor timestamp is re-delivered (idempotent merges make
        // re-delivery safe), the strictly-older row is not.
        let (ids, has_more) =
            ContentSyncRepo::changed_since(&conn, Some("2026-07-01T00:00:00Z"), 100)
                .expect("query");
        assert!(
            ids.contains(&"a".to_string()),
            "same-timestamp row re-delivered under a legacy cursor"
        );
        assert!(ids.contains(&"b".to_string()), "newer row selected");
        assert!(!ids.contains(&"old".to_string()), "older row excluded");
        assert!(!has_more);

        // Composite cursor at the same position with an id that sorts past
        // every row at that timestamp: the at-cursor row is now excluded,
        // only the strictly-newer row travels.
        let (ids, _) = ContentSyncRepo::changed_since(&conn, Some("2026-07-01T00:00:00Z|zzz"), 100)
            .expect("query");
        assert!(!ids.contains(&"a".to_string()));
        assert_eq!(ids, vec!["b".to_string()]);
    }

    /// The core keyset pin (2026-10-08 review, fix 1): rows sharing one
    /// EXACT `updated_at` (the `soft_delete_all` shape) page by id across
    /// repeated batches instead of stranding the overflow past the batch
    /// limit.
    #[test]
    fn changed_since_pages_same_timestamp_rows_by_id() {
        let db = Database::open_in_memory().expect("db");
        let conn = db.conn().expect("conn");
        let shared_ts = "2026-01-01T00:00:00+00:00";
        for i in 0..5 {
            conn.execute(
                "INSERT INTO recordings (id, filename, audio_path, created_at, updated_at)
                 VALUES (?1, ?2, '', ?3, ?3)",
                params![
                    format!("00000000-0000-0000-0000-00000000000{i}"),
                    format!("bulk{i}.wav"),
                    shared_ts
                ],
            )
            .expect("insert");
        }

        // First page: all five, ordered by id.
        let (ids, has_more) =
            ContentSyncRepo::changed_since(&conn, Some("2025-12-31T00:00:00+00:00"), 3)
                .expect("page 1");
        assert_eq!(ids.len(), 3);
        assert!(has_more);
        assert_eq!(
            ids,
            vec![
                "00000000-0000-0000-0000-000000000000".to_string(),
                "00000000-0000-0000-0000-000000000001".to_string(),
                "00000000-0000-0000-0000-000000000002".to_string(),
            ]
        );

        // Composite cursor resumes INSIDE the shared timestamp: only the ids
        // after the last delivered one travel.
        let cursor = format!("{shared_ts}|00000000-0000-0000-0000-000000000002");
        let (ids, has_more) =
            ContentSyncRepo::changed_since(&conn, Some(&cursor), 3).expect("page 2");
        assert_eq!(
            ids,
            vec![
                "00000000-0000-0000-0000-000000000003".to_string(),
                "00000000-0000-0000-0000-000000000004".to_string(),
            ],
            "same-timestamp rows past the cursor id must still travel"
        );
        assert!(!has_more);
    }

    /// The tie arm must match the ORDER BY's `(updated_at, id)` tuple, not
    /// the id alone: inside one julianday-equal (same-millisecond) bucket,
    /// a row whose timestamp string sorts after the cursor's must be
    /// selected even when its id sorts before the cursor id — an id-only
    /// tiebreak would strand it forever (two writes landing in the same
    /// millisecond with unlucky UUID ordering is exactly this shape).
    #[test]
    fn changed_since_tiebreak_follows_the_tuple_order_not_id_alone() {
        let db = Database::open_in_memory().expect("db");
        let conn = db.conn().expect("conn");
        conn.execute(
            "INSERT INTO recordings (id, filename, audio_path, created_at, updated_at)
             VALUES ('ff000000-0000-0000-0000-000000000000', 'hi-id.wav', '',
                     '2026-01-01T00:00:00.000100+00:00', '2026-01-01T00:00:00.000100+00:00')",
            [],
        )
        .expect("insert high-id row (.000100)");
        conn.execute(
            "INSERT INTO recordings (id, filename, audio_path, created_at, updated_at)
             VALUES ('00000000-0000-0000-0000-0000000000ff', 'lo-id.wav', '',
                     '2026-01-01T00:00:00.000200+00:00', '2026-01-01T00:00:00.000200+00:00')",
            [],
        )
        .expect("insert low-id row (.000200, same millisecond)");

        // Cursor as if the high-id row closed the previous batch.
        let cursor = "2026-01-01T00:00:00.000100+00:00|ff000000-0000-0000-0000-000000000000";
        let (ids, _) = ContentSyncRepo::changed_since(&conn, Some(cursor), 100).expect("query");
        assert_eq!(
            ids,
            vec!["00000000-0000-0000-0000-0000000000ff".to_string()],
            "same-ms row with a later timestamp string must travel despite its lower id"
        );
    }

    /// Distinct timestamps still paginate through the julianday arm with the
    /// composite cursor format in play.
    #[test]
    fn changed_since_composite_cursor_paginates_distinct_timestamps() {
        let db = Database::open_in_memory().expect("db");
        let conn = db.conn().expect("conn");
        for (id, ts) in [
            (
                "00000000-0000-0000-0000-0000000000aa",
                "2026-02-01T00:00:00+00:00",
            ),
            (
                "00000000-0000-0000-0000-0000000000bb",
                "2026-02-02T00:00:00+00:00",
            ),
            (
                "00000000-0000-0000-0000-0000000000cc",
                "2026-02-03T00:00:00+00:00",
            ),
        ] {
            conn.execute(
                "INSERT INTO recordings (id, filename, audio_path, created_at, updated_at)
                 VALUES (?1, ?2, '', ?3, ?3)",
                params![id, format!("{id}.wav"), ts],
            )
            .expect("insert");
        }

        let (ids, has_more) =
            ContentSyncRepo::changed_since(&conn, Some("2026-01-31T00:00:00+00:00"), 2)
                .expect("page 1");
        assert_eq!(ids.len(), 2);
        assert!(has_more);
        assert_eq!(ids[1], "00000000-0000-0000-0000-0000000000bb");

        // Cursor closed on the second row: strictly-newer timestamps ride the
        // julianday `>` arm regardless of the id component.
        let cursor = "2026-02-02T00:00:00+00:00|00000000-0000-0000-0000-0000000000bb";
        let (ids, has_more) =
            ContentSyncRepo::changed_since(&conn, Some(cursor), 2).expect("page 2");
        assert_eq!(
            ids,
            vec!["00000000-0000-0000-0000-0000000000cc".to_string()]
        );
        assert!(!has_more);
    }

    #[test]
    fn audio_fetch_skips_round_trip_and_tolerate_bad_state() {
        let db = Database::open_in_memory().expect("db");
        let conn = db.conn().expect("conn");

        // Fresh DB (no row at all) → empty.
        assert!(
            ContentSyncRepo::get_audio_fetch_skips(&conn)
                .expect("get")
                .is_empty()
        );

        // Round-trip preserves the oldest-first order the cap depends on.
        let skips = vec![
            ("00000000-0000-0000-0000-0000000000aa".to_string(), 1u64),
            ("00000000-0000-0000-0000-0000000000bb".to_string(), 3u64),
        ];
        ContentSyncRepo::set_audio_fetch_skips(&conn, &skips).expect("set");
        assert_eq!(
            ContentSyncRepo::get_audio_fetch_skips(&conn).expect("get"),
            skips
        );

        // A NULL row reads empty, not error (the queue-key precedent).
        conn.execute(
            "INSERT OR REPLACE INTO sync_state (key, value) VALUES ('audio_fetch_skips', NULL)",
            [],
        )
        .expect("seed null");
        assert!(
            ContentSyncRepo::get_audio_fetch_skips(&conn)
                .expect("null reads empty")
                .is_empty()
        );

        // Corrupt JSON resets to empty rather than blocking the fetch loop.
        conn.execute(
            "UPDATE sync_state SET value = '{not json' WHERE key = 'audio_fetch_skips'",
            [],
        )
        .expect("corrupt");
        assert!(
            ContentSyncRepo::get_audio_fetch_skips(&conn)
                .expect("corrupt reads empty")
                .is_empty()
        );
    }

    /// Tombstone backstop (trash-restore D1): the periodic push selects by
    /// `updated_at` with NO `deleted_at` filter — that is what makes a
    /// failed fire-and-forget push acceptable. `soft_delete` and `restore`
    /// both bump `updated_at`, so a tombstone AND a later revive re-travel
    /// past a cursor stamped before them. NEVER add a `deleted_at IS NULL`
    /// filter to this selection: it would silently break deletion
    /// propagation in the privacy-critical direction.
    #[test]
    fn changed_since_re_travels_tombstones_and_revives() {
        use crate::recordings::RecordingsRepo;
        use medical_core::types::recording::Recording;

        // `changed_since` compares strictly (`>`), and on a fast runner the
        // next repo write can land in the SAME microsecond as the stamp the
        // test just read — the flake that took down CI's test + coverage
        // jobs on 2026-10-06. Production avoids it by advancing the cursor
        // to the batch boundary's composite `<ts>|<id>` position
        // (`advance_cursor`); this test pins re-travel semantics
        // (`contains`), not cursor exactness, so a cursor sitting a full
        // second behind the stamp is deterministic while still proving the
        // tombstone/revive bumps re-travel past an advanced cursor.
        fn one_second_behind(stamp: &str) -> String {
            let dt = chrono::DateTime::parse_from_rfc3339(stamp).expect("parse stamp");
            (dt.with_timezone(&chrono::Utc) - chrono::TimeDelta::seconds(1)).to_rfc3339()
        }

        let db = Database::open_in_memory().expect("db");
        let conn = db.conn().expect("conn");
        let rec = Recording::new(
            "backstop.wav",
            std::path::PathBuf::from("/audio/backstop.wav"),
        );
        RecordingsRepo::insert(&conn, &rec).expect("insert");
        // Advance the push cursor past the insert's updated_at.
        let inserted_at: String = conn
            .query_row(
                "SELECT updated_at FROM recordings WHERE id = ?1",
                [&rec.id.to_string()],
                |row| row.get(0),
            )
            .expect("read stamp");
        let insert_cursor = one_second_behind(&inserted_at);
        ContentSyncRepo::set_push_cursor(&conn, &insert_cursor).expect("cursor");

        // Soft-delete → the tombstone must be selected again.
        RecordingsRepo::soft_delete(&conn, &rec.id).expect("soft delete");
        let (ids, _) =
            ContentSyncRepo::changed_since(&conn, Some(&insert_cursor), 100).expect("query");
        assert!(
            ids.contains(&rec.id.to_string()),
            "tombstone must re-travel via the periodic push"
        );

        // Advance past the tombstone, restore → the revive must re-travel.
        let trashed_at: String = conn
            .query_row(
                "SELECT updated_at FROM recordings WHERE id = ?1",
                [&rec.id.to_string()],
                |row| row.get(0),
            )
            .expect("read stamp");
        let tombstone_cursor = one_second_behind(&trashed_at);
        ContentSyncRepo::set_push_cursor(&conn, &tombstone_cursor).expect("cursor");
        RecordingsRepo::restore(&conn, &rec.id).expect("restore");
        let (ids, _) =
            ContentSyncRepo::changed_since(&conn, Some(&tombstone_cursor), 100).expect("query");
        assert!(
            ids.contains(&rec.id.to_string()),
            "revive must re-travel via the periodic push"
        );
    }

    #[test]
    fn revisions_for_batch_handles_empty_input() {
        let db = Database::open_in_memory().expect("db");
        let conn = db.conn().expect("conn");
        let map = ContentSyncRepo::revisions_for_batch(&conn, &[]).expect("batch");
        assert!(map.is_empty());
    }
}

#[cfg(test)]
mod lww_ts_tests {
    use super::cmp_lww_timestamps;
    use std::cmp::Ordering;

    #[test]
    fn rfc3339_offsets_compare_chronologically() {
        // String comparison would order these wrongly (Z vs +00:00).
        assert_eq!(
            cmp_lww_timestamps("2026-01-02T03:04:05Z", "2026-01-02T03:04:05+00:00"),
            Ordering::Equal
        );
        assert_eq!(
            cmp_lww_timestamps("2026-01-02T03:04:05.500Z", "2026-01-02T03:04:05Z"),
            Ordering::Greater
        );
    }

    #[test]
    fn legacy_space_format_compares_chronologically() {
        // ' ' (0x20) < 'T' (0x54): string comparison puts the LATER
        // space-format timestamp before the earlier RFC one on the same day.
        assert_eq!(
            cmp_lww_timestamps("2026-01-02 05:00:00", "2026-01-02T03:04:05Z"),
            Ordering::Greater
        );
        assert_eq!(
            cmp_lww_timestamps("2026-01-02 01:00:00", "2026-01-02T03:04:05Z"),
            Ordering::Less
        );
    }

    #[test]
    fn unparseable_sorts_oldest() {
        assert_eq!(
            cmp_lww_timestamps("garbage", "2026-01-02T03:04:05Z"),
            Ordering::Less
        );
        assert_eq!(
            cmp_lww_timestamps("2026-01-02T03:04:05Z", "garbage"),
            Ordering::Greater
        );
        assert_eq!(cmp_lww_timestamps("", ""), Ordering::Equal);
    }
}

/// Tests for the FTS-disciplined sync tombstone/restore helpers.
///
/// **HIPAA note:** assertions touch only ids, counts, and timestamps;
/// fixture filenames are synthetic.
#[cfg(test)]
mod sync_tombstone_tests {

    /// Typed-queue test helper (Stage10 C2): unbound intent for a path.
    fn q_intent(path: &str) -> crate::cleanup_intent::CleanupIntent {
        crate::cleanup_intent::CleanupIntent {
            intent_id: crate::cleanup_intent::CleanupIntent::mint_intent_id(),
            recording_id: None,
            path: path.to_string(),
            generation: None,
            target: crate::cleanup_intent::CleanupTarget::Unbound,
            authorized_evidence: None,
        }
    }

    use super::*;
    use crate::Database;
    use crate::recordings::RecordingsRepo;
    use medical_core::types::recording::Recording;

    fn seed(conn: &Connection, filename: &str) -> Recording {
        let rec = Recording::new(
            filename,
            std::path::PathBuf::from(format!("/audio/{filename}")),
        );
        RecordingsRepo::insert(conn, &rec).expect("seed");
        rec
    }

    fn deleted_at_raw(conn: &Connection, id: &str) -> Option<String> {
        conn.query_row(
            "SELECT deleted_at FROM recordings WHERE id = ?1",
            [id],
            |r| r.get(0),
        )
        .expect("query deleted_at")
    }

    fn updated_at_raw(conn: &Connection, id: &str) -> Option<String> {
        conn.query_row(
            "SELECT updated_at FROM recordings WHERE id = ?1",
            [id],
            |r| r.get(0),
        )
        .expect("query updated_at")
    }

    /// `recordings_fts` is an external-content FTS5 table
    /// (`content='recordings'`): plain SELECTs read column values from the
    /// content table, so `WHERE id = ?` always "finds" the row and never
    /// observes de-indexing. Index membership must be probed with a MATCH
    /// on a token unique to the fixture — its filename stem.
    /// MATCH-count by a filename stem unique to the fixture — duplicate
    /// index entries for one rowid surface as COUNT > 1 (the double-index
    /// symptom; `id` is UNINDEXED so it cannot serve as the probe key).
    fn fts_match_count_by_stem(conn: &Connection, filename_stem: &str) -> i64 {
        conn.query_row(
            "SELECT COUNT(*) FROM recordings_fts WHERE recordings_fts MATCH ?1",
            [format!("filename:{filename_stem}")],
            |r| r.get(0),
        )
        .unwrap()
    }

    fn fts_row_present(conn: &Connection, filename_stem: &str) -> bool {
        conn.query_row(
            "SELECT COUNT(*) FROM recordings_fts WHERE recordings_fts MATCH ?1",
            [format!("filename:{filename_stem}")],
            |r| r.get::<_, i64>(0),
        )
        .unwrap()
            > 0
    }

    /// Assert the external-content FTS index is internally consistent.
    /// A 'delete' issued against absent/mismatched index state corrupts the
    /// index; this fails loudly instead of letting it surface later as
    /// SQLITE_CORRUPT on an unrelated query.
    fn assert_fts_healthy(conn: &Connection) {
        conn.execute(
            "INSERT INTO recordings_fts(recordings_fts) VALUES('integrity-check')",
            [],
        )
        .expect("FTS integrity-check must pass");
    }

    #[test]
    fn incoming_tombstone_starts_local_undo_window() {
        let db = Database::open_in_memory().unwrap();
        let conn = db.conn().unwrap();
        for peer_time in [
            (chrono::Utc::now() - chrono::TimeDelta::days(60)).to_rfc3339(),
            (chrono::Utc::now() + chrono::TimeDelta::days(60)).to_rfc3339(),
            "invalid".to_string(),
        ] {
            let rec = seed(&conn, "localwindow.wav");
            let before = chrono::Utc::now();
            ContentSyncRepo::sync_tombstone(&conn, &rec.id.to_string(), &peer_time).unwrap();
            assert_eq!(
                deleted_at_raw(&conn, &rec.id.to_string()).as_deref(),
                Some(peer_time.as_str())
            );
            let local: String = conn
                .query_row(
                    "SELECT local_deleted_at FROM recordings WHERE id = ?1",
                    [rec.id.to_string()],
                    |r| r.get(0),
                )
                .unwrap();
            let stored = parse_lww_timestamp(&local).unwrap();
            assert!(stored >= before && stored <= chrono::Utc::now());
            assert!(
                RecordingsRepo::list_soft_deleted_older_than(&conn, 7, chrono::Utc::now(),)
                    .unwrap()
                    .is_empty()
            );
        }
    }

    #[test]
    fn sync_tombstone_hides_row_and_deindexes_fts() {
        let db = Database::open_in_memory().unwrap();
        let conn = db.conn().unwrap();
        let rec = seed(&conn, "tqz.wav");
        assert!(fts_row_present(&conn, "tqz"));
        ContentSyncRepo::sync_tombstone(&conn, &rec.id.to_string(), "2026-06-01T00:00:00Z")
            .unwrap();
        assert_eq!(
            deleted_at_raw(&conn, &rec.id.to_string()).as_deref(),
            Some("2026-06-01T00:00:00Z")
        );
        assert!(
            !fts_row_present(&conn, "tqz"),
            "tombstoned row must leave the FTS index"
        );
        assert_fts_healthy(&conn);
    }

    /// `set_encryption_done` on a trashed row must leave it DE-indexed, and
    /// `sync_restore` must produce exactly one FTS entry (both after
    /// `set_encryption_done` AND on a legacy pre-indexed trashed row).
    #[test]
    fn sync_restore_after_set_encryption_done_does_not_double_index() {
        let db = Database::open_in_memory().unwrap();
        let conn = db.conn().unwrap();
        let rec = seed(&conn, "dbidx.wav");
        RecordingsRepo::soft_delete(&conn, &rec.id).unwrap();
        assert!(!fts_row_present(&conn, "dbidx"));
        // Encryption finishes after the row was trashed — row stays de-indexed.
        RecordingsRepo::set_encryption_done(&conn, &rec.id).unwrap();
        assert!(
            !fts_row_present(&conn, "dbidx"),
            "set_encryption_done must leave trashed rows de-indexed"
        );
        assert_eq!(fts_match_count_by_stem(&conn, "dbidx"), 0);
        // Restore produces exactly ONE entry.
        ContentSyncRepo::sync_restore(&conn, &rec.id.to_string(), "2026-06-02T00:00:00Z").unwrap();
        assert_eq!(fts_match_count_by_stem(&conn, "dbidx"), 1);
        assert!(fts_row_present(&conn, "dbidx"), "row searchable once");
        assert_fts_healthy(&conn);

        // Legacy compatibility: if a trashed row was ALREADY indexed (from an
        // older app version), sync_restore's membership probe still avoids
        // double-indexing.
        RecordingsRepo::soft_delete(&conn, &rec.id).unwrap();
        conn.execute(
            "INSERT INTO recordings_fts(rowid, id, filename, transcript, soap_note, referral, letter, patient_name)
             SELECT rowid, id, filename, transcript, soap_note, referral, letter, patient_name
             FROM recordings WHERE id = ?1",
            [rec.id.to_string()],
        )
        .unwrap();
        assert!(fts_row_present(&conn, "dbidx"));
        ContentSyncRepo::sync_restore(&conn, &rec.id.to_string(), "2026-06-03T00:00:00Z").unwrap();
        assert_eq!(
            fts_match_count_by_stem(&conn, "dbidx"),
            1,
            "restore must not double-index an already-indexed tombstoned row"
        );
        assert_fts_healthy(&conn);
    }

    #[test]
    fn sync_restore_revives_row_and_reindexes_fts() {
        let db = Database::open_in_memory().unwrap();
        let conn = db.conn().unwrap();
        let rec = seed(&conn, "revx.wav");
        assert!(fts_row_present(&conn, "revx"));
        RecordingsRepo::soft_delete(&conn, &rec.id).unwrap();
        assert!(!fts_row_present(&conn, "revx"));
        ContentSyncRepo::sync_restore(&conn, &rec.id.to_string(), "2026-06-02T00:00:00Z").unwrap();
        assert_eq!(deleted_at_raw(&conn, &rec.id.to_string()), None);
        assert_eq!(
            updated_at_raw(&conn, &rec.id.to_string()).as_deref(),
            Some("2026-06-02T00:00:00Z"),
            "sync_restore must stamp updated_at with the caller-supplied value"
        );
        assert!(
            fts_row_present(&conn, "revx"),
            "restored row must be searchable again"
        );
        assert_fts_healthy(&conn);
    }

    #[test]
    fn sync_tombstone_on_missing_or_deleted_row_is_noop() {
        let db = Database::open_in_memory().unwrap();
        let conn = db.conn().unwrap();
        ContentSyncRepo::sync_tombstone(
            &conn,
            "00000000-0000-0000-0000-000000000000",
            "2026-06-01T00:00:00Z",
        )
        .unwrap();
        let rec = seed(&conn, "noopn.wav");
        RecordingsRepo::soft_delete(&conn, &rec.id).unwrap();
        // second tombstone with a different timestamp is a no-op (row already
        // deleted). Critically it must not re-fire the FTS 'delete' against
        // already-de-indexed state (index corruption).
        ContentSyncRepo::sync_tombstone(&conn, &rec.id.to_string(), "2027-01-01T00:00:00Z")
            .unwrap();
        assert_ne!(
            deleted_at_raw(&conn, &rec.id.to_string()).as_deref(),
            Some("2027-01-01T00:00:00Z")
        );
        assert!(
            !fts_row_present(&conn, "noopn"),
            "double tombstone must not resurrect the row"
        );
        assert_fts_healthy(&conn);
        // exercise the index further: restore + search round-trip
        ContentSyncRepo::sync_restore(&conn, &rec.id.to_string(), "2027-02-02T00:00:00Z").unwrap();
        assert!(
            fts_row_present(&conn, "noopn"),
            "restore after double tombstone must re-index"
        );
        assert_eq!(
            updated_at_raw(&conn, &rec.id.to_string()).as_deref(),
            Some("2027-02-02T00:00:00Z")
        );
        assert_fts_healthy(&conn);
    }

    #[test]
    fn sync_restore_on_missing_or_live_row_is_noop() {
        let db = Database::open_in_memory().unwrap();
        let conn = db.conn().unwrap();
        ContentSyncRepo::sync_restore(
            &conn,
            "00000000-0000-0000-0000-000000000000",
            "2026-06-02T00:00:00Z",
        )
        .unwrap();
        let rec = seed(&conn, "livel.wav");
        let before = deleted_at_raw(&conn, &rec.id.to_string());
        let before_updated = updated_at_raw(&conn, &rec.id.to_string());
        ContentSyncRepo::sync_restore(&conn, &rec.id.to_string(), "2026-06-02T00:00:00Z").unwrap();
        assert_eq!(deleted_at_raw(&conn, &rec.id.to_string()), before);
        assert_eq!(
            updated_at_raw(&conn, &rec.id.to_string()),
            before_updated,
            "no-op restore must not bump updated_at (would cause spurious delta re-sync)"
        );
        assert!(
            fts_row_present(&conn, "livel"),
            "live row keeps its FTS entry"
        );
        assert_fts_healthy(&conn);
    }

    /// Purge-notification LWW (2026-10-08 review): a live row OLDER than the
    /// purge timestamp tombstones (this machine missed the practice-wide
    /// deletion and converges); a live row NEWER than the purge is a restore
    /// that happened after the server purged — it must stay live instead of
    /// being silently re-deleted (a blind tombstone also resets the trash
    /// clock). Unknown and already-tombstoned ids remain no-ops.
    #[test]
    fn apply_purged_refs_tombstones_old_live_rows_but_honours_newer_restores() {
        let db = Database::open_in_memory().unwrap();
        let conn = db.conn().unwrap();
        let older = seed(&conn, "purold.wav");
        let restored = seed(&conn, "purliv.wav");

        let purged = vec![
            // Unknown id — no-op.
            PurgedRef {
                id: "00000000-0000-0000-0000-0000000000ee".to_string(),
                purged_at: "2026-06-01T00:00:00Z".to_string(),
            },
            // Live row stamped at insert (~now) OLDER than a future purge.
            PurgedRef {
                id: older.id.to_string(),
                purged_at: "2999-01-01T00:00:00Z".to_string(),
            },
            // Live row NEWER than a past purge — the restore race.
            PurgedRef {
                id: restored.id.to_string(),
                purged_at: "2020-01-01T00:00:00Z".to_string(),
            },
        ];
        let before = chrono::Utc::now();
        ContentSyncRepo::apply_purged_refs(&conn, &purged).unwrap();

        let local_deleted = deleted_at_raw(&conn, &older.id.to_string()).unwrap();
        assert_eq!(local_deleted, "2999-01-01T00:00:00Z");
        let local: String = conn
            .query_row(
                "SELECT local_deleted_at FROM recordings WHERE id = ?1",
                [older.id.to_string()],
                |r| r.get(0),
            )
            .unwrap();
        let parsed = parse_lww_timestamp(&local).unwrap();
        assert!(
            parsed >= before && parsed <= chrono::Utc::now(),
            "accepted purge notification starts the local undo window"
        );
        assert!(
            !fts_row_present(&conn, "purold"),
            "tombstoned purge copy must leave the FTS index"
        );
        assert_eq!(
            deleted_at_raw(&conn, &restored.id.to_string()),
            None,
            "live row newer than the purge (a restore) must stay live"
        );
        assert!(
            fts_row_present(&conn, "purliv"),
            "the restored row must remain searchable"
        );
        assert_fts_healthy(&conn);

        // Re-applying is idempotent: the tombstoned row keeps its own
        // deleted_at, the restored row stays live.
        ContentSyncRepo::apply_purged_refs(&conn, &purged).unwrap();
        assert_eq!(
            deleted_at_raw(&conn, &older.id.to_string()).as_deref(),
            Some(local_deleted.as_str())
        );
        assert_eq!(deleted_at_raw(&conn, &restored.id.to_string()), None);
    }

    // ── Recovery closeout (Codie round-3): R-B commit-failure rollback ──

    /// R-B: a COMMIT failure (here: a reader holding SHARED on a DELETE-
    /// journal file DB with a tiny busy timeout — the deterministic
    /// reproducer from the review probe) must return Err AND leave the
    /// connection OUT of any transaction (autocommit restored, no ghost
    /// mutation visible), so a later exclusive RMW on the same pooled
    /// connection succeeds. Diagnostic only — does not change app journal
    /// settings.
    #[test]
    fn update_pending_file_removals_commit_failure_rolls_back_connection() {
        use rusqlite::Connection;
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("r-b.db");
        {
            let db = Database::open(&path, None).expect("migrated file db");
            let conn = db.conn().expect("conn");
            ContentSyncRepo::set_pending_file_removals(&conn, &[q_intent("/seed/entry.enc")])
                .expect("seed queue");
        }
        let a = Connection::open(&path).expect("conn a");
        let b = Connection::open(&path).expect("conn b");
        a.execute_batch("PRAGMA journal_mode=DELETE; PRAGMA busy_timeout=30;")
            .expect("diagnostic pragmas");
        // Reader holds SHARED in an explicit read transaction.
        b.execute_batch("BEGIN;").expect("reader begin");
        let _ = b.query_row("SELECT COUNT(*) FROM sync_state", [], |r| {
            r.get::<_, i64>(0)
        });

        let result = ContentSyncRepo::update_pending_file_removals(&a, |q| {
            q.push(q_intent("/innocuous/probe.enc"));
            Ok(())
        });
        assert!(
            result.is_err(),
            "COMMIT must fail while the reader holds the lock"
        );
        assert!(
            a.is_autocommit(),
            "the connection must be OUT of the transaction after the error (no poisoning)"
        );
        // No ghost mutation visible on the same connection.
        let queue_now = ContentSyncRepo::get_pending_file_removals(&a).expect("read back");
        assert_eq!(
            queue_now
                .iter()
                .map(|i| i.path.as_str())
                .collect::<Vec<_>>(),
            vec!["/seed/entry.enc"],
            "uncommitted queue write must not be visible or durable"
        );
        // Release the reader: a second exclusive RMW on the SAME
        // connection must now succeed (pool not poisoned).
        b.execute_batch("ROLLBACK;").expect("release reader");
        ContentSyncRepo::update_pending_file_removals(&a, |q| {
            q.push(q_intent("/after/recovery.enc"));
            Ok(())
        })
        .expect("second RMW succeeds after rollback-on-commit-failure");
        let final_queue = ContentSyncRepo::get_pending_file_removals(&a).expect("final read");
        assert!(final_queue.iter().any(|i| i.path == "/after/recovery.enc"));
        assert!(final_queue.iter().any(|i| i.path == "/seed/entry.enc"));
    }

    /// R-B (panic leg): a PANICKING closure between BEGIN and COMMIT is
    /// covered by the RAII guard — the connection is returned to autocommit
    /// with the stored queue untouched.
    #[test]
    fn update_pending_file_removals_closure_panic_rolls_back_connection() {
        let db = Database::open_in_memory().expect("db");
        let conn = db.conn().expect("conn");
        ContentSyncRepo::set_pending_file_removals(&conn, &[q_intent("/seed/entry.enc")])
            .expect("seed queue");

        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            ContentSyncRepo::update_pending_file_removals(&conn, |_q| {
                panic!("synthetic closure panic");
            })
        }))
        .is_err();
        assert!(panicked, "fixture: the closure panicked");

        assert!(
            conn.is_autocommit(),
            "RAII guard must roll the transaction back on panic"
        );
        let queue = ContentSyncRepo::get_pending_file_removals(&conn).expect("queue");
        assert_eq!(
            queue.iter().map(|i| i.path.as_str()).collect::<Vec<_>>(),
            vec!["/seed/entry.enc"],
            "stored queue unchanged by the panicked RMW"
        );
        // The connection is fully usable afterwards.
        ContentSyncRepo::update_pending_file_removals(&conn, |q| {
            q.push(q_intent("/after/panic.enc"));
            Ok(())
        })
        .expect("connection usable after panic rollback");
    }

    /// Recovery closeout PHI probe: a root wrong-type JSON STRING where a
    /// sequence is expected. If serde's Display echoes the string token
    /// (e.g. `invalid type: string "PRIVATE_QUEUE_MARKER"`), the error
    /// carries data-derived text; the strict parse must then be PHI-free.
    /// Refute-or-fix: if the real output does not echo, this test PINS
    /// that fact.
    #[test]
    fn strict_queue_error_does_not_echo_root_string_value() {
        let db = Database::open_in_memory().expect("db");
        let conn = db.conn().expect("conn");
        conn.execute(
            "INSERT OR REPLACE INTO sync_state (key, value)
             VALUES ('pending_file_removals', ?1)",
            [serde_json::to_string("PRIVATE_QUEUE_MARKER").expect("json string")],
        )
        .expect("seed root-type-string value");

        let err = ContentSyncRepo::get_pending_file_removals(&conn)
            .expect_err("root string is not a sequence");
        let msg = format!("{err}");
        assert!(
            !msg.contains("PRIVATE_QUEUE_MARKER"),
            "strict parse error must not echo the stored value: {msg}"
        );
        // Fail-closed + byte-preserved remain.
        let raw: String = conn
            .query_row(
                "SELECT value FROM sync_state WHERE key = 'pending_file_removals'",
                [],
                |r| r.get(0),
            )
            .expect("stored value present");
        assert_eq!(
            raw, "\"PRIVATE_QUEUE_MARKER\"",
            "stored bytes preserved exactly"
        );
    }
    // ── Stage02 B1a: typed audio declaration on the wire ──────────────

    fn declared_rec(id: &str, audio: Option<AudioDeclarationV1>) -> SyncRecording {
        SyncRecording {
            id: id.to_string(),
            filename: "x.wav".into(),
            created_at: "2026-11-05T00:00:00Z".into(),
            updated_at: "2026-11-05T00:00:00Z".into(),
            deleted_at: None,
            patient_name: None,
            duration_seconds: None,
            file_size_bytes: None,
            stt_provider: None,
            ai_provider: None,
            fields: HashMap::new(),
            audio,
        }
    }

    #[test]
    fn audio_declaration_omitted_for_legacy_peers_roundtrips_as_none() {
        let json = serde_json::to_value(declared_rec("id-1", None)).unwrap();
        assert!(
            json.get("audio").is_none(),
            "the declaration is not serialized when absent (legacy wire unchanged)"
        );
        let back: SyncRecording = serde_json::from_value(json).unwrap();
        assert!(
            back.audio.is_none(),
            "omission deserializes as None = UNKNOWN"
        );
    }

    #[test]
    fn audio_declaration_v1_roundtrips() {
        let rec = declared_rec(
            "id-2",
            Some(AudioDeclarationV1 {
                version: 1,
                obligation: AudioObligationWire::Required,
                producer_finalized: true,
            }),
        );
        let json = serde_json::to_value(&rec).unwrap();
        assert_eq!(json["audio"]["version"], 1);
        assert_eq!(json["audio"]["obligation"], "required");
        assert_eq!(json["audio"]["producer_finalized"], true);
        let back: SyncRecording = serde_json::from_value(json).unwrap();
        assert_eq!(back.audio, rec.audio);
    }

    #[test]
    fn malformed_audio_declaration_fails_deserialization_loudly() {
        let json = serde_json::json!({
            "id": "id-3",
            "filename": "x.wav",
            "created_at": "2026-11-05T00:00:00Z",
            "updated_at": "2026-11-05T00:00:00Z",
            "fields": {},
            "audio": {"version": 1, "obligation": "garbage", "producer_finalized": false}
        });
        let result: Result<SyncRecording, _> = serde_json::from_value(json);
        assert!(
            result.is_err(),
            "a malformed obligation must fail the envelope parse, never degrade to NONE"
        );
    }

    #[test]
    fn merge_with_required_declaration_sets_remote_deferred_not_none() {
        let db = Database::open_in_memory().expect("db");
        let conn = db.conn().expect("conn");
        let rec = declared_rec(
            "11111111-1111-1111-1111-111111111111",
            Some(AudioDeclarationV1 {
                version: 1,
                obligation: AudioObligationWire::Required,
                producer_finalized: true,
            }),
        );
        ContentSyncRepo::merge_incoming(&conn, &[rec]).expect("merge");
        let id = uuid::Uuid::parse_str("11111111-1111-1111-1111-111111111111").unwrap();
        let state = crate::audio_artifacts::AudioArtifactsRepo::state(&conn, &id)
            .expect("state read")
            .expect("declaration applied");
        assert_eq!(
            state.obligation,
            crate::audio_artifacts::AudioObligation::Required
        );
        assert_eq!(
            state.placement,
            crate::audio_artifacts::AudioPlacement::RemoteDeferred
        );
        // Recognized remote deferral is counted separately from local
        // finalized evidence.
        assert_eq!(
            state.lifecycle,
            crate::audio_artifacts::AudioLifecycle::Pending
        );
        assert!(
            state.ciphertext_sha256.is_none(),
            "a deferral carries no local ciphertext evidence"
        );
    }

    #[test]
    fn merge_without_declaration_leaves_legacy_unknown() {
        let db = Database::open_in_memory().expect("db");
        let conn = db.conn().expect("conn");
        let rec = declared_rec("22222222-2222-2222-2222-222222222222", None);
        ContentSyncRepo::merge_incoming(&conn, &[rec]).expect("merge");
        let id = uuid::Uuid::parse_str("22222222-2222-2222-2222-222222222222").unwrap();
        assert!(
            crate::audio_artifacts::AudioArtifactsRepo::state(&conn, &id)
                .unwrap()
                .is_none(),
            "no declaration means UNKNOWN, never NONE"
        );
    }

    #[test]
    fn merge_with_unsupported_declaration_version_stays_unknown() {
        let db = Database::open_in_memory().expect("db");
        let conn = db.conn().expect("conn");
        let rec = declared_rec(
            "33333333-3333-3333-3333-333333333333",
            Some(AudioDeclarationV1 {
                version: 99,
                obligation: AudioObligationWire::Required,
                producer_finalized: true,
            }),
        );
        ContentSyncRepo::merge_incoming(&conn, &[rec]).expect("merge");
        let id = uuid::Uuid::parse_str("33333333-3333-3333-3333-333333333333").unwrap();
        assert!(
            crate::audio_artifacts::AudioArtifactsRepo::state(&conn, &id)
                .unwrap()
                .is_none(),
            "an unsupported declaration version stays UNKNOWN"
        );
    }

    #[test]
    fn remote_metadata_cannot_reset_locally_finalized_evidence_via_merge() {
        let db = Database::open_in_memory().expect("db");
        let conn = db.conn().expect("conn");
        let id = uuid::Uuid::parse_str("44444444-4444-4444-4444-444444444444").unwrap();
        // Insert the row via a plain merge first.
        ContentSyncRepo::merge_incoming(&conn, &[declared_rec(&id.to_string(), None)])
            .expect("seed merge");
        // Build local finalized evidence.
        let r = crate::audio_artifacts::AudioArtifactsRepo::reserve(
            &conn,
            &id,
            crate::audio_artifacts::AudioObligation::Required,
            crate::audio_artifacts::AudioPlacement::RequiredHere,
            crate::audio_artifacts::EvidenceCategory::Download,
            None,
        )
        .unwrap();
        let generation = crate::audio_artifacts::AudioArtifactsRepo::publish_binding(
            &conn,
            &id,
            std::path::Path::new("/audio/dl.enc"),
            Some(32),
            &r.generation,
            crate::audio_artifacts::EvidenceCategory::Download,
            None,
        )
        .unwrap();
        let evidence =
            crate::audio_artifacts::VerifiedAeadEvidence::from_fully_authenticated_ciphertext(
                b"local-ciphertext",
            );
        crate::audio_artifacts::AudioArtifactsRepo::finalize(
            &conn,
            &id,
            &generation,
            &evidence,
            crate::audio_artifacts::EvidenceCategory::Download,
        )
        .unwrap();
        // A later remote REQUIRED declaration arrives (newer timestamp).
        let mut stale = declared_rec(
            &id.to_string(),
            Some(AudioDeclarationV1 {
                version: 1,
                obligation: AudioObligationWire::Required,
                producer_finalized: true,
            }),
        );
        stale.updated_at = "2026-11-06T00:00:00Z".into();
        ContentSyncRepo::merge_incoming(&conn, &[stale]).expect("merge must not fail");
        let state = crate::audio_artifacts::AudioArtifactsRepo::state(&conn, &id)
            .unwrap()
            .unwrap();
        assert_eq!(
            state.lifecycle,
            crate::audio_artifacts::AudioLifecycle::Finalized
        );
        assert_eq!(state.generation, generation);
        assert_eq!(
            state.ciphertext_sha256.as_deref(),
            Some(
                evidence
                    .ciphertext_sha256
                    .iter()
                    .map(|b| format!("{b:02x}"))
                    .collect::<String>()
                    .as_str()
            )
        );
    }

    #[test]
    fn merge_incoming_skips_null_processing_status_without_rolling_back_batch() {
        let db = Database::open_in_memory().expect("db");
        let conn = db.conn().expect("conn");
        let rec_id = uuid::Uuid::new_v4();
        let mut rec = Recording::new("status_null.wav", std::path::PathBuf::from("/tmp/s.wav"));
        rec.id = rec_id;
        rec.status = medical_core::types::recording::ProcessingStatus::Completed {
            completed_at: chrono::Utc::now(),
        };
        RecordingsRepo::insert(&conn, &rec).unwrap();

        let mut remote = declared_rec(&rec_id.to_string(), None);
        remote.updated_at = "2099-01-01T00:00:00Z".to_string();
        remote.fields.insert(
            "processing_status".to_string(),
            SyncFieldValue {
                value: serde_json::Value::Null,
                updated_at: "2099-01-01T00:00:00Z".to_string(),
                origin_device: Some("peer-a".to_string()),
            },
        );
        remote.fields.insert(
            "soap_note".to_string(),
            SyncFieldValue {
                value: serde_json::json!("Synced SOAP content"),
                updated_at: "2099-01-01T00:00:00Z".to_string(),
                origin_device: Some("peer-a".to_string()),
            },
        );

        let result = ContentSyncRepo::merge_incoming(&conn, &[remote])
            .expect("null processing_status must be skipped without rolling back the batch");
        assert!(
            result.changed_recording_ids.contains(&rec_id.to_string()),
            "valid sibling field should apply and record changed_recording_ids"
        );

        let after = RecordingsRepo::get_by_id(&conn, &rec_id).unwrap();
        assert_eq!(after.soap_note.as_deref(), Some("Synced SOAP content"));
        assert!(
            matches!(
                after.status,
                medical_core::types::recording::ProcessingStatus::Completed { .. }
            ),
            "existing Completed status must be preserved when wire value is null"
        );
    }

    /// #9.13: `apply_purged_refs` must validate batch size, UUIDs, and
    /// `purged_at` timestamps BEFORE opening a write transaction, so malformed
    /// refs can never corrupt `updated_at` and hide rows from `changed_since`.
    #[test]
    fn apply_purged_refs_validates_batch_uuid_and_timestamp_before_tx() {
        let db = Database::open_in_memory().expect("db");
        let conn = db.conn().expect("conn");
        let live = Recording::new("live.wav", std::path::PathBuf::from("/tmp/live.wav"));
        RecordingsRepo::insert(&conn, &live).unwrap();

        // 1. Oversized batch (>500) rejected before touching DB.
        let oversized: Vec<PurgedRef> = (0..501)
            .map(|_| PurgedRef {
                id: uuid::Uuid::new_v4().to_string(),
                purged_at: "2026-01-01T00:00:00Z".into(),
            })
            .collect();
        let err = ContentSyncRepo::apply_purged_refs(&conn, &oversized)
            .expect_err("batch > 500 must fail");
        assert!(matches!(err, DbError::Constraint(_)));

        // 2. Invalid UUID rejected before touching DB (even if earlier ref is valid).
        let bad_uuid = vec![
            PurgedRef {
                id: live.id.to_string(),
                purged_at: "2099-01-01T00:00:00Z".into(),
            },
            PurgedRef {
                id: "not-a-uuid".into(),
                purged_at: "2099-01-01T00:00:00Z".into(),
            },
        ];
        let err = ContentSyncRepo::apply_purged_refs(&conn, &bad_uuid)
            .expect_err("invalid uuid must fail");
        assert!(matches!(err, DbError::UuidParse(_, _)));

        // 3. Unparseable `purged_at` rejected before touching DB.
        let bad_ts = vec![PurgedRef {
            id: live.id.to_string(),
            purged_at: "not-a-timestamp".into(),
        }];
        let err = ContentSyncRepo::apply_purged_refs(&conn, &bad_ts)
            .expect_err("malformed purged_at must fail");
        assert!(matches!(err, DbError::Constraint(_)));

        // The live recording must remain completely untouched.
        let still_live = RecordingsRepo::get_by_id_active(&conn, &live.id)
            .expect("live recording must not be tombstoned by rejected batches");
        assert_eq!(still_live.id, live.id);
    }

    #[test]
    fn merge_incoming_and_apply_purged_refs_rolls_back_atomically_and_tracks_ledger_changes() {
        let db = Database::open_in_memory().expect("db");
        let conn = db.conn().expect("conn");

        let new_rec_id = uuid::Uuid::new_v4();
        let incoming = vec![SyncRecording {
            id: new_rec_id.to_string(),
            filename: "atomic.wav".into(),
            duration_seconds: Some(10.0),
            created_at: "2026-07-01T10:00:00Z".into(),
            updated_at: "2026-07-01T10:00:00Z".into(),
            deleted_at: None,
            patient_name: None,
            file_size_bytes: None,
            stt_provider: None,
            ai_provider: None,
            audio: None,
            fields: HashMap::from([(
                "soap_note".to_string(),
                SyncFieldValue {
                    value: serde_json::json!("Atomic SOAP"),
                    updated_at: "2026-07-01T10:00:00Z".into(),
                    origin_device: Some("dev-a".into()),
                },
            )]),
        }];

        // 1. Mid-transaction purge failure (SQLite trigger aborting INSERT into
        //    purged_recordings AFTER merge_incoming_in_tx already inserted `new_rec_id`)
        //    must roll back the entire merge + purge atomically.
        let absent_purge_id = uuid::Uuid::new_v4().to_string();
        conn.execute_batch(
            "CREATE TRIGGER fail_purge_ledger_insert
             BEFORE INSERT ON purged_recordings
             BEGIN
                 SELECT RAISE(ABORT, 'simulated purge ledger failure');
             END;",
        )
        .unwrap();
        let err = ContentSyncRepo::merge_incoming_and_apply_purged_refs(
            &conn,
            &incoming,
            &[PurgedRef {
                id: absent_purge_id.clone(),
                purged_at: "2026-07-01T11:00:00Z".into(),
            }],
        )
        .expect_err("purge failure must abort the combined transaction");
        assert!(matches!(err, DbError::Sqlite(_)));
        assert!(
            RecordingsRepo::get_by_id(&conn, &new_rec_id).is_err(),
            "merged recording must be rolled back when purge phase fails in the same tx"
        );
        conn.execute_batch("DROP TRIGGER fail_purge_ledger_insert")
            .unwrap();

        // 2. First purge-ledger delivery for an unseen recording reports ledger_changed_count=1.
        let (_, outcome1) = ContentSyncRepo::merge_incoming_and_apply_purged_refs(
            &conn,
            &[],
            &[PurgedRef {
                id: absent_purge_id.clone(),
                purged_at: "2026-07-01T11:00:00Z".into(),
            }],
        )
        .unwrap();
        assert!(outcome1.tombstoned_recording_ids.is_empty());
        assert_eq!(outcome1.ledger_changed_count, 1);
        assert!(outcome1.any_changed());

        // 3. Identical replay reports ledger_changed_count=0 (no-op).
        let (_, outcome2) = ContentSyncRepo::merge_incoming_and_apply_purged_refs(
            &conn,
            &[],
            &[PurgedRef {
                id: absent_purge_id.clone(),
                purged_at: "2026-07-01T11:00:00Z".into(),
            }],
        )
        .unwrap();
        assert_eq!(outcome2.ledger_changed_count, 0);
        assert!(!outcome2.any_changed());

        // 4. Strictly newer purged_at advances the ledger and reports ledger_changed_count=1.
        let (_, outcome3) = ContentSyncRepo::merge_incoming_and_apply_purged_refs(
            &conn,
            &[],
            &[PurgedRef {
                id: absent_purge_id,
                purged_at: "2026-07-01T12:00:00Z".into(),
            }],
        )
        .unwrap();
        assert_eq!(outcome3.ledger_changed_count, 1);
        assert!(outcome3.any_changed());
    }

    #[test]
    fn apply_field_allows_null_clear_on_text_and_rejects_null_on_json_columns() {
        let db = Database::open_in_memory().expect("db");
        let conn = db.conn().expect("conn");

        let mut rec = Recording::new("clear.wav", std::path::PathBuf::new());
        rec.soap_note = Some("Initial SOAP".into());
        rec.tags = vec!["cardio".into()];
        rec.metadata = serde_json::json!({"context": "keep"});
        RecordingsRepo::insert(&conn, &rec).unwrap();
        ContentSyncRepo::upsert_revision(
            &conn,
            &rec.id,
            "soap_note",
            "2026-07-01T10:00:00Z",
            Some("dev-a"),
        )
        .unwrap();

        let clear_push = vec![SyncRecording {
            id: rec.id.to_string(),
            filename: rec.filename.clone(),
            duration_seconds: None,
            created_at: rec.created_at.to_rfc3339(),
            updated_at: "2026-07-01T11:00:00Z".into(),
            deleted_at: None,
            patient_name: None,
            file_size_bytes: None,
            stt_provider: None,
            ai_provider: None,
            audio: None,
            fields: HashMap::from([
                (
                    "soap_note".to_string(),
                    SyncFieldValue {
                        value: serde_json::Value::Null,
                        updated_at: "2026-07-01T11:00:00Z".into(),
                        origin_device: Some("dev-b".into()),
                    },
                ),
                (
                    "tags".to_string(),
                    SyncFieldValue {
                        value: serde_json::Value::Null,
                        updated_at: "2026-07-01T11:00:00Z".into(),
                        origin_device: Some("dev-b".into()),
                    },
                ),
                (
                    "metadata".to_string(),
                    SyncFieldValue {
                        value: serde_json::Value::Null,
                        updated_at: "2026-07-01T11:00:00Z".into(),
                        origin_device: Some("dev-b".into()),
                    },
                ),
            ]),
        }];

        let res = ContentSyncRepo::merge_incoming(&conn, &clear_push).unwrap();
        assert_eq!(res.changed_recording_ids, vec![rec.id.to_string()]);
        let after = RecordingsRepo::get_by_id(&conn, &rec.id).unwrap();
        assert_eq!(
            after.soap_note, None,
            "nullable text column must clear on winning Value::Null"
        );
        assert_eq!(
            after.tags,
            vec!["cardio".to_string()],
            "non-nullable JSON tags must ignore Value::Null"
        );
        assert_eq!(
            after.metadata,
            serde_json::json!({"context": "keep"}),
            "non-nullable JSON metadata must ignore Value::Null"
        );
    }
}
