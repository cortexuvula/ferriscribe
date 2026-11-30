use rusqlite::Connection;

use crate::DbResult;

/// Migration 22 (Stage02 B1a, DB-safety plan 2026-11-05): local-only
/// audio evidence + durable capture reservations.
///
/// Two tables inside the already-encrypted clinical DB (see
/// [`crate::audio_artifacts`] for the typed repository):
///
/// - `audio_artifact_state`: one row per recording that has any KNOWN
///   audio obligation/placement/lifecycle evidence. A MISSING row means
///   UNKNOWN — never audio-free, never remote. Legacy rows are not
///   backfilled; absent evidence must not be inferred from the
///   filesystem, `synced_from` badges or upload queues.
/// - `audio_capture_reservations`: durable pending work declared by
///   new capture/import/mobile-receive BEFORE a file/row can become
///   visible to backup, so a closed-app sidecar can enumerate in-flight
///   work without opening a second initializer.
///
/// Both are strictly local-only state: they are excluded from sync wire
/// payloads (a versioned obligation/finalization declaration travels on
/// the `SyncRecording` envelope instead — see `content_sync.rs`).
pub fn up(conn: &Connection) -> DbResult<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS audio_artifact_state (
            recording_id      TEXT NOT NULL PRIMARY KEY,
            obligation        TEXT NOT NULL,
            placement         TEXT NOT NULL,
            lifecycle         TEXT NOT NULL,
            generation        TEXT NOT NULL UNIQUE,
            evidence_category TEXT NOT NULL,
            origin            TEXT,
            ciphertext_sha256 TEXT,
            ciphertext_len    INTEGER,
            updated_at        TEXT NOT NULL DEFAULT (datetime('now'))
        );

        CREATE TABLE IF NOT EXISTS audio_capture_reservations (
            generation        TEXT NOT NULL PRIMARY KEY,
            recording_id      TEXT NOT NULL,
            obligation        TEXT NOT NULL,
            placement         TEXT NOT NULL,
            lifecycle         TEXT NOT NULL,
            evidence_category TEXT NOT NULL,
            origin            TEXT,
            created_at        TEXT NOT NULL DEFAULT (datetime('now'))
        );

        CREATE INDEX IF NOT EXISTS idx_audio_capture_reservations_recording
            ON audio_capture_reservations(recording_id);",
    )?;
    Ok(())
}
