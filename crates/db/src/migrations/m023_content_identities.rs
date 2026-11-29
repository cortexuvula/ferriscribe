use rusqlite::Connection;

use crate::DbResult;

/// Migration 23 (Stage14 E1a, selected-edit-contract §2): durable local
/// content-identity tables.
///
/// Two linked tables inside the already-encrypted clinical DB (see
/// [`crate::content_identity`] for the typed repository):
///
/// - `recording_content_identity`: one row per EXISTING recording row
///   (Active AND Trash), each seeded with a FRESH UUIDv4 incarnation —
///   generated independently of the recording UUID, wall clock, audio
///   generation and text value. A later reinsert of the same recording
///   UUID goes through the runtime insert path, which mints another fresh
///   incarnation; a historical token can never be revived.
/// - `recording_field_mutations`: all seven closed-vocabulary fields per
///   recording, each seeded at generation 0 — including NULL/empty
///   columns — advanced only by accepted semantic mutations thereafter.
///
/// The whole migration (both CREATEs and the backfill) runs inside the
/// migration engine's transaction: a failed backfill rolls back the
/// tables AND the version history row, leaving the store at 22.
pub fn up(conn: &Connection) -> DbResult<()> {
    conn.execute_batch(
        "CREATE TABLE recording_content_identity (
            recording_id  TEXT NOT NULL PRIMARY KEY
                         REFERENCES recordings(id) ON DELETE CASCADE,
            incarnation   TEXT NOT NULL UNIQUE,
            created_at    TEXT NOT NULL DEFAULT (datetime('now'))
        );

        CREATE TABLE recording_field_mutations (
            recording_id  TEXT NOT NULL
                         REFERENCES recording_content_identity(recording_id)
                         ON DELETE CASCADE,
            field         TEXT NOT NULL
                         CHECK (field IN ('transcript','soap_note','referral',
                                          'letter','peer_discussion','chat',
                                          'synopsis')),
            generation    INTEGER NOT NULL CHECK (generation >= 0),
            PRIMARY KEY (recording_id, field)
        );

        CREATE INDEX idx_recording_field_mutations_field
            ON recording_field_mutations(field);",
    )?;

    // Backfill EVERY existing row — Active and Trash alike. Soft-deleted
    // rows keep their identity so a later restore resumes a coherent
    // identity state; identity dies with the row only on hard purge.
    let mut stmt = conn.prepare("SELECT id FROM recordings")?;
    let ids: Vec<String> = stmt
        .query_map([], |row| row.get(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    drop(stmt);

    let mut identity_stmt = conn.prepare(
        "INSERT INTO recording_content_identity (recording_id, incarnation)
         VALUES (?1, ?2)",
    )?;
    let mut field_stmt = conn.prepare(
        "INSERT INTO recording_field_mutations (recording_id, field, generation)
         VALUES (?1, ?2, 0)",
    )?;
    for id in ids {
        let incarnation = uuid::Uuid::new_v4().to_string();
        identity_stmt.execute(rusqlite::params![id, incarnation])?;
        for field in crate::content_identity::ContentField::ALL {
            field_stmt.execute(rusqlite::params![id, field.as_str()])?;
        }
    }
    Ok(())
}
