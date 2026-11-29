use rusqlite::Connection;

use crate::DbResult;

/// Migration 24 (Stage15 E1b, selected-e1-runtime-contract §3): durable
/// edit-operation receipts.
///
/// One row per FIRST successful commit of a backend edit operation (see
/// [`crate::content_edit`] for the typed repository). The table lives
/// inside the already-encrypted clinical DB — there is no plaintext
/// side store, no settings/localCache fallback.
///
/// Linkage: `recording_id` FK `recordings(id)` `ON DELETE CASCADE` —
/// soft-delete/restore RETAINS receipt history for the recording's
/// lifetime, and every hard purge removes the rows atomically with the
/// recording row (the selected E linkage; no separate cleanup queue).
/// `operation_id` is UNIQUE: one durable receipt per operation, ever.
///
/// No backfill: existing recordings legitimately own zero receipts.
/// Rows appear only through the reviewed coordinator path as operations
/// commit. The whole migration runs inside the migration engine's
/// transaction; a failure rolls back the table and the version row,
/// leaving the store at 23.
pub fn up(conn: &Connection) -> DbResult<()> {
    conn.execute_batch(
        "CREATE TABLE recording_edit_receipts (
            operation_id       TEXT NOT NULL PRIMARY KEY,
            app_epoch          TEXT NOT NULL,
            session_id         TEXT NOT NULL,
            recording_id       TEXT NOT NULL
                               REFERENCES recordings(id) ON DELETE CASCADE,
            incarnation        TEXT NOT NULL,
            field              TEXT NOT NULL
                               CHECK (field IN ('transcript','soap_note','referral',
                                                'letter','peer_discussion','chat',
                                                'synopsis')),
            sequence           INTEGER NOT NULL CHECK (sequence >= 1),
            value_digest       TEXT NOT NULL,
            expected_generation INTEGER NOT NULL CHECK (expected_generation >= 0),
            result_generation  INTEGER NOT NULL CHECK (result_generation >= 0),
            outcome            TEXT NOT NULL CHECK (outcome IN ('applied')),
            created_at         TEXT NOT NULL DEFAULT (datetime('now'))
        );

        CREATE INDEX idx_recording_edit_receipts_recording
            ON recording_edit_receipts(recording_id);
        CREATE INDEX idx_recording_edit_receipts_session
            ON recording_edit_receipts(session_id);",
    )?;
    Ok(())
}
