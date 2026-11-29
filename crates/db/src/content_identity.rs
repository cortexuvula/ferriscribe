//! Durable local mutation identity for recording content fields (Stage14
//! E1a, selected-edit-contract §2, DB-safety plan 2026-11-05).
//!
//! Two linked tables inside the already-encrypted clinical DB:
//!
//! - `recording_content_identity`: one row per recording row (Active AND
//!   Trash), carrying a freshly generated UUIDv4 `incarnation` that is
//!   independent of the recording UUID, wall-clock, audio generation and
//!   text value. A fresh incarnation is minted on every actual
//!   insert/reinsert — including a reinsert reusing the same recording
//!   UUID — so generation numbers can never collide with historical
//!   tokens of a purged predecessor.
//! - `recording_field_mutations`: one row per (recording, logical field)
//!   for the closed seven-field vocabulary
//!   (transcript/soap_note/referral/letter/peer_discussion/chat/synopsis),
//!   each seeded at generation 0 — including NULL/empty fields — and
//!   advanced by exactly one on every accepted semantic target mutation.
//!
//! Identity rows live across soft-delete/restore (they die atomically with
//! the row via FK cascade on hard purge) and are NEVER derived from
//! `updated_at`, content hashes or audio generations: those can collide or
//! be forged, which is precisely the ambiguity this module exists to end.
//!
//! Transaction discipline: the write operations borrow the CALLER's
//! transaction (a `&Connection` that is either inside the caller's open
//! transaction or guarded by the caller's savepoint). They never BEGIN or
//! COMMIT. The one standalone wrapper (`initialize_recording`) opens its
//! own IMMEDIATE transaction.

use rusqlite::Connection;
use uuid::Uuid;

use crate::DbResult;

/// The closed vocabulary of logical content targets whose mutations carry
/// a durable local identity.
///
/// Six are physical recording columns; `Synopsis` is the logical target
/// backing the `metadata.synopsis` string (the synopsis has no dedicated
/// column). Anything else — status, tags, patient_name, audio, sibling
/// metadata like generation stats — is deliberately NOT a content target:
/// mutating it must never advance a text identity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ContentField {
    Transcript,
    SoapNote,
    Referral,
    Letter,
    PeerDiscussion,
    Chat,
    Synopsis,
}

impl ContentField {
    /// Every field, in a stable order. Seeding writes exactly this set.
    pub const ALL: [ContentField; 7] = [
        ContentField::Transcript,
        ContentField::SoapNote,
        ContentField::Referral,
        ContentField::Letter,
        ContentField::PeerDiscussion,
        ContentField::Chat,
        ContentField::Synopsis,
    ];

    /// Wire/SQL name. Stable; matches the `recording_field_mutations.field`
    /// CHECK vocabulary.
    pub const fn as_str(self) -> &'static str {
        match self {
            ContentField::Transcript => "transcript",
            ContentField::SoapNote => "soap_note",
            ContentField::Referral => "referral",
            ContentField::Letter => "letter",
            ContentField::PeerDiscussion => "peer_discussion",
            ContentField::Chat => "chat",
            ContentField::Synopsis => "synopsis",
        }
    }

    /// Parse the closed vocabulary. Unknown names are `None` — never a
    /// fuzzy match.
    pub fn from_str_exact(s: &str) -> Option<Self> {
        match s {
            "transcript" => Some(ContentField::Transcript),
            "soap_note" => Some(ContentField::SoapNote),
            "referral" => Some(ContentField::Referral),
            "letter" => Some(ContentField::Letter),
            "peer_discussion" => Some(ContentField::PeerDiscussion),
            "chat" => Some(ContentField::Chat),
            "synopsis" => Some(ContentField::Synopsis),
            _ => None,
        }
    }

    /// The physical `recordings` column backing this field, when it has
    /// one. `Synopsis` has none (it lives in `metadata.synopsis`).
    pub const fn column(self) -> Option<&'static str> {
        match self {
            ContentField::Synopsis => None,
            other => Some(other.as_str()),
        }
    }
}

/// The captured identity of one logical field on one recording.
///
/// `generation` is a checked SQLite integer in `0..=i64::MAX`. It is
/// advanced by exactly one per accepted semantic mutation and never wraps,
/// resets, or is derived from a timestamp/hash. Future TS/IPC surfaces MUST
/// carry it as a decimal STRING (see [`Self::generation_decimal_string`]) —
/// a JS number cannot represent the full i64 range exactly.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FieldMutationIdentity {
    pub recording_id: Uuid,
    pub incarnation: Uuid,
    pub field: ContentField,
    pub generation: i64,
}

impl FieldMutationIdentity {
    /// The generation as a decimal string, lossless across every language
    /// boundary (JS `number` loses precision past 2^53; strings do not).
    pub fn generation_decimal_string(&self) -> String {
        self.generation.to_string()
    }
}

/// A coherent read of one recording's complete identity state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContentIdentitySnapshot {
    pub recording_id: Uuid,
    pub incarnation: Uuid,
    /// Exactly one entry per [`ContentField::ALL`] entry, same order.
    pub fields: Vec<FieldMutationIdentity>,
}

/// Typed identity failures. Every one of these is a hard error: identity
/// state is authoritative, so a missing or corrupt row must never be
/// silently repaired into a matching token (no lazy seeding), and a stale
/// expectation must never be adopted.
#[derive(Debug, thiserror::Error)]
pub enum ContentIdentityError {
    /// No identity rows exist for the recording. Only reviewed
    /// migration/insertion may seed them — runtime mutation paths fail
    /// closed instead of inventing a token.
    #[error(
        "content identity missing for recording {0}; only reviewed migration/insertion may seed it"
    )]
    Missing(Uuid),
    /// The stored rows exist but their shape/values are invalid (non-integer
    /// generation, unknown field token, malformed incarnation UUID, …).
    #[error("content identity for recording {0} is malformed: {1}")]
    Malformed(Uuid, String),
    /// The expected identity does not match the stored state — a different
    /// incarnation or a generation that has moved on. The holder of the
    /// expectation is stale and must re-read, never overwrite.
    #[error(
        "content identity mismatch for recording {recording_id} field {field}: \
         expected incarnation {expected_incarnation} generation {expected_generation}, \
         stored incarnation {stored_incarnation} generation {stored_generation}"
    )]
    Mismatch {
        recording_id: Uuid,
        field: &'static str,
        expected_incarnation: Uuid,
        expected_generation: i64,
        stored_incarnation: Uuid,
        stored_generation: i64,
    },
    /// Advancing would overflow the checked integer generation range.
    #[error(
        "content identity generation overflow for recording {0} field {1}: \
         refusing to wrap; the store needs operator attention"
    )]
    Overflow(Uuid, &'static str),
}

/// Type-only name of a stored SQLite value — used in Malformed errors so
/// corruption diagnostics never echo stored content.
fn stored_type_name(value: &rusqlite::types::Value) -> &'static str {
    match value {
        rusqlite::types::Value::Null => "null",
        rusqlite::types::Value::Integer(_) => "integer",
        rusqlite::types::Value::Real(_) => "real",
        rusqlite::types::Value::Text(_) => "text",
        rusqlite::types::Value::Blob(_) => "blob",
    }
}

/// Repository for durable local content identity. Stateless
/// associated-function style matching the crate's other repos.
pub struct ContentIdentityRepo;

/// The number of seeded fields — kept beside the repo so tests can pin the
/// "all seven, even NULL" rule.
pub const IDENTITY_FIELD_COUNT: usize = ContentField::ALL.len();

impl ContentIdentityRepo {
    /// Coherent read of a recording's complete identity state.
    ///
    /// Missing identity rows are [`ContentIdentityError::Missing`] — never
    /// lazily seeded here. The read happens on the caller's connection; a
    /// caller inside an open transaction sees that transaction's coherent
    /// state.
    pub fn snapshot(conn: &Connection, recording_id: &Uuid) -> DbResult<ContentIdentitySnapshot> {
        let id_str = recording_id.to_string();
        let incarnation_value: rusqlite::types::Value = conn
            .query_row(
                "SELECT incarnation FROM recording_content_identity WHERE recording_id = ?1",
                [&id_str],
                |row| row.get(0),
            )
            .map_err(|e| match e {
                rusqlite::Error::QueryReturnedNoRows => {
                    crate::DbError::Identity(ContentIdentityError::Missing(*recording_id))
                }
                other => crate::DbError::Sqlite(other),
            })?;
        let incarnation: String = match incarnation_value {
            rusqlite::types::Value::Text(s) => s,
            other => {
                return Err(crate::DbError::Identity(ContentIdentityError::Malformed(
                    *recording_id,
                    format!(
                        "incarnation is not text (stored {})",
                        stored_type_name(&other)
                    ),
                )));
            }
        };
        let incarnation: Uuid = Uuid::parse_str(&incarnation).map_err(|e| {
            crate::DbError::Identity(ContentIdentityError::Malformed(
                *recording_id,
                format!("incarnation is not a UUID: {e}"),
            ))
        })?;

        let mut stmt = conn.prepare(
            "SELECT field, generation FROM recording_field_mutations
             WHERE recording_id = ?1",
        )?;
        let rows: Vec<(String, rusqlite::types::Value)> = stmt
            .query_map([&id_str], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;

        let mut fields: Vec<FieldMutationIdentity> = Vec::with_capacity(IDENTITY_FIELD_COUNT);
        for (field_str, generation_value) in rows {
            let field = ContentField::from_str_exact(&field_str).ok_or_else(|| {
                crate::DbError::Identity(ContentIdentityError::Malformed(
                    *recording_id,
                    format!("unknown field token {field_str:?} in identity rows"),
                ))
            })?;
            // Typed read: a generation stored as TEXT/REAL/blob is type
            // corruption and fails closed.
            let generation = match generation_value {
                rusqlite::types::Value::Integer(i) => i,
                other => {
                    return Err(crate::DbError::Identity(ContentIdentityError::Malformed(
                        *recording_id,
                        format!(
                            "generation for {field_str} is not an integer (stored {})",
                            stored_type_name(&other)
                        ),
                    )));
                }
            };
            if generation < 0 {
                return Err(crate::DbError::Identity(ContentIdentityError::Malformed(
                    *recording_id,
                    format!("generation for {field_str} is negative ({generation})"),
                )));
            }
            fields.push(FieldMutationIdentity {
                recording_id: *recording_id,
                incarnation,
                field,
                generation,
            });
        }

        if fields.len() != IDENTITY_FIELD_COUNT {
            return Err(crate::DbError::Identity(ContentIdentityError::Malformed(
                *recording_id,
                format!(
                    "expected {IDENTITY_FIELD_COUNT} seeded fields, found {}",
                    fields.len()
                ),
            )));
        }
        // Stable order regardless of physical row order.
        fields.sort_by_key(|f| f.field.as_str());
        Ok(ContentIdentitySnapshot {
            recording_id: *recording_id,
            incarnation,
            fields,
        })
    }

    /// Seed identity rows for a freshly inserted recording: a NEW
    /// incarnation UUIDv4 plus all seven fields at generation 0 — even
    /// when the content columns are NULL/empty.
    ///
    /// Runs inside the CALLER's transaction/savepoint (the connection may
    /// be an open transaction; this never BEGINs). Refuses to seed a
    /// recording that already has identity rows (constraint error), and
    /// refuses a recording row that does not exist (FK error with
    /// `foreign_keys=ON`).
    pub fn initialize_recording_in_tx(
        conn: &Connection,
        recording_id: &Uuid,
    ) -> DbResult<FieldMutationIdentity> {
        let incarnation = Uuid::new_v4();
        conn.execute(
            "INSERT INTO recording_content_identity (recording_id, incarnation)
             VALUES (?1, ?2)",
            rusqlite::params![recording_id.to_string(), incarnation.to_string()],
        )?;
        let mut stmt = conn.prepare(
            "INSERT INTO recording_field_mutations (recording_id, field, generation)
             VALUES (?1, ?2, 0)",
        )?;
        for field in ContentField::ALL {
            stmt.execute(rusqlite::params![recording_id.to_string(), field.as_str()])?;
        }
        Ok(FieldMutationIdentity {
            recording_id: *recording_id,
            incarnation,
            // The caller gets the zero-generation identity of any one field
            // chosen explicitly; use transcript as the canonical marker.
            field: ContentField::Transcript,
            generation: 0,
        })
    }

    /// Standalone wrapper around [`Self::initialize_recording_in_tx`] for
    /// call sites that are NOT already inside a transaction: opens its own
    /// IMMEDIATE transaction and commits it.
    pub fn initialize_recording(conn: &Connection, recording_id: &Uuid) -> DbResult<()> {
        let tx = crate::unchecked_transaction_immediate(conn)?;
        Self::initialize_recording_in_tx(&tx, recording_id)?;
        tx.commit()?;
        Ok(())
    }

    /// Advance one logical field's generation by exactly one, inside the
    /// CALLER's transaction — the same transaction that writes the content
    /// and its LWW revision, so the three land together or not at all.
    ///
    /// Each call is ONE accepted semantic mutation of the target: distinct
    /// accepted same-value actions advance, as do A→B→A returns and
    /// clears/removals. The generation is read with a typed integer read
    /// and advanced with a checked add: type corruption and overflow fail
    /// closed, never wrap. A missing identity row fails closed — there is
    /// no lazy seeding on the mutation path.
    pub fn advance_in_tx(
        conn: &Connection,
        recording_id: &Uuid,
        field: ContentField,
    ) -> DbResult<FieldMutationIdentity> {
        let id_str = recording_id.to_string();
        let (incarnation_value, generation_value): (
            rusqlite::types::Value,
            rusqlite::types::Value,
        ) = conn
            .query_row(
                "SELECT i.incarnation, m.generation
                 FROM recording_field_mutations m
                 JOIN recording_content_identity i ON i.recording_id = m.recording_id
                 WHERE m.recording_id = ?1 AND m.field = ?2",
                rusqlite::params![id_str, field.as_str()],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .map_err(|e| match e {
                rusqlite::Error::QueryReturnedNoRows => {
                    // Distinguish "no identity at all" from "identity but
                    // this field row is gone" for a actionable error.
                    let has_identity: bool = conn
                        .query_row(
                            "SELECT EXISTS(SELECT 1 FROM recording_content_identity WHERE recording_id = ?1)",
                            [&id_str],
                            |r| r.get(0),
                        )
                        .unwrap_or(false);
                    let err = if has_identity {
                        ContentIdentityError::Malformed(
                            *recording_id,
                            format!(
                                "identity rows exist but field {:?} has no mutation row",
                                field.as_str()
                            ),
                        )
                    } else {
                        ContentIdentityError::Missing(*recording_id)
                    };
                    crate::DbError::Identity(err)
                }
                other => crate::DbError::Sqlite(other),
            })?;

        let incarnation_str: String = match incarnation_value {
            rusqlite::types::Value::Text(s) => s,
            other => {
                return Err(crate::DbError::Identity(ContentIdentityError::Malformed(
                    *recording_id,
                    format!(
                        "incarnation is not text (stored {})",
                        stored_type_name(&other)
                    ),
                )));
            }
        };
        let incarnation = Uuid::parse_str(&incarnation_str).map_err(|e| {
            crate::DbError::Identity(ContentIdentityError::Malformed(
                *recording_id,
                format!("incarnation is not a UUID: {e}"),
            ))
        })?;
        let generation = match generation_value {
            rusqlite::types::Value::Integer(i) => i,
            other => {
                return Err(crate::DbError::Identity(ContentIdentityError::Malformed(
                    *recording_id,
                    format!(
                        "generation for {} is not an integer (stored {})",
                        field.as_str(),
                        stored_type_name(&other)
                    ),
                )));
            }
        };
        if generation < 0 {
            return Err(crate::DbError::Identity(ContentIdentityError::Malformed(
                *recording_id,
                format!(
                    "generation for {} is negative ({generation})",
                    field.as_str()
                ),
            )));
        }
        let next = generation.checked_add(1).ok_or_else(|| {
            crate::DbError::Identity(ContentIdentityError::Overflow(
                *recording_id,
                field.as_str(),
            ))
        })?;

        let rows = conn.execute(
            "UPDATE recording_field_mutations
             SET generation = ?3
             WHERE recording_id = ?1 AND field = ?2 AND generation = ?4",
            rusqlite::params![id_str, field.as_str(), next, generation],
        )?;
        if rows == 0 {
            // The guarded update missed: the row vanished or moved between
            // the read and the write inside this same transaction — the
            // identity state is incoherent, fail closed.
            return Err(crate::DbError::Identity(ContentIdentityError::Malformed(
                *recording_id,
                format!(
                    "guarded generation update for {} matched 0 rows",
                    field.as_str()
                ),
            )));
        }

        Ok(FieldMutationIdentity {
            recording_id: *recording_id,
            incarnation,
            field,
            generation: next,
        })
    }

    /// Verify an EXPECTED identity against the stored state, inside the
    /// caller's transaction.
    ///
    /// The incarnation and the field's generation must match EXACTLY. A
    /// different incarnation (the row was purged and reinserted) or a
    /// generation that has moved on is a typed
    /// [`ContentIdentityError::Mismatch`]; absent/corrupt rows are
    /// Missing/Malformed. Callers treat Mismatch as "my expectation is
    /// stale — re-read and reconcile", never as license to overwrite.
    pub fn verify_in_tx(
        conn: &Connection,
        expected: &FieldMutationIdentity,
    ) -> DbResult<FieldMutationIdentity> {
        let snapshot = Self::snapshot(conn, &expected.recording_id)?;
        let stored = snapshot
            .fields
            .iter()
            .find(|f| f.field == expected.field)
            .ok_or_else(|| {
                crate::DbError::Identity(ContentIdentityError::Malformed(
                    expected.recording_id,
                    format!(
                        "no mutation row for field {:?} in a complete snapshot",
                        expected.field.as_str()
                    ),
                ))
            })?;
        if stored.incarnation != expected.incarnation || stored.generation != expected.generation {
            return Err(crate::DbError::Identity(ContentIdentityError::Mismatch {
                recording_id: expected.recording_id,
                field: expected.field.as_str(),
                expected_incarnation: expected.incarnation,
                expected_generation: expected.generation,
                stored_incarnation: stored.incarnation,
                stored_generation: stored.generation,
            }));
        }
        Ok(*stored)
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
             VALUES (?1, ?2, ?3, 0, '[]', '{\"status\":\"pending\"}', '2026-11-09T00:00:00+00:00', '{}')",
            rusqlite::params![id.to_string(), format!("{id}.wav"), format!("/tmp/{id}.wav")],
        )
        .unwrap();
        id
    }

    #[test]
    fn initialize_seeds_all_seven_fields_at_generation_zero() {
        let conn = migrated();
        let id = seed_recording(&conn);
        ContentIdentityRepo::initialize_recording_in_tx(&conn, &id).unwrap();
        let snap = ContentIdentityRepo::snapshot(&conn, &id).unwrap();
        assert_eq!(snap.fields.len(), 7);
        for f in &snap.fields {
            assert_eq!(f.generation, 0, "{} starts at 0", f.field.as_str());
            assert_eq!(f.incarnation, snap.incarnation);
        }
        // All seven vocabulary members present exactly once.
        let mut names: Vec<&str> = snap.fields.iter().map(|f| f.field.as_str()).collect();
        names.sort();
        assert_eq!(
            names,
            vec![
                "chat",
                "letter",
                "peer_discussion",
                "referral",
                "soap_note",
                "synopsis",
                "transcript"
            ]
        );
    }

    #[test]
    fn reinsert_with_same_uuid_gets_a_distinct_incarnation() {
        let conn = migrated();
        conn.execute_batch("PRAGMA foreign_keys=ON").unwrap();
        let id = seed_recording(&conn);
        let first = ContentIdentityRepo::initialize_recording_in_tx(&conn, &id)
            .unwrap()
            .incarnation;
        // Advance one field so the old generation state is non-trivial.
        ContentIdentityRepo::advance_in_tx(&conn, &id, ContentField::SoapNote).unwrap();
        // Hard-purge the row: identity cascades away with it.
        conn.execute("DELETE FROM recordings WHERE id = ?1", [&id.to_string()])
            .unwrap();
        assert!(ContentIdentityRepo::snapshot(&conn, &id).is_err());
        // Reinsert the SAME recording UUID — the new incarnation must be
        // fresh, and every generation restarts at 0.
        conn.execute(
            "INSERT INTO recordings (id, filename, audio_path, duration_seconds, tags,
                processing_status, created_at, metadata)
             VALUES (?1, ?2, ?3, 0, '[]', '{\"status\":\"pending\"}', '2026-11-09T00:00:00+00:00', '{}')",
            rusqlite::params![id.to_string(), format!("{id}.wav"), format!("/tmp/{id}.wav")],
        )
        .unwrap();
        let second = ContentIdentityRepo::initialize_recording_in_tx(&conn, &id)
            .unwrap()
            .incarnation;
        assert_ne!(first, second, "reinsert must never reuse an incarnation");
        let snap = ContentIdentityRepo::snapshot(&conn, &id).unwrap();
        assert_eq!(snap.incarnation, second);
        assert!(snap.fields.iter().all(|f| f.generation == 0));
    }

    #[test]
    fn advance_is_checked_and_counted() {
        let conn = migrated();
        let id = seed_recording(&conn);
        ContentIdentityRepo::initialize_recording_in_tx(&conn, &id).unwrap();
        for expected in 1..=3 {
            let ident =
                ContentIdentityRepo::advance_in_tx(&conn, &id, ContentField::Transcript).unwrap();
            assert_eq!(ident.generation, expected);
        }
        // Sibling untouched.
        let snap = ContentIdentityRepo::snapshot(&conn, &id).unwrap();
        let soap = snap
            .fields
            .iter()
            .find(|f| f.field == ContentField::SoapNote)
            .unwrap();
        assert_eq!(soap.generation, 0);
    }

    #[test]
    fn advance_refuses_overflow_without_wrapping() {
        let conn = migrated();
        let id = seed_recording(&conn);
        ContentIdentityRepo::initialize_recording_in_tx(&conn, &id).unwrap();
        conn.execute(
            "UPDATE recording_field_mutations SET generation = ?3
             WHERE recording_id = ?1 AND field = ?2",
            rusqlite::params![id.to_string(), "transcript", i64::MAX],
        )
        .unwrap();
        let err =
            ContentIdentityRepo::advance_in_tx(&conn, &id, ContentField::Transcript).unwrap_err();
        assert!(
            err.to_string().contains("overflow"),
            "overflow must be the named failure: {err}"
        );
        // No wrap: still i64::MAX.
        let snap = ContentIdentityRepo::snapshot(&conn, &id).unwrap();
        let t = snap
            .fields
            .iter()
            .find(|f| f.field == ContentField::Transcript)
            .unwrap();
        assert_eq!(t.generation, i64::MAX);
    }

    #[test]
    fn type_corrupted_generation_fails_closed() {
        let conn = migrated();
        let id = seed_recording(&conn);
        ContentIdentityRepo::initialize_recording_in_tx(&conn, &id).unwrap();
        conn.execute(
            "UPDATE recording_field_mutations SET generation = 'corrupt'
             WHERE recording_id = ?1 AND field = ?2",
            rusqlite::params![id.to_string(), "letter"],
        )
        .unwrap();
        let err = ContentIdentityRepo::advance_in_tx(&conn, &id, ContentField::Letter).unwrap_err();
        assert!(
            err.to_string().contains("malformed"),
            "type corruption must be the named failure: {err}"
        );
        assert!(ContentIdentityRepo::snapshot(&conn, &id).is_err());
    }

    #[test]
    fn missing_identity_never_lazily_seeds_on_advance() {
        let conn = migrated();
        let id = seed_recording(&conn);
        let err = ContentIdentityRepo::advance_in_tx(&conn, &id, ContentField::Chat).unwrap_err();
        assert!(
            err.to_string().contains("missing"),
            "advance on an unseeded recording must fail closed: {err}"
        );
        // And it did not silently create rows.
        let n: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM recording_content_identity WHERE recording_id = ?1",
                [&id.to_string()],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(n, 0);
    }

    #[test]
    fn verify_distinguishes_mismatch_from_missing_and_malformed() {
        let conn = migrated();
        let id = seed_recording(&conn);
        // Missing.
        let expected = FieldMutationIdentity {
            recording_id: id,
            incarnation: Uuid::new_v4(),
            field: ContentField::Transcript,
            generation: 0,
        };
        let err = ContentIdentityRepo::verify_in_tx(&conn, &expected).unwrap_err();
        assert!(err.to_string().contains("missing"), "{err}");

        ContentIdentityRepo::initialize_recording_in_tx(&conn, &id).unwrap();
        let snap = ContentIdentityRepo::snapshot(&conn, &id).unwrap();
        let good = snap.fields[0];
        assert!(ContentIdentityRepo::verify_in_tx(&conn, &good).is_ok());

        // Stale generation → typed mismatch naming both sides.
        ContentIdentityRepo::advance_in_tx(&conn, &id, good.field).unwrap();
        let err = ContentIdentityRepo::verify_in_tx(&conn, &good).unwrap_err();
        assert!(err.to_string().contains("mismatch"), "{err}");

        // Foreign incarnation → mismatch, never adoption.
        let foreign = FieldMutationIdentity {
            incarnation: Uuid::new_v4(),
            ..good
        };
        let err = ContentIdentityRepo::verify_in_tx(&conn, &foreign).unwrap_err();
        assert!(err.to_string().contains("mismatch"), "{err}");
    }

    #[test]
    fn generation_decimal_string_is_lossless() {
        let ident = FieldMutationIdentity {
            recording_id: Uuid::new_v4(),
            incarnation: Uuid::new_v4(),
            field: ContentField::Synopsis,
            generation: 9_007_199_254_740_993, // 2^53 + 1: not a JS number
        };
        assert_eq!(ident.generation_decimal_string(), "9007199254740993");
    }
}
