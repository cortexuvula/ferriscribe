//! Audio loading, hallucination detection, orphaned-transcript persistence,
//! and failure-bookkeeping for [`super::inner`].

use std::sync::Arc;

use medical_core::error::{AppError, AppResult};
use medical_core::types::recording::ProcessingStatus;
use medical_core::types::stt::AudioData;
use medical_db::recordings::RecordingsRepo;
use tauri::Emitter;

/// Detect the repeated-short-phrase pattern Whisper produces when fed silence
/// (classic: "Thank you. Thank you. Thank you. ...").
///
/// Conservative by design: requires at least 3 sentence-like segments that are
/// all identical (case-insensitive, whitespace-normalised) and short. Callers
/// should gate this on a known-silent source so legitimate short transcripts
/// aren't rejected.
pub(super) fn is_repeated_phrase_hallucination(text: &str) -> bool {
    let segments: Vec<String> = text
        .split(['.', '!', '?', '\n'])
        .map(|s| s.trim().to_lowercase())
        .filter(|s| !s.is_empty())
        .collect();
    if segments.len() < 3 {
        return false;
    }
    let first = &segments[0];
    // Long segments are almost never hallucinations — real speech is varied.
    if first.chars().count() > 80 {
        return false;
    }
    segments.iter().all(|s| s == first)
}

/// Collapse whisper.cpp repetition loops within a transcript segment.
///
/// Whisper sometimes produces loops like "okay okay okay all right all right
/// all right all right" within a single segment — a decoding pathology, not
/// real speech. This function detects when the segment's tokens repeat a
/// short sub-sequence (1-4 words) 3+ times and collapses the repetition to
/// a single instance.
///
/// Conservative: only collapses when the *entire* segment is dominated by
/// the repeated pattern (the repeated block covers > 60% of the segment).
/// A real sentence that happens to repeat a word ("the patient said the
/// patient said...") won't be touched because the surrounding words break
/// the pattern.
pub(super) fn collapse_repetition_loops(text: &str) -> String {
    let tokens: Vec<&str> = text.split_whitespace().collect();
    if tokens.len() < 6 {
        return text.to_string(); // too short to have a meaningful loop
    }

    // Try pattern lengths 1..=4 words.
    for pattern_len in 1..=4usize {
        if let Some(collapsed) = try_collapse_pattern(&tokens, pattern_len) {
            return collapsed;
        }
    }
    text.to_string()
}

/// If the tokens consist of a repeating `pattern_len`-word block (3+ times),
/// collapse to a single instance of that block.
fn try_collapse_pattern(tokens: &[&str], pattern_len: usize) -> Option<String> {
    if tokens.len() < pattern_len * 3 {
        return None;
    }
    let pattern: Vec<&str> = tokens[..pattern_len].to_vec();
    let pattern_lower: Vec<String> = pattern.iter().map(|t| t.to_lowercase()).collect();

    // Count how many consecutive repetitions of the pattern exist from the start.
    let mut reps = 1;
    let mut i = pattern_len;
    while i + pattern_len <= tokens.len() {
        let chunk_lower: Vec<String> = tokens[i..i + pattern_len]
            .iter()
            .map(|t| t.to_lowercase())
            .collect();
        if chunk_lower == pattern_lower {
            reps += 1;
            i += pattern_len;
        } else {
            break;
        }
    }

    if reps >= 3 && i == tokens.len() {
        // The entire segment is the pattern repeated — collapse to one.
        return Some(pattern.join(" "));
    }

    if reps >= 3 {
        // The repeated block covers the start; check if the remaining tokens
        // are short enough that the repetition dominates (> 60% of segment).
        let repeated_count = reps * pattern_len;
        if repeated_count as f64 / tokens.len() as f64 > 0.6 {
            let remaining = tokens[i..].join(" ");
            return Some(format!("{} {}", pattern.join(" "), remaining));
        }
    }

    None
}

/// Cohere verbatim output must bypass Whisper-specific cleanup and retries.
pub(super) fn is_cohere_transcript(transcript: &medical_core::types::stt::Transcript) -> bool {
    transcript.provider == "cohere-local"
        || (transcript.provider == "remote"
            && transcript
                .metadata
                .get("stt_engine")
                .and_then(|v| v.as_str())
                == Some("cohere"))
}

/// Apply repetition-loop collapse to each segment of a transcript, returning
/// a new transcript text. Called after whisper transcription but before
/// formatting/storage.
pub(super) fn filter_segment_repetitions(transcript: &mut medical_core::types::stt::Transcript) {
    if is_cohere_transcript(transcript) {
        return;
    }
    let mut changed = false;
    for seg in &mut transcript.segments {
        let original = &seg.text;
        let collapsed = collapse_repetition_loops(original);
        if collapsed != *original {
            tracing::warn!(
                original_len = original.len(),
                collapsed_len = collapsed.len(),
                "collapsed whisper repetition loop in segment"
            );
            seg.text = collapsed;
            changed = true;
        }
    }
    // Rebuild transcript.text if any segment was modified, so downstream
    // code (hallucination guard, formatting) sees consistent content.
    if changed {
        transcript.text = transcript
            .segments
            .iter()
            .map(|s| s.text.trim())
            .collect::<Vec<_>>()
            .join(" ");
    }
}

/// Drop runs of 3+ consecutive identical segments — whisper.cpp
/// repetition hallucinations. These occur when whisper's decoder gets
/// stuck in a high-probability loop during low-energy/noisy audio.
///
/// The original `MAX_WORDS = 5` limit was too restrictive — the real-world
/// patterns include long phrases ("I don't know if I was going to go
/// through it" = 10 words, "I see a counsellor once every two weeks"
/// = 9 words). Any segment text repeated 3+ times consecutively is a
/// hallucination, regardless of length.
///
/// After dropping, `transcript.text` is rebuilt from the surviving
/// segments so downstream code (hallucination guard, formatting) sees
/// accurate content.
pub(super) fn filter_cross_segment_repetitions(
    transcript: &mut medical_core::types::stt::Transcript,
) {
    if is_cohere_transcript(transcript) {
        return;
    }
    const MIN_RUN_LEN: usize = 3;

    let segments = &transcript.segments;
    if segments.len() < MIN_RUN_LEN {
        return;
    }

    // Identify runs of consecutive identical segments.
    let mut drop_indices: Vec<usize> = Vec::new();
    let mut i = 0;
    while i < segments.len() {
        let current_key = segments[i].text.trim().to_lowercase();
        if current_key.is_empty() {
            i += 1;
            continue;
        }
        // Count how many consecutive segments match (case-insensitive, trimmed).
        let run_end = i
            + 1
            + segments[i + 1..]
                .iter()
                .take_while(|s| s.text.trim().to_lowercase() == current_key)
                .count();
        let run_len = run_end - i;
        if run_len >= MIN_RUN_LEN {
            // PHI guard: log the length only — segment text is transcript
            // content and must never reach the persistent log.
            tracing::warn!(
                text_len = current_key.len(),
                run_len,
                "dropping cross-segment repetition (whisper hallucination)"
            );
            drop_indices.extend(i..run_end);
        }
        i = run_end;
    }

    if drop_indices.is_empty() {
        return;
    }

    // Retain only segments not in the drop set.
    let drop_set: std::collections::HashSet<usize> = drop_indices.into_iter().collect();
    transcript.segments = transcript
        .segments
        .iter()
        .enumerate()
        .filter(|(idx, _)| !drop_set.contains(idx))
        .map(|(_, seg)| seg.clone())
        .collect();

    // Rebuild the joined text so downstream guards see the filtered result.
    transcript.text = transcript
        .segments
        .iter()
        .map(|s| s.text.trim())
        .collect::<Vec<_>>()
        .join(" ");
}

/// Write an orphaned transcript (one whose DB persistence failed despite
/// successful transcription) to an **encrypted** file inside
/// `app_data_dir/orphaned_transcripts/`. Returns the full path so the
/// caller can log it for manual recovery.
///
/// Lives inside the app data directory (same PHI boundary as the DB itself);
/// avoids putting raw transcript text into the global tracing pipeline.
/// Encrypted with the same AES-256-GCM file key as audio recordings so the
/// plaintext never sits on disk. If encryption fails (keychain unavailable),
/// falls back to plaintext rather than losing the transcript entirely — the
/// caller logs the path either way.
#[allow(dead_code)]
pub(super) fn persist_orphaned_transcript(
    app_data_dir: &std::path::Path,
    recording_id: &uuid::Uuid,
    transcript: &str,
) -> std::io::Result<std::path::PathBuf> {
    let dir = app_data_dir.join("orphaned_transcripts");
    std::fs::create_dir_all(&dir)?;
    let path = dir.join(format!("{recording_id}.enc"));
    // Best-effort encryption: the transcript is a recovery artifact and
    // must not be lost, so fall back to plaintext if the keychain is down.
    match medical_security::file_crypto::encrypt_file(&path, transcript.as_bytes()) {
        Ok(()) => {}
        Err(medical_security::file_crypto::FileCryptoError::Keychain(_)) => {
            // No keychain — write plaintext .txt so the data isn't lost.
            let plain = dir.join(format!("{recording_id}.txt"));
            std::fs::write(&plain, transcript)?;
            return Ok(plain);
        }
        Err(e) => {
            return Err(std::io::Error::other(format!(
                "encrypt orphaned transcript: {e}"
            )));
        }
    }
    Ok(path)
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

/// Persist `Failed` status for a recording. Ignores DB errors — the caller is
/// already returning the original error, so a DB write failure here would only
/// obscure it. This is the testable half of `mark_recording_failed`.
///
/// Column-scoped persist: the caller's in-memory snapshot predates the
/// (possibly minutes-long) STT call, so a whole-row update would revert any
/// column another writer saved meanwhile (editor autosave, a concurrent
/// generator). Only the status column (plus the updated_at stamp) is written.
pub(super) async fn mark_recording_failed_db_only(
    db: &Arc<medical_db::Database>,
    recording: medical_core::types::recording::Recording,
    err_msg: String,
) {
    let status_json = match serde_json::to_string(&ProcessingStatus::Failed {
        error: err_msg,
        retry_count: 0,
    }) {
        Ok(json) => json,
        Err(e) => {
            tracing::warn!(error = %e, "could not serialize Failed status; recording stays Processing");
            return;
        }
    };
    let recording_id = recording.id;
    let db = Arc::clone(db);
    let _ = tokio::task::spawn_blocking(move || {
        if let Ok(conn) = db.conn()
            && let Err(e) = RecordingsRepo::persist_producer_update(
                &conn,
                &recording_id,
                &medical_db::recordings::ProducerPersist {
                    processing_status: Some(status_json),
                    ..Default::default()
                },
            )
        {
            // The failure-marker write itself failed. The recording will stay
            // stuck in `Processing` in the DB; surface this in the log so it's
            // debuggable instead of silently dropping the error.
            tracing::warn!(
                error = %e,
                rec = %recording_id,
                "failed to mark recording Failed in DB"
            );
        }
    })
    .await;
}

/// Mark a recording as `Failed`, persist the status, and emit
/// `transcription-progress: "failed"` so the frontend spinner clears.
///
/// Returns the error message unchanged so callers can
/// `return Err(mark_recording_failed(...).await);`.
pub(super) async fn mark_recording_failed(
    app: &tauri::AppHandle,
    db: &Arc<medical_db::Database>,
    recording: medical_core::types::recording::Recording,
    err_msg: String,
) -> String {
    mark_recording_failed_db_only(db, recording, err_msg.clone()).await;
    // Emit failure is non-fatal: at worst the frontend spinner stays visible until the next state change.
    let _ = app.emit("transcription-progress", "failed");
    err_msg
}

#[cfg(test)]
mod tests {
    use super::*;

    use chrono::Utc;
    use medical_core::types::recording::{ProcessingStatus, Recording};
    use medical_db::Database;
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
        assert!(matches!(loaded.status, ProcessingStatus::Failed { .. }));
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

    #[test]
    fn persist_orphaned_transcript_writes_file_in_subdir() {
        use std::fs;
        use uuid::Uuid;
        let tmp = tempfile::tempdir().expect("tempdir");
        let id = Uuid::new_v4();
        let transcript = "patient says hello";

        // Keychain isolation: the mock provider (fixed synthetic key) makes
        // the encrypt deterministic and keeps the test off the real OS
        // keychain; the fixture dir is a tempdir, pairing the synthetic
        // key with throwaway data.
        let _mock = crate::testutil::KeychainMockGuard::fixed_db_key([0xAAu8; 32]);
        let path = persist_orphaned_transcript(tmp.path(), &id, transcript).expect("persist");

        assert!(path.starts_with(tmp.path().join("orphaned_transcripts")));
        let fname = path.file_name().unwrap().to_string_lossy().into_owned();
        // With the mock provider installed encryption always succeeds, so
        // the artifact is the .enc form — the plaintext .txt fallback is a
        // production-only degradation path (no keychain available).
        let stem = fname
            .strip_suffix(".enc")
            .unwrap_or_else(|| panic!("expected encrypted .enc artifact, got: {fname}"));
        assert_eq!(stem, id.to_string());
        let bytes = fs::read(&path).expect("read");
        assert!(bytes.starts_with(medical_security::file_crypto::MAGIC));
        let decrypted =
            medical_security::file_crypto::decrypt_bytes(&bytes).expect("decryption roundtrip");
        assert_eq!(String::from_utf8(decrypted).unwrap(), transcript);
    }

    #[test]
    fn persist_orphaned_transcript_creates_subdir_if_missing() {
        use uuid::Uuid;
        let tmp = tempfile::tempdir().expect("tempdir");
        let id = Uuid::new_v4();

        // Subdir doesn't exist yet
        assert!(!tmp.path().join("orphaned_transcripts").exists());

        let _mock = crate::testutil::KeychainMockGuard::fixed_db_key([0xABu8; 32]);
        persist_orphaned_transcript(tmp.path(), &id, "x").expect("persist");

        assert!(tmp.path().join("orphaned_transcripts").is_dir());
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
        // The old MAX_WORDS=5 limit missed these; now any identical
        // segment repeated 3+ times is dropped.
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
            1,
            "repeated long phrases should be dropped"
        );
        assert!(t.text.contains("Patient came in today"));
    }
}
