//! Durable edit-operation receipts (Stage15 E1b, selected-e1-runtime-contract
//! §§2–3, selected-edit-contract §3, DB-safety plan 2026-11-05).
//!
//! This module owns the IMMUTABLE operation envelope, the durable receipt
//! row and the checked decimal-string wire for the backend edit protocol.
//! It is deliberately storage-only: admission, ordering, session
//! authentication and cancellation live in the app layer's
//! `edit_coordinator`; everything here is a typed, transaction-borrowing
//! primitive that the coordinator composes inside ONE caller-owned
//! transaction with the editor primitive, the LWW revision and the
//! Stage14 content identity.
//!
//! Wire vocabulary (contract §2):
//!
//! - `EditOperation` is immutable. `sequence` is a canonical unsigned
//!   decimal STRING on the wire (`1..=i64::MAX`), parsed here with
//!   [`parse_canonical_decimal`]: no signs, no leading zeros, no
//!   whitespace, no fractions — a JS `number` cannot represent the full
//!   i64 range, so the wire carries strings and this module is the ONLY
//!   place they become integers.
//! - The value digest is computed by the BACKEND over the exact UTF-8
//!   bytes of `value` ([`EditOperation::value_digest`]); client-supplied
//!   digests are never trusted or stored.
//! - `expected` is the exact Stage14 field identity captured at operation
//!   start: the recording's `incarnation` plus the field's `generation`,
//!   also carried as a canonical decimal string on the wire.
//!
//! Storage (migration 24 `recording_edit_receipts`, inside the already
//! encrypted clinical DB):
//!
//! - one row per FIRST successful commit of an operation, keyed by the
//!   operation UUID (unique), carrying the full envelope fingerprint,
//!   the expected and resulting identities and a PHI-safe outcome kind —
//!   never the text body, never a plaintext side file.
//! - linkage by `recording_id` FK `ON DELETE CASCADE`: soft-delete keeps
//!   the rows, every hard purge removes them atomically with the row, and
//!   a same-UUID reinsert gets a fresh incarnation so an old operation
//!   can never be replayed against the new incarnation.
//!
//! Replay semantics (contract §3): an exact replay of a committed
//! operation returns the ORIGINAL receipt — no text rewrite, no identity
//! advance, no duplicate training. The same operation UUID with a
//! different envelope ([`ContentEditError::DuplicateMismatch`]) refuses.

use rusqlite::Connection;
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::content_identity::ContentField;
use crate::{DbError, DbResult};

/// Parse a canonical unsigned decimal string into `i64`.
///
/// Canonical means: at least one digit, ASCII digits only, no sign, no
/// leading zero (except the literal "0"), no whitespace, no fractional
/// part. `"+1"`, `"01"`, `" 1"`, `"1.0"`, `"-1"` and `""` are all
/// REFUSED — there is no silent normalization anywhere on this wire.
///
/// `max` bounds the accepted range (callers pass `i64::MAX` for
/// sequences and generations alike); values above it refuse rather than
/// wrap.
pub fn parse_canonical_decimal(s: &str, max: i64) -> Option<i64> {
    if s.is_empty() || s.len() > 19 {
        return None;
    }
    let bytes = s.as_bytes();
    if bytes[0] == b'0' {
        // Only the literal "0" may start with a zero.
        return if s.len() == 1 { Some(0) } else { None };
    }
    let mut value: i128 = 0;
    for &b in bytes {
        if !b.is_ascii_digit() {
            return None;
        }
        value = value * 10 + i128::from(b - b'0');
        if value > i128::from(max) {
            return None;
        }
    }
    i64::try_from(value).ok()
}

/// The immutable edit operation envelope (contract §2).
///
/// Constructed only from validated parts; the coordinator builds one per
/// accepted registration. `sequence` and `expected_generation` are
/// already-checked Rust integers here — the decimal-string wire parsing
/// happens at the command boundary via [`parse_canonical_decimal`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EditOperation {
    pub operation_id: Uuid,
    pub app_epoch: Uuid,
    pub session_id: Uuid,
    pub recording_id: Uuid,
    pub incarnation: Uuid,
    pub field: ContentField,
    /// Per-session/target sequence, `1..=i64::MAX`. Distinct sessions'
    /// sequences are INCOMPARABLE — ordering authority is the backend
    /// admission, never a cross-session comparison.
    pub sequence: i64,
    /// The Stage14 generation the operation was captured against
    /// (`expected.incarnation == incarnation`, per-envelope coherence
    /// enforced by [`Self::validate`]).
    pub expected_generation: i64,
}

impl EditOperation {
    /// Backend-computed digest over the exact UTF-8 bytes of the value.
    /// The digest is PHI-safe to store (a hash of the text, not the
    /// text) and pins the exact bytes a receipt committed.
    pub fn value_digest(value: &str) -> String {
        let mut hasher = Sha256::new();
        hasher.update(value.as_bytes());
        let digest = hasher.finalize();
        let mut hex = String::with_capacity(64);
        for b in digest {
            use std::fmt::Write as _;
            let _ = write!(hex, "{b:02x}");
        }
        hex
    }

    /// Envelope coherence: the field/recording/incarnation inside the
    /// expected identity must match the outer envelope (the identity's
    /// field and recording are carried by this struct itself; callers
    /// that build a `FieldMutationIdentity` from an operation must use
    /// exactly these members).
    pub fn validate(&self) -> Result<(), ContentEditError> {
        if self.sequence < 1 {
            return Err(ContentEditError::MalformedSequence(self.sequence));
        }
        if self.expected_generation < 0 {
            return Err(ContentEditError::MalformedExpectedGeneration(
                self.expected_generation,
            ));
        }
        Ok(())
    }
}

/// PHI-safe outcome kinds recorded on a receipt row. Only first actual
/// commits create rows; a replay returns the original row and never
/// writes a second outcome.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReceiptOutcome {
    /// The operation's first successful commit: text, metadata, LWW
    /// revision, identity advance and this receipt landed in ONE
    /// transaction.
    Applied,
}

impl ReceiptOutcome {
    pub const fn as_str(self) -> &'static str {
        match self {
            ReceiptOutcome::Applied => "applied",
        }
    }

    pub fn from_str_exact(s: &str) -> Option<Self> {
        match s {
            "applied" => Some(ReceiptOutcome::Applied),
            _ => None,
        }
    }
}

/// The durable receipt for one committed operation (contract §2).
///
/// The receipt KEY is the operation UUID plus the full envelope; the
/// same operation UUID with a different envelope is an error, never a
/// replacement. `result_generation` is the exact resulting
/// `FieldMutationIdentity`'s generation (`expected_generation + 1` on a
/// first commit). The text body is NOT receipt metadata.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EditReceipt {
    pub operation: EditOperation,
    /// Backend digest over the committed value's UTF-8 bytes.
    pub value_digest: String,
    /// The resulting identity's generation after the accepted mutation.
    pub result_generation: i64,
    pub outcome: ReceiptOutcome,
}

/// The stored form of a receipt row, as read back from the DB.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredReceipt {
    pub operation_id: Uuid,
    pub app_epoch: Uuid,
    pub session_id: Uuid,
    pub recording_id: Uuid,
    pub incarnation: Uuid,
    pub field: ContentField,
    pub sequence: i64,
    pub value_digest: String,
    pub expected_generation: i64,
    pub result_generation: i64,
    pub outcome: ReceiptOutcome,
}

impl StoredReceipt {
    /// Exact-envelope comparison: every member of the receipt key and
    /// envelope must match, including the value digest. Any difference
    /// is [`ContentEditError::DuplicateMismatch`] — the same operation
    /// UUID may never be re-registered with different work.
    pub fn matches(&self, other: &EditReceipt) -> Result<(), ContentEditError> {
        let mismatches: Vec<&'static str> = [
            (
                self.operation_id != other.operation.operation_id,
                "operationId",
            ),
            (self.app_epoch != other.operation.app_epoch, "appEpoch"),
            (self.session_id != other.operation.session_id, "sessionId"),
            (
                self.recording_id != other.operation.recording_id,
                "recordingId",
            ),
            (
                self.incarnation != other.operation.incarnation,
                "incarnation",
            ),
            (self.field != other.operation.field, "field"),
            (self.sequence != other.operation.sequence, "sequence"),
            (self.value_digest != other.value_digest, "valueDigest"),
            (
                self.expected_generation != other.operation.expected_generation,
                "expectedGeneration",
            ),
        ]
        .into_iter()
        .filter(|(mismatched, _)| *mismatched)
        .map(|(_, name)| name)
        .collect();
        if mismatches.is_empty() {
            Ok(())
        } else {
            Err(ContentEditError::DuplicateMismatch(
                other.operation.operation_id,
                mismatches,
            ))
        }
    }
}

/// Typed edit-protocol failures. Every one is a hard error: an envelope
/// that does not cohere is refused, never normalized.
#[derive(Debug, thiserror::Error)]
pub enum ContentEditError {
    /// A wire decimal string was not canonical (sign, leading zero,
    /// whitespace, fraction, empty, over range).
    #[error("malformed decimal wire value: {0:?}")]
    MalformedWire(String),
    /// A sequence outside `1..=i64::MAX`.
    #[error("malformed operation sequence: {0}")]
    MalformedSequence(i64),
    /// A negative expected generation.
    #[error("malformed expected generation: {0}")]
    MalformedExpectedGeneration(i64),
    /// The same operation UUID arrived with a different envelope.
    #[error(
        "operation {0} already has a durable receipt with a different envelope; \
         differing members: {1:?}"
    )]
    DuplicateMismatch(Uuid, Vec<&'static str>),
    /// A stored receipt row is corrupt (unknown field token, bad UUID,
    /// non-integer generation, unknown outcome kind).
    #[error("stored edit receipt for operation {0} is malformed: {1}")]
    StoredMalformed(Uuid, String),
    #[error("SQLite error: {0}")]
    Sqlite(#[from] rusqlite::Error),
}

impl From<ContentEditError> for DbError {
    fn from(e: ContentEditError) -> Self {
        DbError::Other(format!("content edit: {e}"))
    }
}

/// Stateless repository over the `recording_edit_receipts` table
/// (migration 24). All operations borrow the CALLER's connection —
/// inside the caller's open transaction they join it; there is no
/// nested BEGIN anywhere in this module.
pub struct EditReceiptRepo;

impl EditReceiptRepo {
    /// Insert the receipt for a FIRST successful commit. Unique
    /// operation_id: a second insert of the same UUID is a constraint
    /// error the caller converts via [`Self::find_by_operation_id`] +
    /// [`StoredReceipt::matches`] into an exact replay or a
    /// `DuplicateMismatch` refusal.
    pub fn insert_in_tx(conn: &Connection, receipt: &EditReceipt) -> DbResult<()> {
        receipt.operation.validate()?;
        if receipt.result_generation != receipt.operation.expected_generation + 1 {
            return Err(ContentEditError::StoredMalformed(
                receipt.operation.operation_id,
                format!(
                    "first-commit receipt must advance exactly one generation \
                     (expected {}, got {})",
                    receipt.operation.expected_generation + 1,
                    receipt.result_generation
                ),
            )
            .into());
        }
        conn.execute(
            "INSERT INTO recording_edit_receipts
             (operation_id, app_epoch, session_id, recording_id, incarnation,
              field, sequence, value_digest, expected_generation,
              result_generation, outcome)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
            rusqlite::params![
                receipt.operation.operation_id.to_string(),
                receipt.operation.app_epoch.to_string(),
                receipt.operation.session_id.to_string(),
                receipt.operation.recording_id.to_string(),
                receipt.operation.incarnation.to_string(),
                receipt.operation.field.as_str(),
                receipt.operation.sequence,
                receipt.value_digest,
                receipt.operation.expected_generation,
                receipt.result_generation,
                receipt.outcome.as_str(),
            ],
        )?;
        Ok(())
    }

    /// Exact read of one receipt row by operation UUID. `None` when no
    /// receipt exists (the operation has not committed). Corruption
    /// (unknown field token, malformed UUID, non-integer generation,
    /// unknown outcome) fails closed as `StoredMalformed` — a corrupt
    /// receipt store is never read permissively.
    pub fn find_by_operation_id(
        conn: &Connection,
        operation_id: &Uuid,
    ) -> DbResult<Option<StoredReceipt>> {
        let row = conn.query_row(
            "SELECT operation_id, app_epoch, session_id, recording_id, incarnation,
                        field, sequence, value_digest, expected_generation,
                        result_generation, outcome
                 FROM recording_edit_receipts WHERE operation_id = ?1",
            [operation_id.to_string()],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, String>(4)?,
                    row.get::<_, String>(5)?,
                    row.get::<_, i64>(6)?,
                    row.get::<_, String>(7)?,
                    row.get::<_, i64>(8)?,
                    row.get::<_, i64>(9)?,
                    row.get::<_, String>(10)?,
                ))
            },
        );
        let (
            op,
            epoch,
            session,
            rec,
            incarnation,
            field,
            sequence,
            digest,
            expected,
            result,
            outcome,
        ) = match row {
            Ok(v) => v,
            Err(rusqlite::Error::QueryReturnedNoRows) => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        let parse_uuid = |s: &str, what: &str| -> Result<Uuid, ContentEditError> {
            Uuid::parse_str(s).map_err(|e| {
                ContentEditError::StoredMalformed(
                    *operation_id,
                    format!("{what} is not a UUID: {e}"),
                )
            })
        };
        let field = ContentField::from_str_exact(&field).ok_or_else(|| {
            ContentEditError::StoredMalformed(
                *operation_id,
                format!("unknown field token {field:?}"),
            )
        })?;
        let outcome = ReceiptOutcome::from_str_exact(&outcome).ok_or_else(|| {
            ContentEditError::StoredMalformed(
                *operation_id,
                format!("unknown outcome kind {outcome:?}"),
            )
        })?;
        Ok(Some(StoredReceipt {
            operation_id: parse_uuid(&op, "operationId")?,
            app_epoch: parse_uuid(&epoch, "appEpoch")?,
            session_id: parse_uuid(&session, "sessionId")?,
            recording_id: parse_uuid(&rec, "recordingId")?,
            incarnation: parse_uuid(&incarnation, "incarnation")?,
            field,
            sequence,
            value_digest: digest,
            expected_generation: expected,
            result_generation: result,
            outcome,
        }))
    }

    /// Typed read of EVERY receipt row in the store. Used by the backup
    /// verifier (E15-8) for a full materialized read — values, UUIDs,
    /// closed field vocabulary, typed generations, outcomes — never a
    /// row count alone. Any corrupt row fails the whole read closed
    /// (`StoredMalformed`); a corrupt receipt store is never read
    /// permissively.
    pub fn find_all(conn: &Connection) -> DbResult<Vec<StoredReceipt>> {
        let mut stmt =
            conn.prepare("SELECT operation_id FROM recording_edit_receipts ORDER BY operation_id")?;
        let ids: Vec<String> = stmt
            .query_map([], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        drop(stmt);
        let mut out = Vec::with_capacity(ids.len());
        for id in ids {
            let uuid = Uuid::parse_str(&id).map_err(|e| {
                ContentEditError::StoredMalformed(
                    Uuid::nil(),
                    format!("operation_id {id:?} is not a UUID: {e}"),
                )
            })?;
            out.push(Self::find_by_operation_id(conn, &uuid)?.ok_or_else(|| {
                ContentEditError::StoredMalformed(
                    uuid,
                    "row vanished between id read and typed read".into(),
                )
            })?);
        }
        Ok(out)
    }

    /// Count of receipt rows linked to one recording (used by the
    /// backup verifier and tests to pin cascade/linkage behavior).
    pub fn count_for_recording(conn: &Connection, recording_id: &Uuid) -> DbResult<i64> {
        let n: i64 = conn.query_row(
            "SELECT count(*) FROM recording_edit_receipts WHERE recording_id = ?1",
            [recording_id.to_string()],
            |r| r.get(0),
        )?;
        Ok(n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::migrations::MigrationEngine;

    fn migrated() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        MigrationEngine::migrate(&conn).unwrap();
        conn
    }

    fn seed_recording(conn: &Connection) -> Uuid {
        let id = Uuid::new_v4();
        conn.execute(
            "INSERT INTO recordings (id, filename, audio_path, duration_seconds, tags,
                processing_status, created_at, metadata)
             VALUES (?1, ?2, ?3, 0, '[]', '{\"status\":\"pending\"}',
                     '2026-11-10T00:00:00+00:00', '{}')",
            rusqlite::params![
                id.to_string(),
                format!("{id}.wav"),
                format!("/tmp/{id}.wav")
            ],
        )
        .unwrap();
        id
    }

    fn op(sequence: i64, expected_generation: i64) -> EditOperation {
        EditOperation {
            operation_id: Uuid::new_v4(),
            app_epoch: Uuid::new_v4(),
            session_id: Uuid::new_v4(),
            recording_id: Uuid::new_v4(),
            incarnation: Uuid::new_v4(),
            field: ContentField::SoapNote,
            sequence,
            expected_generation,
        }
    }

    /// An operation coherent with a real seeded recording's identity.
    fn op_for(conn: &Connection, sequence: i64) -> EditOperation {
        let id = seed_recording(conn);
        crate::content_identity::ContentIdentityRepo::initialize_recording_in_tx(conn, &id)
            .unwrap();
        let snap = crate::content_identity::ContentIdentityRepo::snapshot(conn, &id).unwrap();
        let soap = snap
            .fields
            .iter()
            .find(|f| f.field == ContentField::SoapNote)
            .unwrap();
        EditOperation {
            recording_id: id,
            incarnation: snap.incarnation,
            expected_generation: soap.generation,
            ..op(sequence, soap.generation)
        }
    }

    fn receipt(operation: EditOperation, value: &str) -> EditReceipt {
        EditReceipt {
            operation,
            value_digest: EditOperation::value_digest(value),
            result_generation: operation.expected_generation + 1,
            outcome: ReceiptOutcome::Applied,
        }
    }

    // ── E15-2 wire: canonical decimal strings ───────────────────────

    #[test]
    fn canonical_decimal_accepts_plain_positive_integers() {
        assert_eq!(parse_canonical_decimal("1", i64::MAX), Some(1));
        assert_eq!(parse_canonical_decimal("42", i64::MAX), Some(42));
        assert_eq!(parse_canonical_decimal("0", i64::MAX), Some(0));
    }

    #[test]
    fn canonical_decimal_survives_js_precision_boundary_and_i64_max() {
        // 2^53 + 1 — the first integer a JS number cannot represent.
        assert_eq!(
            parse_canonical_decimal("9007199254740993", i64::MAX),
            Some(9_007_199_254_740_993)
        );
        // 2^63 - 1 — the top of the checked range.
        assert_eq!(
            parse_canonical_decimal("9223372036854775807", i64::MAX),
            Some(i64::MAX)
        );
    }

    #[test]
    fn canonical_decimal_refuses_noncanonical_forms() {
        for bad in [
            "",
            "+1",
            "-1",
            "01",
            "00",
            " 1",
            "1 ",
            "1.0",
            "1e3",
            "0x10",
            "abc",
            "٩",
            "９",
            "9223372036854775808",
            "10000000000000000000",
        ] {
            assert_eq!(
                parse_canonical_decimal(bad, i64::MAX),
                None,
                "{bad:?} must be refused, never normalized"
            );
        }
        // Bounded parse: a value above the caller's max refuses.
        assert_eq!(parse_canonical_decimal("5", 4), None);
    }

    // ── E15-2 receipt row: exact insert/read-back roundtrip ─────────

    #[test]
    fn receipt_roundtrips_exactly() {
        let conn = migrated();
        let operation = op_for(&conn, 7);
        let r = receipt(operation, "New SOAP text.");
        EditReceiptRepo::insert_in_tx(&conn, &r).unwrap();
        let stored = EditReceiptRepo::find_by_operation_id(&conn, &operation.operation_id)
            .unwrap()
            .expect("row exists");
        assert_eq!(stored.operation_id, operation.operation_id);
        assert_eq!(stored.app_epoch, operation.app_epoch);
        assert_eq!(stored.session_id, operation.session_id);
        assert_eq!(stored.recording_id, operation.recording_id);
        assert_eq!(stored.incarnation, operation.incarnation);
        assert_eq!(stored.field, ContentField::SoapNote);
        assert_eq!(stored.sequence, 7);
        assert_eq!(stored.value_digest, r.value_digest);
        assert_eq!(stored.expected_generation, operation.expected_generation);
        assert_eq!(stored.result_generation, operation.expected_generation + 1);
        assert_eq!(stored.outcome, ReceiptOutcome::Applied);
        assert!(stored.matches(&r).is_ok());
    }

    #[test]
    fn duplicate_operation_id_is_a_constraint_error() {
        let conn = migrated();
        let operation = op_for(&conn, 1);
        EditReceiptRepo::insert_in_tx(&conn, &receipt(operation, "A")).unwrap();
        let second = EditReceiptRepo::insert_in_tx(&conn, &receipt(operation, "B"));
        assert!(
            second.is_err(),
            "unique operationId must refuse a second insert"
        );
        // The original row is untouched.
        let stored = EditReceiptRepo::find_by_operation_id(&conn, &operation.operation_id)
            .unwrap()
            .unwrap();
        assert_eq!(stored.value_digest, EditOperation::value_digest("A"));
        // And an envelope comparison against the ORIGINAL refuses with
        // the differing members named.
        let mismatched = receipt(operation, "B");
        let err = stored.matches(&mismatched).unwrap_err();
        assert!(
            matches!(err, ContentEditError::DuplicateMismatch(_, ref m) if m == &["valueDigest"]),
            "{err}"
        );
    }

    #[test]
    fn corrupt_receipt_row_fails_closed_on_read() {
        let conn = migrated();
        let operation = op_for(&conn, 1);
        EditReceiptRepo::insert_in_tx(&conn, &receipt(operation, "A")).unwrap();
        // Corrupt the epoch token to a non-UUID — outside every guard.
        conn.execute(
            "UPDATE recording_edit_receipts SET app_epoch = 'not-a-uuid' WHERE operation_id = ?1",
            [operation.operation_id.to_string()],
        )
        .unwrap();
        let err =
            EditReceiptRepo::find_by_operation_id(&conn, &operation.operation_id).unwrap_err();
        assert!(
            err.to_string().contains("malformed"),
            "corruption must fail closed: {err}"
        );
    }

    #[test]
    fn first_commit_receipt_must_advance_exactly_one_generation() {
        let conn = migrated();
        let operation = op(1, 5);
        let mut r = receipt(operation, "A");
        r.result_generation = 9; // incoherent with expected 5
        let err = EditReceiptRepo::insert_in_tx(&conn, &r).unwrap_err();
        assert!(err.to_string().contains("exactly one generation"), "{err}");
    }

    #[test]
    fn value_digest_is_over_exact_utf8_bytes() {
        assert_eq!(
            EditOperation::value_digest(""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        // Distinct values digested distinctly — the digest pins bytes.
        assert_ne!(
            EditOperation::value_digest("A"),
            EditOperation::value_digest("A ")
        );
    }
}
