//! Audio loading, hallucination detection, stage-progress emission,
//! and failure-bookkeeping for [`super::inner`].

use std::sync::Arc;

use chrono::Utc;
use medical_core::error::{AppError, AppResult};
use medical_core::types::recording::ProcessingStatus;
use medical_core::types::stt::AudioData;
use tauri::Emitter;

// Single source of truth for post-decode transcript transforms — lives in
// `medical_processing::transcript_post` so the production pipeline and the
// local eval harness can never drift apart.
#[cfg(test)]
#[allow(unused_imports)]
pub(super) use medical_processing::transcript_post::collapse_repetition_loops;
pub(crate) use medical_processing::transcript_post::{
    filter_cross_segment_repetitions, filter_segment_repetitions, is_repeated_phrase_hallucination,
};
pub(super) use medical_processing::transcript_post::{
    format_transcript_with_speakers, is_cohere_transcript,
};

/// Scoped per-recording transcription stage event payload (`"transcription-stage"`),
/// emitted alongside backward-compatible `"transcription-progress"` strings so
/// the frontend can display granular stages per recording.
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct TranscriptionStageEvent<'a> {
    pub recording_id: &'a str,
    pub stage: &'a str,
}

/// Emit both the legacy `"transcription-progress"` bare string and the scoped
/// `"transcription-stage"` JSON payload `{ recordingId, stage }`.
pub(super) fn emit_transcription_stage<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    recording_id: &str,
    stage: &str,
) {
    let _ = app.emit("transcription-progress", stage);
    emit_transcription_stage_only(app, recording_id, stage);
}

/// Emit ONLY the scoped `"transcription-stage"` JSON payload (for granular
/// intermediate stages such as `"refining"`, `"correcting"`, `"saving"`).
pub(super) fn emit_transcription_stage_only<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    recording_id: &str,
    stage: &str,
) {
    let _ = app.emit(
        "transcription-stage",
        TranscriptionStageEvent {
            recording_id,
            stage,
        },
    );
}

/// Compute the divisor used to normalize integer WAV samples to `[-1.0, 1.0]`.
///
/// Returns an error for `bits_per_sample == 0` or values > 32, which would
/// trigger a shift-overflow panic in `1 << (bps - 1)` on debug builds and
/// undefined behavior in release. Such a WAV is malformed; reject it rather
/// than crash the app.
fn compute_int_max_val(bits_per_sample: u16) -> AppResult<f32> {
    if bits_per_sample == 0 || bits_per_sample > 32 {
        return Err(AppError::processing(format!(
            "Corrupt WAV: bits_per_sample is {bits_per_sample} (must be 1-32)"
        )));
    }
    Ok((1u64 << (bits_per_sample - 1)) as f32)
}

/// Open a recording WAV file for reading, transparently decrypting it if
/// it's encrypted at rest.
///
/// Shared by `load_wav_to_audio_data` (transcription) and
/// `compute_audio_levels` (audio-level check). Returns a `WavReader` backed
/// by an in-memory buffer.
///
/// Reads the file **once** into memory, then branches on the in-memory
/// bytes via `decrypt_bytes`. This eliminates a TOCTOU race where the
/// background encryption task's atomic rename could land between
/// `decrypt_file`'s internal read and the `NotEncrypted` fallback's
/// second `std::fs::read` — which would cause hound to see encrypted
/// bytes (FE1 magic) instead of the RIFF header it expects.
pub(crate) fn open_recording_wav(
    path: &std::path::Path,
) -> Result<hound::WavReader<std::io::Cursor<Vec<u8>>>, AppError> {
    open_recording_wav_checked(path, false, None)
}

/// Open a recording WAV file with optional finalized-ciphertext verification
/// (#23): when `require_encrypted` is true (artifact lifecycle is `FINALIZED`),
/// plaintext fallback is refused and `expected_ciphertext_sha256` (if known)
/// is checked before decryption.
pub(crate) fn open_recording_wav_checked(
    path: &std::path::Path,
    require_encrypted: bool,
    expected_ciphertext_sha256: Option<&str>,
) -> Result<hound::WavReader<std::io::Cursor<Vec<u8>>>, AppError> {
    use medical_security::file_crypto::{FileCryptoError, decrypt_bytes};

    let raw_bytes = medical_security::secure_fs::read_file_nofollow(path)
        .map_err(|e| AppError::processing(format!("Failed to read WAV file: {e}")))?;

    if require_encrypted && let Some(expected_sha) = expected_ciphertext_sha256 {
        use sha2::Digest;
        let actual_sha = hex::encode(sha2::Sha256::digest(&raw_bytes));
        if !actual_sha.eq_ignore_ascii_case(expected_sha) {
            return Err(AppError::processing(
                "Finalized audio integrity verification failed: ciphertext digest mismatch",
            ));
        }
    }

    let wav_bytes: Vec<u8> = match decrypt_bytes(&raw_bytes) {
        Ok(plaintext) => plaintext,
        Err(FileCryptoError::NotEncrypted) if !require_encrypted => raw_bytes,
        Err(FileCryptoError::NotEncrypted) => {
            return Err(AppError::processing(
                "Refusing plaintext fallback for finalized encrypted audio artifact",
            ));
        }
        Err(e) => {
            return Err(AppError::processing(format!(
                "Failed to decrypt recording: {e}"
            )));
        }
    };

    // A writer that never finalized its header (crash/force-quit mid-capture,
    // or a stop that skipped finalize) leaves the data-chunk length at 0
    // while real audio follows. hound opens such a file FINE (0 samples is a
    // valid parse), so the error-path salvage below never fires and the
    // pipeline reads no samples. Detect and repair it proactively.
    if wav_has_unfinalized_zero_data_chunk(&wav_bytes)
        && let Some(fixed) = salvage_partial_wav(&wav_bytes)
    {
        tracing::warn!(
            original_len = wav_bytes.len(),
            salvaged_len = fixed.len(),
            "WAV data chunk length was 0 (unfinalized header); salvaged whole frames"
        );
        return hound::WavReader::new(std::io::Cursor::new(fixed))
            .map_err(|e| AppError::processing(format!("Failed to open WAV: {e}")));
    }

    // Validate the header on a borrowing cursor FIRST so the happy path
    // never duplicates the buffer — the unconditional `wav_bytes.clone()`
    // this replaces doubled peak memory for every transcription (a 1-hour
    // 48 kHz stereo float capture is ~1.4 GB). hound's open reads only the
    // chunk headers, so the second, owned parse below is cheap; only the
    // salvage path allocates (it builds a patched copy anyway).
    if let Err(first_err) = hound::WavReader::new(std::io::Cursor::new(wav_bytes.as_slice())) {
        // hound is strict: a data-chunk length that isn't a whole
        // number of frames, or that extends past the actual bytes,
        // hard-fails the whole pipeline. Real files hit both cases —
        // crash/force-quit mid-recording truncates the WAV after the
        // header was flushed, and plenty of imported/streamed WAVs
        // carry slightly-off lengths that every mainstream decoder
        // (whisper.cpp included) tolerates. Salvage what's actually
        // there: clamp the data chunk to whole frames present in the
        // file, patch the header, and retry once.
        return match salvage_partial_wav(&wav_bytes) {
            Some(fixed) => {
                tracing::warn!(
                    original_len = wav_bytes.len(),
                    salvaged_len = fixed.len(),
                    "WAV failed strict parse; salvaged whole frames from partial data chunk"
                );
                hound::WavReader::new(std::io::Cursor::new(fixed))
                    .map_err(|e| AppError::processing(format!("Failed to open WAV: {e}")))
            }
            None => Err(AppError::processing(format!(
                "Failed to open WAV: {first_err}"
            ))),
        };
    }

    hound::WavReader::new(std::io::Cursor::new(wav_bytes))
        .map_err(|e| AppError::processing(format!("Failed to open WAV: {e}")))
}

/// Detect a WAV whose `data` chunk declares length 0 but is followed by real
/// audio bytes — the signature of a writer that never finalized its header
/// (crash/force-quit mid-capture, or a stop that skipped finalize). hound
/// opens such a file fine (0 samples is a valid parse), so callers must
/// detect this proactively rather than relying on a parse error.
///
/// PHI-safe: operates on raw bytes; callers log lengths only.
fn wav_has_unfinalized_zero_data_chunk(bytes: &[u8]) -> bool {
    const RIFF: &[u8; 4] = b"RIFF";
    const WAVE: &[u8; 4] = b"WAVE";
    const DATA: &[u8; 4] = b"data";

    if bytes.len() < 12 || &bytes[0..4] != RIFF || &bytes[8..12] != WAVE {
        return false;
    }

    let mut pos = 12usize;
    while pos + 8 <= bytes.len() {
        let id = &bytes[pos..pos + 4];
        let len = u32::from_le_bytes([
            bytes[pos + 4],
            bytes[pos + 5],
            bytes[pos + 6],
            bytes[pos + 7],
        ]) as usize;
        if id == DATA {
            // Declared length 0 but bytes follow the data header => unfinalized.
            return len == 0 && bytes.len() > pos + 8;
        }
        let Some(advance) = len
            .checked_add(8)
            .and_then(|a| a.checked_add(len & 1))
            .filter(|a| *a > 0)
        else {
            return false;
        };
        let Some(next) = pos.checked_add(advance) else {
            return false;
        };
        pos = next;
    }
    false
}

/// Best-effort repair of a RIFF/WAVE byte blob whose `data` chunk length is
/// unusable as-is (not frame-aligned, or extending beyond the bytes we
/// actually have). Returns a patched copy with the data chunk clamped to
/// whole frames and the RIFF/data size fields rewritten, or `None` when the
/// input doesn't look like a patchable RIFF/WAVE (bad magic, no fmt/data
/// chunks, or a fmt chunk we can't read the frame size from).
///
/// PHI-safe: operates on and returns raw bytes; callers log lengths only.
fn salvage_partial_wav(bytes: &[u8]) -> Option<Vec<u8>> {
    const RIFF: &[u8; 4] = b"RIFF";
    const WAVE: &[u8; 4] = b"WAVE";
    const FMT: &[u8; 4] = b"fmt ";
    const DATA: &[u8; 4] = b"data";

    if bytes.len() < 12 || &bytes[0..4] != RIFF || &bytes[8..12] != WAVE {
        return None;
    }

    // Walk the chunk list: find `fmt ` (frame size) and `data` (start +
    // declared length).
    let mut pos = 12usize;
    let mut frame_bytes: Option<usize> = None;
    let mut data_start: Option<usize> = None;
    let mut data_declared: Option<usize> = None;
    while pos + 8 <= bytes.len() {
        let id = &bytes[pos..pos + 4];
        let len = u32::from_le_bytes([
            bytes[pos + 4],
            bytes[pos + 5],
            bytes[pos + 6],
            bytes[pos + 7],
        ]) as usize;
        let body = pos + 8;
        if id == FMT && frame_bytes.is_none() && len >= 16 && body + 16 <= bytes.len() {
            // fmt payload: channels at +2 (u16), bits per sample at +14 (u16).
            let channels = u16::from_le_bytes([bytes[body + 2], bytes[body + 3]]) as usize;
            let bits = u16::from_le_bytes([bytes[body + 14], bytes[body + 15]]) as usize;
            if channels > 0 && bits > 0 && bits.is_multiple_of(8) {
                frame_bytes = Some(channels * (bits / 8));
            }
        } else if id == DATA && data_start.is_none() {
            data_start = Some(body);
            data_declared = Some(len);
            // Keep walking only to find fmt if it trails data (unusual but
            // legal); stop if we run past the file.
        }
        // Chunks are word-aligned: odd lengths carry a pad byte.
        let advance = len
            .checked_add(8)
            .and_then(|a| a.checked_add(len & 1))
            .filter(|a| *a > 0)?;
        pos = pos.checked_add(advance)?;
        if frame_bytes.is_some() && data_start.is_some() {
            break;
        }
    }

    let (Some(frame), Some(start), Some(declared)) = (frame_bytes, data_start, data_declared)
    else {
        return None;
    };
    let available = bytes.len().saturating_sub(start);
    // A declared length of 0 is NOT "already fine" - it means the writer's
    // finalize() never back-patched the header (crash/force-quit mid-capture
    // or a stop that skipped finalize), so the data chunk header claims zero
    // samples while real audio follows. hound trusts that 0 and reads no
    // samples. When the declared length is a lie (0), trust the bytes that
    // are actually present instead.
    let usable = if declared == 0 {
        available
    } else {
        declared.min(available)
    };
    // Clamp to a whole-frame boundary. Trailing partial-frame bytes carry
    // no usable audio.
    let clamped = usable / frame * frame;
    if clamped == declared && declared <= available && declared != 0 {
        return None; // data chunk was already fine - nothing to salvage
    }

    let mut out = bytes[..start + clamped].to_vec();
    patch_riff_lengths(&mut out, start, clamped)?;
    Some(out)
}

/// Rewrite a salvaged blob's data-chunk length and RIFF size fields. Both
/// are u32 — use checked conversions: a >4 GiB salvaged extent cannot be
/// represented, and a wrapping `as u32` would silently patch a tiny/bogus
/// length into the header. Refuses (None) loudly — lengths only, PHI-safe.
fn patch_riff_lengths(out: &mut [u8], start: usize, clamped: usize) -> Option<()> {
    let (Some(data_len), Some(riff_size)) = (
        u32::try_from(clamped).ok(),
        u32::try_from(out.len().saturating_sub(8)).ok(),
    ) else {
        tracing::warn!(
            salvaged_len = clamped,
            total_len = out.len(),
            "WAV salvage refused: length fields exceed the u32 RIFF limit"
        );
        return None;
    };
    out[start - 4..start].copy_from_slice(&data_len.to_le_bytes());
    out[4..8].copy_from_slice(&riff_size.to_le_bytes());
    Some(())
}

/// Load a WAV file from disk and convert it into `AudioData` (f32 PCM).
///
/// Handles both encrypted recordings (the default since at-rest encryption
/// shipped) and legacy plaintext WAVs — `file_crypto::decrypt_file` returns
/// `NotEncrypted` for the latter, in which case we read the file directly.
///
/// `pub(crate)` so the Translate tab's utterance capture
/// (`commands::translation`) can reuse it for its temp WAVs.
pub(crate) fn load_wav_to_audio_data(path: &std::path::Path) -> Result<AudioData, AppError> {
    load_wav_to_audio_data_checked(path, false, None)
}

/// Load a recording WAV file with optional finalized-ciphertext verification
/// (#23 / R2-4): when `require_encrypted` is true (artifact lifecycle is
/// `FINALIZED`), plaintext fallback is refused and `expected_ciphertext_sha256`
/// is verified before decryption.
pub(crate) fn load_wav_to_audio_data_checked(
    path: &std::path::Path,
    require_encrypted: bool,
    expected_ciphertext_sha256: Option<&str>,
) -> Result<AudioData, AppError> {
    let reader = open_recording_wav_checked(path, require_encrypted, expected_ciphertext_sha256)?;
    let spec = reader.spec();

    let samples: Vec<f32> = match spec.sample_format {
        hound::SampleFormat::Float => reader
            .into_samples::<f32>()
            .map(|res| res.map(|s| if s.is_finite() { s } else { 0.0 }))
            .collect::<Result<Vec<f32>, _>>()
            .map_err(|e| AppError::processing(format!("Corrupt WAV sample data: {e}")))?,
        hound::SampleFormat::Int => {
            let max_val = compute_int_max_val(spec.bits_per_sample)?;
            reader
                .into_samples::<i32>()
                .collect::<Result<Vec<i32>, _>>()
                .map_err(|e| AppError::processing(format!("Corrupt WAV sample data: {e}")))?
                .into_iter()
                .map(|s| s as f32 / max_val)
                .collect()
        }
    };

    Ok(AudioData {
        samples,
        sample_rate: spec.sample_rate,
        channels: spec.channels,
    })
}

/// Recover `processing_status` after a pre-publish failure or cancellation
/// (#9.6 + #9.7).
///
/// Runs inside a single `IMMEDIATE` transaction:
/// - Only transitions active (`deleted_at IS NULL`) rows that are currently in
///   `Processing` (`processing_status LIKE '%"status":"processing"%'`), so a
///   concurrently `Completed` row is never overwritten with `Failed`.
/// - When a non-empty persisted `transcript` already exists on the row (e.g.
///   a failed or cancelled re-transcription), restores `Completed` instead of
///   clobbering it with `Failed`.
/// - Otherwise writes `Failed { error: err_msg, retry_count: 0 }`.
/// - Bumps `updated_at` and upserts the `"processing_status"` LWW revision in
///   the same transaction so paired sync stays consistent.
/// - Logs only PHI-safe error categories and SQLite codes (never `%e`).
pub(super) async fn mark_recording_failed_db_only(
    db: &Arc<medical_db::Database>,
    recording: medical_core::types::recording::Recording,
    err_msg: String,
) {
    let failed_json = match serde_json::to_string(&ProcessingStatus::Failed {
        error: err_msg,
        retry_count: 0,
    }) {
        Ok(json) => json,
        Err(_) => {
            tracing::warn!(
                error_kind = "serde_serialize",
                recording_id = %recording.id,
                "could not serialize Failed status; recording stays Processing"
            );
            return;
        }
    };
    let recording_id = recording.id;
    let db = Arc::clone(db);
    let _ = tokio::task::spawn_blocking(move || {
        let conn = match db.conn() {
            Ok(c) => c,
            Err(e) => {
                tracing::warn!(
                    error_kind = crate::phi_safe_log::db_error_kind(&e),
                    sqlite_extended_code = crate::phi_safe_log::db_error_sqlite_code(&e),
                    recording_id = %recording_id,
                    "failed to open DB while updating recording status after transcription failure"
                );
                return;
            }
        };
        if let Err(e) =
            recover_processing_status_on_failure_in_db(&conn, &recording_id, &failed_json)
        {
            tracing::warn!(
                error_kind = crate::phi_safe_log::db_error_kind(&e),
                sqlite_extended_code = crate::phi_safe_log::db_error_sqlite_code(&e),
                recording_id = %recording_id,
                "failed to update recording processing_status in DB"
            );
        }
    })
    .await;
}

/// Core `IMMEDIATE` transaction for [`mark_recording_failed_db_only`].
fn recover_processing_status_on_failure_in_db(
    conn: &rusqlite::Connection,
    recording_id: &uuid::Uuid,
    failed_json: &str,
) -> medical_db::DbResult<bool> {
    let id_str = recording_id.to_string();
    let tx = medical_db::unchecked_transaction_immediate(conn)?;

    let existing_transcript: Option<Option<String>> = match tx.query_row(
        "SELECT transcript FROM recordings
          WHERE id = ?1 AND deleted_at IS NULL
            AND processing_status LIKE '%\"status\":\"processing\"%'",
        [&id_str],
        |r| r.get(0),
    ) {
        Ok(val) => Some(val),
        Err(rusqlite::Error::QueryReturnedNoRows) => None,
        Err(e) => return Err(medical_db::DbError::Sqlite(e)),
    };

    let Some(transcript_opt) = existing_transcript else {
        let _ = tx.rollback();
        return Ok(false);
    };

    let now = Utc::now();
    let now_rfc3339 = now.to_rfc3339();
    let has_persisted_transcript = transcript_opt
        .as_deref()
        .is_some_and(|t| !t.trim().is_empty());

    let completed_json;
    let next_status = if has_persisted_transcript {
        completed_json = serde_json::to_string(&ProcessingStatus::Completed { completed_at: now })
            .map_err(|e| medical_db::DbError::Migration(e.to_string()))?;
        completed_json.as_str()
    } else {
        failed_json
    };

    let affected = tx.execute(
        "UPDATE recordings SET processing_status = ?1, updated_at = ?2
          WHERE id = ?3 AND deleted_at IS NULL
            AND processing_status LIKE '%\"status\":\"processing\"%'",
        rusqlite::params![next_status, &now_rfc3339, &id_str],
    )?;
    if affected != 1 {
        let _ = tx.rollback();
        return Ok(false);
    }

    medical_db::content_sync::ContentSyncRepo::upsert_revision(
        &tx,
        recording_id,
        "processing_status",
        &now_rfc3339,
        None,
    )?;
    tx.commit()?;
    Ok(true)
}

/// Mark a recording as `Failed` (or restore `Completed` when a persisted
/// transcript already exists), persist the status, and emit
/// `transcription-progress` + `transcription-stage: "failed"` so the frontend
/// spinner clears.
///
/// Returns the error message unchanged so callers can
/// `return Err(mark_recording_failed(...).await);`.
pub(super) async fn mark_recording_failed(
    app: &tauri::AppHandle,
    db: &Arc<medical_db::Database>,
    recording: medical_core::types::recording::Recording,
    err_msg: String,
) -> String {
    let recording_id = recording.id.to_string();
    mark_recording_failed_db_only(db, recording, err_msg.clone()).await;
    // Emit failure is non-fatal: at worst the frontend spinner stays visible until the next state change.
    emit_transcription_stage(app, &recording_id, "failed");
    err_msg
}

#[cfg(test)]
mod tests {
    use super::*;

    use chrono::Utc;
    use medical_core::types::recording::{ProcessingStatus, Recording};
    use medical_db::Database;
    use medical_db::recordings::RecordingsRepo;
    use std::path::PathBuf;
    use std::sync::Arc;

    fn mk_recording() -> Recording {
        let mut rec = Recording::new("t.wav", PathBuf::from("/tmp/nope.wav"));
        rec.status = ProcessingStatus::Processing {
            started_at: Utc::now(),
        };
        rec
    }

    #[tokio::test]
    async fn mark_recording_failed_updates_status_to_failed() {
        let db = Arc::new(Database::open_in_memory().expect("open in-memory db"));
        let rec = mk_recording();
        let id = rec.id;
        {
            let conn = db.conn().expect("conn");
            RecordingsRepo::insert(&conn, &rec).expect("insert");
        }

        mark_recording_failed_db_only(&db, rec, "boom".to_string()).await;

        let conn = db.conn().expect("conn");
        let loaded = RecordingsRepo::get_by_id(&conn, &id).expect("get");
        match loaded.status {
            ProcessingStatus::Failed { error, retry_count } => {
                assert_eq!(error, "boom");
                assert_eq!(retry_count, 0);
            }
            other => panic!("expected Failed, got {:?}", other),
        }
    }

    /// Regression (generate-pipeline review 2026-09-04): the failure marker
    /// used to whole-row write the pre-STT snapshot, reverting any column
    /// another writer saved during the STT call. It must write ONLY the
    /// status — a concurrent patient-name edit survives.
    #[tokio::test]
    async fn mark_recording_failed_preserves_concurrent_column_edits() {
        let db = Arc::new(Database::open_in_memory().expect("open in-memory db"));
        let stale_snapshot = mk_recording();
        let id = stale_snapshot.id;
        {
            let conn = db.conn().expect("conn");
            RecordingsRepo::insert(&conn, &stale_snapshot).expect("insert");
        }

        // A concurrent writer renames the patient AFTER our snapshot was
        // taken (i.e. during the STT call our failure marker ends).
        {
            let conn = db.conn().expect("conn");
            let mut current = RecordingsRepo::get_by_id(&conn, &id).expect("get");
            current.patient_name = Some("Renamed During STT".to_string());
            RecordingsRepo::update(&conn, &current).expect("concurrent edit");
        }

        mark_recording_failed_db_only(&db, stale_snapshot, "boom".to_string()).await;

        let conn = db.conn().expect("conn");
        let loaded = RecordingsRepo::get_by_id(&conn, &id).expect("get");
        assert_eq!(
            loaded.patient_name.as_deref(),
            Some("Renamed During STT"),
            "concurrent edit must survive the failure marker: {:?}",
            loaded.patient_name
        );
        assert!(matches!(loaded.status, ProcessingStatus::Failed { .. }));
    }

    /// RETRANSCRIPTION BINDING, failure path (copy-gate contract
    /// 2026-09-13): a FAILED re-transcription must preserve the old
    /// evidence pair (transcript + transcript_format_version +
    /// diarization_fold_evidence) untouched. The failure marker writes
    /// ONLY the status column — so a recording that was blocked from Copy
    /// by a fold_possible verdict stays honestly blocked (the old
    /// transcript is still the saved one) and nothing about the failed
    /// attempt can authorise a copy.
    #[tokio::test]
    async fn mark_recording_failed_preserves_transcript_evidence_pair() {
        let db = Arc::new(Database::open_in_memory().expect("open in-memory db"));
        let mut rec = mk_recording();
        rec.id = uuid::Uuid::new_v4();
        let id = rec.id;
        rec.transcript = Some("Speaker 1: legacy folded text".to_string());
        rec.metadata = serde_json::json!({
            "diarization_outcome": "completed-with-unassigned",
            "diarization_fold_evidence": "fold_possible"
        });
        {
            let conn = db.conn().expect("conn");
            RecordingsRepo::insert(&conn, &rec).expect("insert");
        }

        mark_recording_failed_db_only(&db, rec, "re-transcription failed".to_string()).await;

        let conn = db.conn().expect("conn");
        let loaded = RecordingsRepo::get_by_id(&conn, &id).expect("get");
        // #9.6: a failed re-transcription on a recording that already has a
        // persisted transcript restores `Completed` instead of clobbering it
        // with `Failed`, while keeping the old transcript & fold evidence intact.
        assert!(
            matches!(loaded.status, ProcessingStatus::Completed { .. }),
            "expected Completed to be restored when transcript exists, got {:?}",
            loaded.status
        );
        assert_eq!(
            loaded.transcript.as_deref(),
            Some("Speaker 1: legacy folded text"),
            "failed re-transcription must not replace the old transcript"
        );
        let meta = loaded.metadata;
        assert_eq!(
            meta.get("diarization_fold_evidence"),
            Some(&serde_json::json!("fold_possible")),
            "old fold verdict must survive a failed re-transcription"
        );
        assert!(
            meta.get("transcript_format_version").is_none(),
            "no version stamp may appear without a new transcript actually being saved"
        );
    }

    #[test]
    fn unwrap_app_error_message_strips_prefix() {
        // AppError::Processing has a "Processing error: " display prefix — the helper
        // must return the raw inner string, not the Display output.
        let err = AppError::processing("Failed to open WAV: foo".to_string());
        assert_eq!(
            crate::commands::unwrap_app_error_message(err),
            "Failed to open WAV: foo"
        );
    }

    /// A small valid mono 16-bit WAV built with hound, for salvage tests.
    fn sample_wav_bytes() -> Vec<u8> {
        let spec = hound::WavSpec {
            channels: 2,
            sample_rate: 16_000,
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        };
        let mut cursor = std::io::Cursor::new(Vec::new());
        {
            let mut writer = hound::WavWriter::new(&mut cursor, spec).expect("writer");
            // Whole frames of stereo pairs.
            for i in 0..100 {
                writer.write_sample(i as i16).expect("l");
                writer.write_sample(i as i16).expect("r");
            }
            writer.finalize().expect("finalize");
        }
        cursor.into_inner()
    }

    // Crash mid-recording: the header's data-chunk length extends past the
    // bytes that actually landed. Strict hound rejects; salvage must clamp
    // to the whole frames present and the reader must accept the result.
    #[test]
    fn salvage_recovers_truncated_wav() {
        let full = sample_wav_bytes();
        // Chop 3 bytes off the end: 1 full frame (4 bytes) + partial lost.
        let truncated = full[..full.len() - 3].to_vec();

        let salvaged = salvage_partial_wav(&truncated).expect("must be salvageable");
        // Data chunk clamped down to whole frames: 99 full stereo frames.
        let reader =
            hound::WavReader::new(std::io::Cursor::new(salvaged)).expect("salvaged parses");
        assert_eq!(reader.duration(), 99, "one frame lost to truncation");
    }

    // Streamed/imported WAV: data-chunk length off by a couple bytes (not
    // frame-aligned) with extra bytes present. Salvage rounds down.
    #[test]
    fn salvage_rounds_non_frame_aligned_length_down() {
        let mut wav = sample_wav_bytes();
        // Append 2 stray bytes and patch the data length to include them
        // (declared odd-sized: exactly the "invalid data chunk length"
        // shape hound rejects).
        let data_start = find_data_chunk_start(&wav).expect("data chunk");
        let declared = u32::from_le_bytes([
            wav[data_start - 4],
            wav[data_start - 3],
            wav[data_start - 2],
            wav[data_start - 1],
        ]) as usize;
        let available = wav.len() - data_start;
        wav.extend_from_slice(&[0xAA, 0xBB]);
        let bad_len = (available + 2) as u32; // covers the strays, non-aligned
        wav[data_start - 4..data_start].copy_from_slice(&bad_len.to_le_bytes());

        let salvaged = salvage_partial_wav(&wav).expect("must be salvageable");
        let reader =
            hound::WavReader::new(std::io::Cursor::new(salvaged)).expect("salvaged parses");
        assert_eq!(
            reader.duration() as usize,
            declared / 4,
            "stray bytes dropped, all whole frames kept"
        );
    }

    #[test]
    fn salvage_leaves_valid_wav_alone() {
        let wav = sample_wav_bytes();
        assert!(
            salvage_partial_wav(&wav).is_none(),
            "a well-formed WAV must pass through untouched"
        );
    }

    // Crash/force-quit before finalize(): the data-chunk length field is
    // still 0 (the writer never back-patched it) but real audio follows.
    // hound trusts the 0 and reads no samples; salvage must clamp to the
    // whole frames actually present instead of treating 0 as "already fine".
    #[test]
    fn salvage_recovers_zero_length_data_chunk() {
        let mut wav = sample_wav_bytes();
        let data_start = find_data_chunk_start(&wav).expect("data chunk");
        // Zero out the declared data length (and RIFF size) as a writer that
        // never finalized would leave them.
        wav[data_start - 4..data_start].copy_from_slice(&0u32.to_le_bytes());
        wav[4..8].copy_from_slice(&0u32.to_le_bytes());

        let salvaged = salvage_partial_wav(&wav).expect("must be salvageable");
        let reader =
            hound::WavReader::new(std::io::Cursor::new(salvaged)).expect("salvaged parses");
        assert_eq!(
            reader.duration() as usize,
            100,
            "all whole frames recovered from a zero-length data chunk"
        );
    }

    #[test]
    fn detects_unfinalized_zero_data_chunk() {
        // A well-formed WAV is not flagged.
        let wav = sample_wav_bytes();
        assert!(!wav_has_unfinalized_zero_data_chunk(&wav));

        // Zero the data length (writer never finalized): flagged.
        let mut broken = sample_wav_bytes();
        let data_start = find_data_chunk_start(&broken).expect("data chunk");
        broken[data_start - 4..data_start].copy_from_slice(&0u32.to_le_bytes());
        assert!(wav_has_unfinalized_zero_data_chunk(&broken));

        // Non-RIFF garbage is not flagged.
        assert!(!wav_has_unfinalized_zero_data_chunk(b"not a wav"));
        assert!(!wav_has_unfinalized_zero_data_chunk(&[]));
    }

    #[test]
    fn salvage_rejects_non_riff_garbage() {
        assert!(salvage_partial_wav(b"not a wav at all").is_none());
        assert!(salvage_partial_wav(&[]).is_none());
    }

    /// Regression (2026-10-08 review): the patched length fields used
    /// wrapping `as u32` casts — a >4 GiB salvaged extent silently wrapped
    /// to a tiny/bogus length. The patch must REFUSE (None) instead.
    /// Pinned at the patch seam: driving `salvage_partial_wav` itself would
    /// require actually allocating a >4 GiB buffer.
    #[test]
    fn salvage_patch_refuses_extent_beyond_u32_instead_of_wrapping() {
        // Data length beyond u32::MAX (a >4 GiB data chunk) — refused,
        // where the old `as u32` cast wrapped to 0.
        let mut out = vec![0u8; 64];
        assert!(patch_riff_lengths(&mut out, 44, u32::MAX as usize + 1).is_none());

        // u32::MAX itself is the last representable value — accepted,
        // and written as the full LE field.
        let mut out = vec![0u8; 64];
        assert!(patch_riff_lengths(&mut out, 44, u32::MAX as usize).is_some());
        assert_eq!(&out[40..44], &u32::MAX.to_le_bytes());

        // A normal extent patches both LE fields correctly.
        let mut out = vec![0u8; 64];
        assert!(patch_riff_lengths(&mut out, 44, 20).is_some());
        assert_eq!(&out[40..44], &20u32.to_le_bytes(), "data chunk length");
        assert_eq!(&out[4..8], &56u32.to_le_bytes(), "RIFF size");
    }

    /// Locate the start of the `data` chunk body in a RIFF blob (test aid).
    fn find_data_chunk_start(bytes: &[u8]) -> Option<usize> {
        let mut pos = 12;
        while pos + 8 <= bytes.len() {
            if &bytes[pos..pos + 4] == b"data" {
                return Some(pos + 8);
            }
            let len = u32::from_le_bytes([
                bytes[pos + 4],
                bytes[pos + 5],
                bytes[pos + 6],
                bytes[pos + 7],
            ]) as usize;
            pos += 8 + len + (len & 1);
        }
        None
    }

    #[test]
    fn detects_thank_you_hallucination() {
        assert!(is_repeated_phrase_hallucination(
            "Thank you. Thank you. Thank you. Thank you."
        ));
    }

    #[test]
    fn detects_case_insensitive_repetition() {
        assert!(is_repeated_phrase_hallucination(
            "thank you. Thank You. THANK YOU."
        ));
    }

    #[test]
    fn rejects_varied_speech() {
        assert!(!is_repeated_phrase_hallucination(
            "The patient reports fatigue. Blood pressure is 140 over 90. Continue current medications."
        ));
    }

    #[test]
    fn rejects_short_transcript() {
        assert!(!is_repeated_phrase_hallucination("Thank you."));
        assert!(!is_repeated_phrase_hallucination("Thank you. Thank you."));
    }

    #[test]
    fn rejects_empty_transcript() {
        assert!(!is_repeated_phrase_hallucination(""));
        assert!(!is_repeated_phrase_hallucination("   "));
    }

    #[test]
    fn rejects_long_repeated_segments() {
        // Long repeated segments are probably real speech, not hallucination.
        let long = "a".repeat(100);
        let text = format!("{long}. {long}. {long}.");
        assert!(!is_repeated_phrase_hallucination(&text));
    }

    #[test]
    fn compute_int_max_val_rejects_zero_bits() {
        let err = compute_int_max_val(0).unwrap_err();
        let msg = format!("{err}");
        assert!(
            msg.to_lowercase().contains("bits_per_sample") || msg.contains("0"),
            "expected helpful error mentioning bits_per_sample or 0, got: {msg}"
        );
    }

    #[test]
    fn compute_int_max_val_handles_typical_widths() {
        // Common widths used by hound's Int sample format.
        assert_eq!(compute_int_max_val(8).unwrap(), 128.0);
        assert_eq!(compute_int_max_val(16).unwrap(), 32_768.0);
        assert_eq!(compute_int_max_val(24).unwrap(), 8_388_608.0);
        assert_eq!(compute_int_max_val(32).unwrap(), 2_147_483_648.0);
    }

    // ---- filter_cross_segment_repetitions tests ----

    use medical_core::types::stt::{Transcript, TranscriptSegment};

    fn seg(text: &str, start: f64) -> TranscriptSegment {
        TranscriptSegment {
            text: text.into(),
            start,
            end: start + 5.0,
            speaker: None,
            confidence: None,
        }
    }

    fn mk_transcript(segments: Vec<TranscriptSegment>) -> Transcript {
        let text = segments
            .iter()
            .map(|s| s.text.clone())
            .collect::<Vec<_>>()
            .join(" ");
        Transcript {
            text,
            segments,
            language: None,
            duration_seconds: None,
            provider: "test".into(),
            metadata: serde_json::Value::Null,
        }
    }

    #[test]
    fn remote_cohere_bypasses_both_whisper_repetition_filters() {
        let mut t = mk_transcript(vec![
            seg("yes yes yes yes yes yes", 0.0),
            seg("so", 1.0),
            seg("so", 2.0),
            seg("so", 3.0),
        ]);
        t.provider = "remote".into();
        t.metadata = serde_json::json!({"stt_engine":"cohere"});
        let before = t.text.clone();
        filter_segment_repetitions(&mut t);
        filter_cross_segment_repetitions(&mut t);
        assert_eq!(t.text, before);
        assert_eq!(t.segments.len(), 4);
    }

    #[test]
    fn filter_cross_segment_repetitions_strips_trailing_so_so_so() {
        // The exact user-reported bug: real conversation followed by 6× "so".
        let mut t = mk_transcript(vec![
            seg("you need some medication refills", 0.0),
            seg("which medications okay", 5.0),
            seg("you're still using that", 10.0),
            seg("so", 55.0),
            seg("so", 65.0),
            seg("so", 75.0),
            seg("so", 85.0),
            seg("so", 95.0),
            seg("so", 115.0),
        ]);
        filter_cross_segment_repetitions(&mut t);
        assert_eq!(t.segments.len(), 3, "should keep only the 3 real segments");
        assert!(
            !t.text.contains(" so "),
            "rebuilt text should not contain the dropped 'so'"
        );
        assert!(t.text.contains("medication"));
    }

    #[test]
    fn filter_cross_segment_repetitions_keeps_distinct_segments() {
        let mut t = mk_transcript(vec![
            seg("Patient reports headache", 0.0),
            seg("BP 120 over 80", 5.0),
            seg("Tension headache likely", 10.0),
        ]);
        filter_cross_segment_repetitions(&mut t);
        assert_eq!(t.segments.len(), 3, "distinct segments unchanged");
    }

    #[test]
    fn filter_cross_segment_repetitions_keeps_short_runs() {
        // 2 identical segments is below the 3+ threshold.
        let mut t = mk_transcript(vec![
            seg("okay", 0.0),
            seg("okay", 5.0),
            seg("next topic", 10.0),
        ]);
        filter_cross_segment_repetitions(&mut t);
        assert_eq!(t.segments.len(), 3, "runs < 3 are kept");
    }

    #[test]
    fn filter_cross_segment_repetitions_drops_long_repeated_phrases() {
        // The user-reported bug: a 10-word phrase repeated 3+ times.
        // Substantive (>= 3-word) repeated segments retain the first copy
        // (real speech before an echo loop) while dropping the duplicates (#7.2).
        let phrase = "I don't know if I was going to go through it";
        let mut t = mk_transcript(vec![
            seg("Patient came in today", 0.0),
            seg(phrase, 10.0),
            seg(phrase, 20.0),
            seg(phrase, 30.0),
        ]);
        filter_cross_segment_repetitions(&mut t);
        assert_eq!(
            t.segments.len(),
            2,
            "first copy of repeated long phrase should be retained, duplicates dropped"
        );
        assert!(t.text.contains("Patient came in today"));
        assert_eq!(t.segments[1].text, phrase);
        assert_eq!(t.text.matches(phrase).count(), 1);
    }

    /// #9.6: `mark_recording_failed_db_only` must never overwrite an already
    /// `Completed` recording with `Failed`, and must stamp the
    /// `"processing_status"` LWW revision whenever it does transition a row.
    #[tokio::test]
    async fn mark_recording_failed_does_not_overwrite_completed_and_stamps_lww_revision() {
        let db = Arc::new(Database::open_in_memory().expect("db"));

        // 1. Already-Completed row must stay Completed untouched.
        let mut completed_rec = Recording::new("done.wav", PathBuf::from("/tmp/done.wav"));
        completed_rec.status = ProcessingStatus::Completed {
            completed_at: Utc::now(),
        };
        let completed_id = completed_rec.id;
        {
            let conn = db.conn().unwrap();
            RecordingsRepo::insert(&conn, &completed_rec).unwrap();
        }
        mark_recording_failed_db_only(&db, completed_rec, "late failure".to_string()).await;
        {
            let conn = db.conn().unwrap();
            let loaded = RecordingsRepo::get_by_id(&conn, &completed_id).unwrap();
            assert!(
                matches!(loaded.status, ProcessingStatus::Completed { .. }),
                "Completed recording must never be overwritten with Failed: {:?}",
                loaded.status
            );
        }

        // 2. Processing row without transcript transitions to Failed AND stamps
        //    the `processing_status` LWW revision row.
        let processing_rec = mk_recording();
        let processing_id = processing_rec.id;
        {
            let conn = db.conn().unwrap();
            RecordingsRepo::insert(&conn, &processing_rec).unwrap();
        }
        mark_recording_failed_db_only(&db, processing_rec, "stt crash".to_string()).await;
        {
            let conn = db.conn().unwrap();
            let loaded = RecordingsRepo::get_by_id(&conn, &processing_id).unwrap();
            assert!(matches!(loaded.status, ProcessingStatus::Failed { .. }));
            let rev_count: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM recording_field_revisions
                     WHERE recording_id = ?1 AND field = 'processing_status'",
                    [processing_id.to_string()],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(
                rev_count, 1,
                "processing_status LWW revision must be stamped"
            );
        }
    }

    /// #9.7: `helpers.rs` production code must not log raw `error = %` / `error = ?`.
    #[test]
    fn helpers_avoids_raw_error_logging() {
        let src = include_str!("helpers.rs");
        let prod = &src[..src.find("#[cfg(test)]").expect("tests mod")];
        for banned in ["error = %", "error = ?", "err = %", "err = ?"] {
            assert!(
                !prod.contains(banned),
                "transcription/helpers.rs production code must not contain `{banned}`"
            );
        }
    }

    /// Contract 2: `emit_transcription_stage` emits BOTH legacy
    /// `"transcription-progress"` (string) and scoped `"transcription-stage"`
    /// (`{ recordingId, stage }`).
    #[test]
    fn emit_transcription_stage_emits_legacy_and_scoped_events() {
        use std::sync::Mutex;
        use tauri::Listener as _;

        let app = tauri::test::mock_app();
        let legacy: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let scoped: Arc<Mutex<Vec<serde_json::Value>>> = Arc::new(Mutex::new(Vec::new()));

        let l_clone = Arc::clone(&legacy);
        app.listen("transcription-progress", move |event| {
            let val: String = serde_json::from_str(event.payload()).expect("string payload");
            l_clone.lock().unwrap().push(val);
        });
        let s_clone = Arc::clone(&scoped);
        app.listen("transcription-stage", move |event| {
            let val: serde_json::Value =
                serde_json::from_str(event.payload()).expect("json payload");
            s_clone.lock().unwrap().push(val);
        });

        emit_transcription_stage(app.handle(), "rec-123", "transcribing");
        emit_transcription_stage_only(app.handle(), "rec-123", "refining");

        assert_eq!(*legacy.lock().unwrap(), vec!["transcribing"]);
        let scoped_events = scoped.lock().unwrap().clone();
        assert_eq!(scoped_events.len(), 2);
        assert_eq!(
            scoped_events[0],
            serde_json::json!({"recordingId": "rec-123", "stage": "transcribing"})
        );
        assert_eq!(
            scoped_events[1],
            serde_json::json!({"recordingId": "rec-123", "stage": "refining"})
        );
    }
}
