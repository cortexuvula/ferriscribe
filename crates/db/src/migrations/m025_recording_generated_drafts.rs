use rusqlite::Connection;

use crate::DbResult;

/// Migration 25 (Stage17 E2, selected-e2-runtime-contract §2): encrypted
/// conflict-draft storage for generated output that conflicts with
/// concurrent clinician edits.
///
/// The table lives inside the already-encrypted clinical DB — there is
/// no plaintext side store (no `persist_orphaned_transcript`, no
/// localStorage, no settings fallback). Rows are linked to the recording
/// row via `ON DELETE CASCADE` so every hard-purge API removes drafts
/// atomically with the recording.
///
/// `job_id` is UNIQUE: the same producer execution attempt is idempotent
/// on replay. Distinct regeneration runs mint distinct `job_id`s and
/// retain distinct draft rows (they never overwrite per doc_type).
///
/// Soft-delete (Trash) retains draft rows, hides them from normal
/// review/apply, and reveals them on restore — matching the edit-receipt
/// lifecycle.
pub fn up(conn: &Connection) -> DbResult<()> {
    conn.execute_batch(
        "CREATE TABLE recording_generated_drafts (
            draft_id                  TEXT NOT NULL PRIMARY KEY,
            job_id                    TEXT NOT NULL UNIQUE,
            recording_id              TEXT NOT NULL
                                      REFERENCES recordings(id) ON DELETE CASCADE,
            incarnation               TEXT NOT NULL,
            field                     TEXT NOT NULL
                                      CHECK (field IN ('transcript','soap_note','referral',
                                                       'letter','peer_discussion','synopsis')),
            doc_type                  TEXT NOT NULL,
            body                      TEXT NOT NULL,
            bound_metadata_json       TEXT NOT NULL,
            captured_target_generation INTEGER NOT NULL CHECK (captured_target_generation >= 0),
            captured_inputs_json      TEXT NOT NULL,
            observed_target_generation INTEGER NOT NULL CHECK (observed_target_generation >= 0),
            provider_name             TEXT NOT NULL,
            model_name                TEXT NOT NULL,
            conflict_reason           TEXT NOT NULL
                                      CHECK (conflict_reason IN ('target_modified_since_start',
                                                                 'input_modified_since_start',
                                                                 'frontier_dirty_or_uncertain')),
            lifecycle_state           TEXT NOT NULL
                                      CHECK (lifecycle_state IN ('unapplied', 'applied', 'dismissed')),
            created_at                TEXT NOT NULL,
            resolved_at               TEXT NULL,
            applied_operation_id      TEXT NULL,
            applied_result_generation INTEGER NULL
                                      CHECK (applied_result_generation IS NULL
                                             OR applied_result_generation >= 0)
        );

        CREATE INDEX idx_recording_generated_drafts_recording
            ON recording_generated_drafts(recording_id, field, lifecycle_state, created_at);",
    )?;
    Ok(())
}
