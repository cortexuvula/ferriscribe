use std::io::Write;
use std::path::Path;
use std::sync::Arc;

use medical_core::error::{AppError, AppResult};
use medical_db::recordings::RecordingsRepo;
use medical_export::docx::DocxExporter;
use medical_export::fhir::{FhirExporter, PatientInfo, PractitionerInfo};
use medical_export::pdf::PdfExporter;
use uuid::Uuid;

use crate::state::AppState;

/// All three export commands do two slow things: a SQLite read and a CPU-heavy
/// render (PDF font layout / DOCX XML / FHIR serialization). Doing this on the
/// IPC thread stalls every other `invoke()` from the frontend. We offload both
/// to `spawn_blocking`, mirroring `commands/generation/helpers.rs:39`.
fn load_recording_blocking(
    db: &Arc<medical_db::Database>,
    recording_id: &str,
) -> AppResult<medical_core::types::recording::Recording> {
    let uuid = Uuid::parse_str(recording_id)
        .map_err(|e| AppError::Other(format!("invalid recording id: {e}")))?;
    let conn = db.conn()?;
    // Reject trashed recordings (#6-LOW-11): soft-deleted rows must not be
    // exported or read while eligible for permanent purge.
    RecordingsRepo::get_by_id_active(&conn, &uuid).map_err(AppError::from)
}

fn record_export_audit(db: &Arc<medical_db::Database>, recording_id: &Uuid, format: &str) {
    if let Ok(conn) = db.conn() {
        let _ = medical_db::audit::AuditRepo::append(
            &conn,
            medical_db::audit::actions::EXPORT_RUN,
            "user",
            &format!("recording/{recording_id}"),
            Some(&format!("format={format}")),
        );
    }
}

fn require_non_empty_content(content: Option<&str>, label: &str) -> AppResult<()> {
    match content {
        Some(text) if !text.trim().is_empty() => Ok(()),
        _ => Err(AppError::export(format!("Recording has no {label}"))),
    }
}

fn practitioner_from_db(db: &Arc<medical_db::Database>) -> PractitionerInfo {
    let specialty = db
        .conn()
        .ok()
        .and_then(|conn| medical_db::settings::SettingsRepo::load_config(&conn).ok())
        .and_then(|mut cfg| {
            cfg.migrate();
            cfg.specialty
        })
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    PractitionerInfo {
        specialty,
        ..PractitionerInfo::default()
    }
}

/// RAII guard that shreds (zero-overwrites + fsyncs) and unlinks a sibling
/// temporary PHI export file on drop unless disarmed after a successful atomic
/// rename. Ensures write errors, decode failures, early returns, or panics
/// never leave partial plaintext patient data recoverable on disk.
struct ShredTempFileGuard {
    path: std::path::PathBuf,
    armed: bool,
}

impl ShredTempFileGuard {
    fn new(path: std::path::PathBuf) -> Self {
        Self { path, armed: true }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for ShredTempFileGuard {
    fn drop(&mut self) {
        if self.armed
            && let Err(err) = medical_security::file_crypto::shred_and_unlink(&self.path)
            && err.kind() != std::io::ErrorKind::NotFound
        {
            tracing::debug!(
                error_kind = ?err.kind(),
                "shred_and_unlink failed for temporary export file; falling back to unlink"
            );
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

/// Atomically write a PHI export file to `dest` with owner-only (`0o600` on
/// Unix) permissions:
/// 1. Rejects directories and symlinks at `dest`, and requires a non-empty
///    parent directory.
/// 2. Exclusively creates a sibling temporary file (`create_new(true)`,
///    `0o600` on Unix) with a random UUID suffix.
/// 3. Arms a [`ShredTempFileGuard`] so any write error, decode error, rename
///    error, or panic shreds and unlinks the temporary file before returning.
/// 4. Flushes and syncs the file descriptor, closes the handle (required
///    before `rename` on Windows), and atomically renames onto `dest`.
/// 5. Disarms the shred guard only after `rename` succeeds.
fn write_export_file_atomic<F, E>(dest: &Path, make_err: E, write_fn: F) -> AppResult<()>
where
    F: FnOnce(&mut std::fs::File) -> AppResult<()>,
    E: Fn(String) -> AppError,
{
    match std::fs::symlink_metadata(dest) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(make_err("Export path must not be a symlink".to_string()));
            }
            if meta.is_dir() {
                return Err(make_err("Export path points to a directory".to_string()));
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => {
            return Err(make_err(format!("Failed to inspect export path: {e}")));
        }
    }

    let parent = dest
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or_else(|| make_err("Export path has no parent directory".to_string()))?;

    let dest_prefix = dest
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|s| !s.is_empty())
        .map(|s| {
            let mut end = s.len().min(64);
            while !s.is_char_boundary(end) {
                end -= 1;
            }
            &s[..end]
        })
        .unwrap_or("ferriscribe-export");
    let tmp_path = parent.join(format!(".{dest_prefix}.{}.tmp", Uuid::new_v4()));

    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }

    let file = opts
        .open(&tmp_path)
        .map_err(|e| make_err(format!("Failed to create temporary export file: {e}")))?;
    let mut guard = ShredTempFileGuard::new(tmp_path.clone());

    // Move `file` into an inner scope so the OS handle is always closed BEFORE
    // `std::fs::rename` (required on Windows) and BEFORE `guard` drops on any
    // error or panic unwind.
    let write_result = {
        let mut file = file;
        (|| -> AppResult<()> {
            write_fn(&mut file)?;
            file.flush()
                .map_err(|e| make_err(format!("Failed to flush export file: {e}")))?;
            medical_security::secure_fs::sync_file(&file)
                .map_err(|e| make_err(format!("Failed to sync export file: {e}")))?;
            Ok(())
        })()
    };
    write_result?;

    std::fs::rename(&tmp_path, dest)
        .map_err(|e| make_err(format!("Failed to finalize export file: {e}")))?;
    guard.disarm();
    Ok(())
}

/// Atomically write rendered export bytes to a validated destination path:
/// writes to a private sibling temp file (`create_new`, `0o600` on Unix),
/// fsyncs, then renames onto `dest` so a crash or failure never leaves a
/// truncated PHI document on disk (shredding the temp file on failure).
pub(crate) fn write_export_bytes_atomically(dest: &Path, bytes: &[u8]) -> AppResult<()> {
    write_export_file_atomic(dest, AppError::export, |file| {
        file.write_all(bytes)
            .map_err(|e| AppError::export(format!("Failed to write export file: {e}")))
    })
}

pub(crate) fn export_pdf_for_recording(
    recording: &medical_core::types::recording::Recording,
    export_type: &str,
) -> AppResult<Vec<u8>> {
    match export_type {
        "soap" => {
            require_non_empty_content(recording.soap_note.as_deref(), "SOAP note")?;
            PdfExporter::export_soap(recording)
                .map_err(|e| AppError::export_with_source(e.to_string(), e))
        }
        "referral" => {
            require_non_empty_content(recording.referral.as_deref(), "referral letter")?;
            PdfExporter::export_referral(recording)
                .map_err(|e| AppError::export_with_source(e.to_string(), e))
        }
        "letter" => {
            require_non_empty_content(recording.letter.as_deref(), "letter")?;
            PdfExporter::export_letter(recording)
                .map_err(|e| AppError::export_with_source(e.to_string(), e))
        }
        "synopsis" => {
            require_non_empty_content(medical_export::synopsis_text(recording), "synopsis")?;
            PdfExporter::export_synopsis(recording)
                .map_err(|e| AppError::export_with_source(e.to_string(), e))
        }
        "peer_discussion" => {
            require_non_empty_content(
                recording.peer_discussion.as_deref(),
                "peer discussion note",
            )?;
            PdfExporter::export_peer_discussion(recording)
                .map_err(|e| AppError::export_with_source(e.to_string(), e))
        }
        other => Err(AppError::export(format!("Unknown export type: {other}"))),
    }
}

pub(crate) fn export_docx_for_recording(
    recording: &medical_core::types::recording::Recording,
    export_type: &str,
) -> AppResult<Vec<u8>> {
    match export_type {
        "soap" => {
            require_non_empty_content(recording.soap_note.as_deref(), "SOAP note")?;
            DocxExporter::export_soap(recording)
                .map_err(|e| AppError::export_with_source(e.to_string(), e))
        }
        "referral" => {
            require_non_empty_content(recording.referral.as_deref(), "referral letter")?;
            DocxExporter::export_referral(recording)
                .map_err(|e| AppError::export_with_source(e.to_string(), e))
        }
        "letter" => {
            require_non_empty_content(recording.letter.as_deref(), "letter")?;
            DocxExporter::export_letter(recording)
                .map_err(|e| AppError::export_with_source(e.to_string(), e))
        }
        "synopsis" => {
            require_non_empty_content(medical_export::synopsis_text(recording), "synopsis")?;
            DocxExporter::export_synopsis(recording)
                .map_err(|e| AppError::export_with_source(e.to_string(), e))
        }
        "peer_discussion" => {
            require_non_empty_content(
                recording.peer_discussion.as_deref(),
                "peer discussion note",
            )?;
            DocxExporter::export_peer_discussion(recording)
                .map_err(|e| AppError::export_with_source(e.to_string(), e))
        }
        other => Err(AppError::export(format!("Unknown export type: {other}"))),
    }
}

pub(crate) fn export_fhir_for_recording(
    recording: &medical_core::types::recording::Recording,
    practitioner: PractitionerInfo,
) -> AppResult<Vec<u8>> {
    let patient = PatientInfo::from_recording(recording);
    FhirExporter::export_bundle(recording, patient, practitioner)
        .map_err(|e| AppError::export_with_source(e.to_string(), e))
}

#[tauri::command]
pub async fn export_pdf(
    state: tauri::State<'_, AppState>,
    recording_id: String,
    export_type: String,
    file_path: Option<String>,
) -> AppResult<Vec<u8>> {
    let validated_dest = match file_path.as_deref() {
        Some(path) => Some(crate::commands::validate_user_path(path)?),
        None => None,
    };
    let _export = validated_dest
        .as_ref()
        .map(|_| crate::commands::quit::track_file_export());
    let db = Arc::clone(&state.db);
    tokio::task::spawn_blocking(move || -> AppResult<Vec<u8>> {
        let recording = load_recording_blocking(&db, &recording_id)?;
        let bytes = export_pdf_for_recording(&recording, &export_type)?;
        let byte_count = bytes.len();
        let format_label = format!("pdf:{export_type}");
        if let Some(dest) = validated_dest.as_deref() {
            write_export_bytes_atomically(dest, &bytes)?;
            tracing::info!(
                recording_id = %recording.id,
                format = %format_label,
                bytes = byte_count,
                "document export saved"
            );
            record_export_audit(&db, &recording.id, &format_label);
            Ok(Vec::new())
        } else {
            tracing::info!(
                recording_id = %recording.id,
                format = %format_label,
                bytes = byte_count,
                "document export rendered"
            );
            record_export_audit(&db, &recording.id, &format_label);
            Ok(bytes)
        }
    })
    .await
    .map_err(|e| AppError::Other(format!("export task failed: {e}")))?
}

#[tauri::command]
pub async fn export_docx(
    state: tauri::State<'_, AppState>,
    recording_id: String,
    export_type: String,
    file_path: Option<String>,
) -> AppResult<Vec<u8>> {
    let validated_dest = match file_path.as_deref() {
        Some(path) => Some(crate::commands::validate_user_path(path)?),
        None => None,
    };
    let _export = validated_dest
        .as_ref()
        .map(|_| crate::commands::quit::track_file_export());
    let db = Arc::clone(&state.db);
    tokio::task::spawn_blocking(move || -> AppResult<Vec<u8>> {
        let recording = load_recording_blocking(&db, &recording_id)?;
        let bytes = export_docx_for_recording(&recording, &export_type)?;
        let byte_count = bytes.len();
        let format_label = format!("docx:{export_type}");
        if let Some(dest) = validated_dest.as_deref() {
            write_export_bytes_atomically(dest, &bytes)?;
            tracing::info!(
                recording_id = %recording.id,
                format = %format_label,
                bytes = byte_count,
                "document export saved"
            );
            record_export_audit(&db, &recording.id, &format_label);
            Ok(Vec::new())
        } else {
            tracing::info!(
                recording_id = %recording.id,
                format = %format_label,
                bytes = byte_count,
                "document export rendered"
            );
            record_export_audit(&db, &recording.id, &format_label);
            Ok(bytes)
        }
    })
    .await
    .map_err(|e| AppError::Other(format!("export task failed: {e}")))?
}

#[tauri::command]
pub async fn export_fhir(
    state: tauri::State<'_, AppState>,
    recording_id: String,
    file_path: Option<String>,
) -> AppResult<Vec<u8>> {
    let validated_dest = match file_path.as_deref() {
        Some(path) => Some(crate::commands::validate_user_path(path)?),
        None => None,
    };
    let _export = validated_dest
        .as_ref()
        .map(|_| crate::commands::quit::track_file_export());
    let db = Arc::clone(&state.db);
    tokio::task::spawn_blocking(move || -> AppResult<Vec<u8>> {
        let recording = load_recording_blocking(&db, &recording_id)?;
        let practitioner = practitioner_from_db(&db);
        let bytes = export_fhir_for_recording(&recording, practitioner)?;
        let byte_count = bytes.len();
        if let Some(dest) = validated_dest.as_deref() {
            write_export_bytes_atomically(dest, &bytes)?;
            tracing::info!(
                recording_id = %recording.id,
                format = "fhir",
                bytes = byte_count,
                "document export saved"
            );
            record_export_audit(&db, &recording.id, "fhir");
            Ok(Vec::new())
        } else {
            tracing::info!(
                recording_id = %recording.id,
                format = "fhir",
                bytes = byte_count,
                "document export rendered"
            );
            record_export_audit(&db, &recording.id, "fhir");
            Ok(bytes)
        }
    })
    .await
    .map_err(|e| AppError::Other(format!("export task failed: {e}")))?
}

/// Export the audio recording as a standard 16-bit PCM WAV file.
///
/// Decrypts the at-rest encrypted recording (FE1 format) and converts from
/// 32-bit float to 16-bit PCM — the universal WAV format readable by every
/// audio player, transcription tool, and medical software. The output is
/// ~4x smaller than the original float WAV.
#[tauri::command]
pub async fn export_audio(
    state: tauri::State<'_, AppState>,
    recording_id: String,
    file_path: String,
) -> AppResult<()> {
    let file_path = crate::commands::validate_user_path(&file_path)?;
    // Mark the write window: this export decrypts PHI audio to a private
    // sibling temporary WAV before atomically renaming it onto the user-chosen
    // path; coordinated quit uses `_exit` (skipping Drop shred cleanup), so it
    // refuses to terminate while this export runs (commands/quit.rs). RAII:
    // decrements on every exit path, including task panics.
    let _export = crate::commands::quit::track_file_export();
    let db = Arc::clone(&state.db);
    let data_dir = state.data_dir.clone();
    tokio::task::spawn_blocking(move || -> AppResult<()> {
        export_audio_guarded(
            &db,
            &data_dir,
            &recording_id,
            std::path::Path::new(&file_path),
        )
    })
    .await
    .map_err(|e| AppError::Other(format!("export task failed: {e}")))?
}

/// Blocking core of [`export_audio`]: acquires `ArtifactAccess::Capture` so
/// reading/decrypting the audio file can never race with `shred_and_unlink`
/// during a purge (#6-LOW-11), rejects trashed rows via `get_by_id_active`,
/// and exports to `file_path`.
pub(crate) fn export_audio_guarded(
    db: &Arc<medical_db::Database>,
    data_dir: &std::path::Path,
    recording_id: &str,
    file_path: &std::path::Path,
) -> AppResult<()> {
    let _capture_guard = medical_db::ownership::try_acquire_artifact_guard(
        data_dir,
        medical_db::ownership::ArtifactAccess::Capture,
    )
    .map_err(|e| match e {
        medical_db::ownership::ArtifactGuardError::Busy => AppError::audio(
            "Audio files are temporarily busy with maintenance — please try again in a moment."
                .to_string(),
        ),
        other => AppError::audio(format!("Cannot guard audio export: {other}")),
    })?;
    let recording = load_recording_blocking(db, recording_id)?;
    let (require_encrypted, expected_sha) = {
        let conn = db.conn()?;
        let state = medical_db::audio_artifacts::AudioArtifactsRepo::state(&conn, &recording.id)?;
        let finalized = state
            .as_ref()
            .is_some_and(|s| s.lifecycle == medical_db::audio_artifacts::AudioLifecycle::Finalized);
        let sha = state.and_then(|s| s.ciphertext_sha256);
        (finalized, sha)
    };
    let samples_written = write_pcm16_wav_export_checked(
        &recording,
        file_path,
        require_encrypted,
        expected_sha.as_deref(),
    )?;
    tracing::info!(
        recording_id = %recording.id,
        format = "audio",
        samples = samples_written,
        "audio export saved"
    );
    record_export_audit(db, &recording.id, "audio");
    Ok(())
}

/// Decode a recording's at-rest audio and re-encode it as a standard
/// 16-bit PCM WAV at `file_path`. The blocking half of `export_audio`,
/// extracted so the audio-decode path is unit-testable.
///
/// Opens via the SALVAGING `open_recording_wav` (not the raw-bytes
/// variant): a crash-recovered WAV whose data-chunk length was never
/// finalized is repaired on open, so the samples the transcription
/// pipeline sees are the samples exported — the raw reader saw a
/// 0-sample "valid" parse and exported a silent file with success
/// semantics.
#[cfg(test)]
pub(crate) fn write_pcm16_wav_export(
    recording: &medical_core::types::recording::Recording,
    file_path: &std::path::Path,
) -> AppResult<()> {
    write_pcm16_wav_export_checked(recording, file_path, false, None).map(|_| ())
}

fn write_pcm16_wav_export_checked(
    recording: &medical_core::types::recording::Recording,
    file_path: &std::path::Path,
    require_encrypted: bool,
    expected_ciphertext_sha256: Option<&str>,
) -> AppResult<u64> {
    // Decrypt the recording (enforcing finalized-ciphertext integrity when
    // FINALIZED, #23) + salvage unfinalized/truncated headers.
    let reader = crate::commands::transcription::helpers::open_recording_wav_checked(
        &recording.audio_path,
        require_encrypted,
        expected_ciphertext_sha256,
    )?;
    let spec = reader.spec();
    if spec.sample_format == hound::SampleFormat::Int
        && (spec.bits_per_sample == 0 || spec.bits_per_sample > 32)
    {
        return Err(AppError::audio(format!(
            "Unsupported WAV bits_per_sample={} (expected 1..=32)",
            spec.bits_per_sample
        )));
    }

    // Stream samples directly into a private sibling temp file (0o600 on Unix,
    // shredded + unlinked on any error or panic) and atomically rename onto
    // `file_path` after finalizing headers and syncing to disk.
    let out_spec = hound::WavSpec {
        channels: spec.channels,
        sample_rate: spec.sample_rate,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };

    let mut samples_written: u64 = 0;
    write_export_file_atomic(file_path, AppError::audio, |file| {
        let mut buf_writer = std::io::BufWriter::new(&mut *file);
        let mut writer = hound::WavWriter::new(&mut buf_writer, out_spec)
            .map_err(|e| AppError::audio(format!("Failed to initialize output WAV: {e}")))?;

        match spec.sample_format {
            hound::SampleFormat::Float => {
                for sample in reader.into_samples::<f32>() {
                    let v = sample.map_err(|e| {
                        AppError::audio(format!("Failed to decode WAV sample: {e}"))
                    })?;
                    let pcm = (v.clamp(-1.0, 1.0) * i16::MAX as f32) as i16;
                    writer
                        .write_sample(pcm)
                        .map_err(|e| AppError::audio(format!("WAV write: {e}")))?;
                    samples_written += 1;
                }
            }
            hound::SampleFormat::Int => {
                let scale = 1i64 << (spec.bits_per_sample - 1);
                for sample in reader.into_samples::<i32>() {
                    let v = sample.map_err(|e| {
                        AppError::audio(format!("Failed to decode WAV sample: {e}"))
                    })?;
                    let pcm = (v as i64 * i16::MAX as i64 / scale) as i16;
                    writer
                        .write_sample(pcm)
                        .map_err(|e| AppError::audio(format!("WAV write: {e}")))?;
                    samples_written += 1;
                }
            }
        }

        writer
            .finalize()
            .map_err(|e| AppError::audio(format!("WAV finalize: {e}")))?;
        buf_writer
            .flush()
            .map_err(|e| AppError::audio(format!("WAV flush: {e}")))?;
        Ok(())
    })?;

    Ok(samples_written)
}

#[cfg(test)]
mod tests {
    use super::*;
    use medical_core::types::recording::Recording;
    use std::path::PathBuf;

    /// A small valid stereo 16-bit WAV built with hound — the same fixture
    /// shape the salvage tests in `transcription/helpers.rs` use.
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
            for i in 0..100 {
                writer.write_sample(i as i16).expect("l");
                writer.write_sample(i as i16).expect("r");
            }
            writer.finalize().expect("finalize");
        }
        cursor.into_inner()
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

    /// Regression (2026-10-08 review): `export_audio` used the raw
    /// (non-salvaging) reader, so a crash-recovered WAV whose data-chunk
    /// length was never finalized — transcribable via the salvage —
    /// exported as a silent 0-sample WAV while reporting success.
    #[test]
    fn export_audio_salvages_unfinalized_zero_length_wav() {
        // Crash/force-quit before finalize(): the data-chunk length field
        // is still 0 but real audio follows (mirrors
        // salvage_recovers_zero_length_data_chunk's fixture).
        let mut wav = sample_wav_bytes();
        let data_start = find_data_chunk_start(&wav).expect("data chunk");
        wav[data_start - 4..data_start].copy_from_slice(&0u32.to_le_bytes());

        let tmp = tempfile::tempdir().expect("tempdir");
        let src = tmp.path().join("unfinalized.wav");
        std::fs::write(&src, &wav).expect("write plaintext legacy wav");

        let mut recording = Recording::new("visit.wav".to_string(), PathBuf::from("/tmp/x.wav"));
        recording.audio_path = src.clone();

        let out = tmp.path().join("exported.wav");
        write_pcm16_wav_export(&recording, &out).expect("export");

        let reader = hound::WavReader::open(&out).expect("exported wav parses");
        assert_eq!(
            reader.duration(),
            100,
            "all whole frames recovered — a 0-sample silent export means the salvage was skipped"
        );
    }

    /// Happy path: a well-formed WAV round-trips through the i16
    /// re-encoding with every frame intact.
    #[test]
    fn export_audio_converts_a_finalized_wav() {
        let wav = sample_wav_bytes();
        let tmp = tempfile::tempdir().expect("tempdir");
        let src = tmp.path().join("finalized.wav");
        std::fs::write(&src, &wav).expect("write");

        let mut recording = Recording::new("visit.wav".to_string(), PathBuf::from("/tmp/x.wav"));
        recording.audio_path = src;

        let out = tmp.path().join("exported.wav");
        write_pcm16_wav_export(&recording, &out).expect("export");

        let reader = hound::WavReader::open(&out).expect("exported wav parses");
        assert_eq!(reader.duration(), 100);
        assert_eq!(reader.spec().bits_per_sample, 16);
        assert_eq!(reader.spec().sample_format, hound::SampleFormat::Int);
    }

    /// #6-LOW-11: trashed recordings are rejected by `export_audio_guarded`
    /// and `load_recording_blocking`, and holding `ArtifactAccess::Mutation`
    /// blocks concurrent audio export rather than racing with `shred_and_unlink`.
    #[test]
    fn export_audio_rejects_trashed_and_respects_artifact_guard() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let src = tmp.path().join("active.wav");
        std::fs::write(&src, sample_wav_bytes()).expect("write wav");
        let out = tmp.path().join("out.wav");

        let db = Arc::new(medical_db::Database::open_in_memory().expect("db"));
        let rec = Recording::new("active.wav".to_string(), src);
        {
            let conn = db.conn().expect("conn");
            RecordingsRepo::insert(&conn, &rec).expect("insert");
        }

        // Holding an exclusive Mutation guard blocks audio export cleanly.
        {
            let _mut_guard = medical_db::ownership::try_acquire_artifact_guard(
                tmp.path(),
                medical_db::ownership::ArtifactAccess::Mutation,
            )
            .expect("mutation guard");
            let err = export_audio_guarded(&db, tmp.path(), &rec.id.to_string(), &out)
                .expect_err("export must wait/fail when mutation guard is held");
            assert!(
                err.to_string().contains("busy"),
                "expected busy guard message, got: {err}"
            );
        }

        // Trashing the recording rejects export via get_by_id_active.
        {
            let conn = db.conn().expect("conn");
            RecordingsRepo::soft_delete(&conn, &rec.id).expect("soft delete");
        }
        assert!(
            export_audio_guarded(&db, tmp.path(), &rec.id.to_string(), &out).is_err(),
            "trashed recording must be rejected from audio export"
        );
        assert!(
            load_recording_blocking(&db, &rec.id.to_string()).is_err(),
            "trashed recording must be rejected from document export"
        );
    }

    /// P1-31 regression: `write_pcm16_wav_export` must reject `bits_per_sample > 32`
    /// (preventing shift overflow/panic at `>= 64` and silent zeroing at `> 32`)
    /// and return `Err(AppError::Audio)` on sample decode errors instead of
    /// silently writing zeroes.
    #[test]
    fn write_pcm16_wav_export_rejects_oversized_bits_per_sample_and_decode_errors() {
        let tmp = tempfile::tempdir().expect("tempdir");

        // 1. Craft a minimal 64-bit integer PCM WAV header (`bits_per_sample = 64`):
        // hound parses the fmt chunk (byte_rate = sample_rate * block_align,
        // block_align = channels * bits_per_sample / 8), then our guard must
        // reject `bits > 32` cleanly before shifting.
        let mut wav64 = sample_wav_bytes();
        // Standard 44-byte PCM WAV header:
        // - bytes 28..32: byte_rate (LE u32) = 16_000 * 16 = 256_000
        // - bytes 32..34: block_align (LE u16) = 2 * 64 / 8 = 16
        // - bytes 34..36: bits_per_sample (LE u16) = 64
        wav64[28..32].copy_from_slice(&(16_000u32 * 16).to_le_bytes());
        wav64[32..34].copy_from_slice(&16u16.to_le_bytes());
        wav64[34..36].copy_from_slice(&64u16.to_le_bytes());
        let src64 = tmp.path().join("pcm64.wav");
        std::fs::write(&src64, &wav64).unwrap();
        let out64 = tmp.path().join("out64.wav");
        let rec64 = Recording::new("pcm64.wav".to_string(), src64);
        let err64 = write_pcm16_wav_export(&rec64, &out64)
            .expect_err("64-bit integer WAV must be rejected cleanly without panicking");
        assert!(
            matches!(err64, AppError::Audio { .. })
                && err64.to_string().contains("bits_per_sample"),
            "expected AppError::Audio mentioning bits_per_sample, got: {err64:?}"
        );
        assert!(!out64.exists(), "must not create output WAV on error");

        // 2. Truncated mid-sample WAV (data chunk claims 10 bytes = 5 samples,
        // but only 3 bytes of payload exist after salvage-aligned odd byte):
        // build a valid 16-bit WAV and drop 1 byte from the final sample so
        // hound yields an UnexpectedEof sample decode error.
        let mut truncated = sample_wav_bytes();
        truncated.pop(); // odd byte count in 16-bit PCM stream
        let src_trunc = tmp.path().join("trunc.wav");
        std::fs::write(&src_trunc, &truncated).unwrap();
        let out_trunc = tmp.path().join("out_trunc.wav");
        let rec_trunc = Recording::new("trunc.wav".to_string(), src_trunc);
        let err_trunc = write_pcm16_wav_export(&rec_trunc, &out_trunc)
            .expect_err("mid-sample decode error must fail instead of exporting silence");
        assert!(
            matches!(err_trunc, AppError::Audio { .. }),
            "expected AppError::Audio on sample decode failure, got: {err_trunc:?}"
        );
        assert!(
            !out_trunc.exists(),
            "must not create output WAV on decode error"
        );
    }

    #[test]
    fn document_export_commands_reject_empty_and_whitespace_only_bodies() {
        for blank in [None, Some(""), Some("   \n\t  ")] {
            let mut rec = Recording::new("blank.wav".to_string(), PathBuf::from("/tmp/blank.wav"));
            rec.soap_note = blank.map(str::to_string);
            rec.referral = blank.map(str::to_string);
            rec.letter = blank.map(str::to_string);
            rec.peer_discussion = blank.map(str::to_string);
            rec.metadata = match blank {
                Some(s) => serde_json::json!({ "synopsis": s }),
                None => serde_json::json!({}),
            };

            for export_type in ["soap", "referral", "letter", "synopsis", "peer_discussion"] {
                let pdf_err = export_pdf_for_recording(&rec, export_type)
                    .expect_err("empty/whitespace PDF export must fail");
                assert!(matches!(pdf_err, AppError::Export { .. }));

                let docx_err = export_docx_for_recording(&rec, export_type)
                    .expect_err("empty/whitespace DOCX export must fail");
                assert!(matches!(docx_err, AppError::Export { .. }));
            }
        }

        // Valid bodies succeed for all five types.
        let mut rec = Recording::new("ok.wav".to_string(), PathBuf::from("/tmp/ok.wav"));
        rec.soap_note = Some("S: Headache\nO: Normal\nA: Tension\nP: Rest".to_string());
        rec.referral = Some("Dear Specialist,\nPlease assess this patient.".to_string());
        rec.letter = Some("Dear Patient,\nFollow up in two weeks.".to_string());
        rec.peer_discussion = Some("Discussed differential with colleague.".to_string());
        rec.metadata = serde_json::json!({ "synopsis": "Tension headache, conservative plan." });

        for export_type in ["soap", "referral", "letter", "synopsis", "peer_discussion"] {
            let pdf = export_pdf_for_recording(&rec, export_type).expect("PDF OK");
            assert!(pdf.starts_with(b"%PDF-"));
            let docx = export_docx_for_recording(&rec, export_type).expect("DOCX OK");
            assert!(docx.starts_with(&[0x50, 0x4B]));
        }

        assert!(export_pdf_for_recording(&rec, "unknown").is_err());
        assert!(export_docx_for_recording(&rec, "unknown").is_err());
    }

    #[test]
    fn fhir_export_populates_patient_info_and_icd_conditions() {
        let mut rec = Recording::new("visit.wav".to_string(), PathBuf::from("/tmp/visit.wav"));
        rec.patient_name = Some("Jane Doe".to_string());
        rec.soap_note = Some("S: Headache\nO: Normal\nA: Tension\nP: Rest".to_string());
        rec.metadata = serde_json::json!({
            "patient_context": {
                "birth_date": "1985-06-15",
                "sex": "F"
            },
            "icd_codes": [
                { "code": "784.0", "description": "Headache", "kind": "icd9" }
            ]
        });

        let bytes = export_fhir_for_recording(&rec, PractitionerInfo::default()).expect("FHIR OK");
        let parsed: serde_json::Value = serde_json::from_slice(&bytes).expect("valid JSON");
        let entries = parsed["entry"].as_array().expect("entries array");

        let patient = entries
            .iter()
            .find(|e| e["resource"]["resourceType"] == "Patient")
            .expect("Patient entry");
        assert_eq!(patient["resource"]["name"][0]["text"], "Jane Doe");
        assert_eq!(patient["resource"]["birthDate"], "1985-06-15");
        assert_eq!(patient["resource"]["gender"], "female");

        let condition = entries
            .iter()
            .find(|e| e["resource"]["resourceType"] == "Condition")
            .expect("Condition entry");
        assert_eq!(condition["resource"]["code"]["coding"][0]["code"], "784.0");
    }

    #[test]
    fn write_export_bytes_atomically_writes_replaces_and_rejects_directories() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dest = tmp.path().join("note.pdf");
        write_export_bytes_atomically(&dest, b"%PDF-1.4 initial").expect("initial write");
        assert_eq!(std::fs::read(&dest).unwrap(), b"%PDF-1.4 initial");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::symlink_metadata(&dest)
                .expect("metadata")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600, "exported document must be owner-only 0o600");
        }

        // Overwriting an existing target replaces cleanly and leaves no temp files.
        write_export_bytes_atomically(&dest, b"%PDF-1.4 updated").expect("overwrite");
        assert_eq!(std::fs::read(&dest).unwrap(), b"%PDF-1.4 updated");
        assert!(
            temp_files_in(tmp.path()).is_empty(),
            "no temp files should remain"
        );

        // Targeting a directory fails cleanly and leaves no temp files.
        assert!(write_export_bytes_atomically(tmp.path(), b"data").is_err());
        assert!(temp_files_in(tmp.path()).is_empty());

        // Symlink destination must be rejected without touching the symlink target.
        #[cfg(unix)]
        {
            let victim = tmp.path().join("victim.pdf");
            std::fs::write(&victim, b"precious").unwrap();
            let link = tmp.path().join("link.pdf");
            std::os::unix::fs::symlink(&victim, &link).unwrap();
            assert!(write_export_bytes_atomically(&link, b"overwrite").is_err());
            assert_eq!(std::fs::read(&victim).unwrap(), b"precious");
            assert!(temp_files_in(tmp.path()).is_empty());
        }
    }

    fn temp_files_in(dir: &Path) -> Vec<PathBuf> {
        std::fs::read_dir(dir)
            .expect("read_dir")
            .filter_map(Result::ok)
            .map(|e| e.path())
            .filter(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.ends_with(".tmp"))
            })
            .collect()
    }

    fn sample_float_wav_bytes() -> Vec<u8> {
        let spec = hound::WavSpec {
            channels: 1,
            sample_rate: 16_000,
            bits_per_sample: 32,
            sample_format: hound::SampleFormat::Float,
        };
        let mut cursor = std::io::Cursor::new(Vec::new());
        {
            let mut writer = hound::WavWriter::new(&mut cursor, spec).expect("writer");
            for i in 0..64 {
                let sample = (i as f32 / 64.0) * 2.0 - 1.0;
                writer.write_sample(sample).expect("sample");
            }
            writer.finalize().expect("finalize");
        }
        cursor.into_inner()
    }

    #[test]
    fn export_audio_writes_valid_atomic_0600_wav_with_no_temp_leftovers_and_records_audit() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let src = tmp.path().join("float32.wav");
        std::fs::write(&src, sample_float_wav_bytes()).expect("write float wav");

        let db = Arc::new(medical_db::Database::open_in_memory().expect("db"));
        let rec = Recording::new("float32.wav".to_string(), src);
        {
            let conn = db.conn().expect("conn");
            RecordingsRepo::insert(&conn, &rec).expect("insert");
        }

        let out = tmp.path().join("patient-visit.wav");
        export_audio_guarded(&db, tmp.path(), &rec.id.to_string(), &out)
            .expect("guarded audio export succeeds");

        // Valid RIFF/data headers and exact sample count via hound::WavReader.
        let mut reader = hound::WavReader::open(&out).expect("exported wav parses cleanly");
        let spec = reader.spec();
        assert_eq!(spec.channels, 1);
        assert_eq!(spec.sample_rate, 16_000);
        assert_eq!(spec.bits_per_sample, 16);
        assert_eq!(spec.sample_format, hound::SampleFormat::Int);
        assert_eq!(reader.duration(), 64);
        let samples: Vec<i16> = reader
            .samples::<i16>()
            .map(|s| s.expect("valid sample"))
            .collect();
        assert_eq!(samples.len(), 64);
        assert_eq!(samples[0], -i16::MAX);

        // Owner-only 0o600 permissions on Unix.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::symlink_metadata(&out)
                .expect("metadata")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600, "exported WAV must be owner-only 0o600");
        }

        // Zero leftover .tmp files in the destination directory.
        assert!(
            temp_files_in(tmp.path()).is_empty(),
            "no temporary files should remain after successful audio export"
        );

        // HIPAA EXPORT_RUN audit entry recorded for format=audio.
        {
            let conn = db.conn().expect("conn");
            let entries = medical_db::audit::AuditRepo::list_recent(&conn, 10).expect("audit list");
            let expected_resource = format!("recording/{}", rec.id);
            let matching = entries
                .iter()
                .filter(|e| {
                    e.action == medical_db::audit::actions::EXPORT_RUN
                        && e.resource == expected_resource
                        && e.details.as_deref() == Some("format=audio")
                })
                .count();
            assert_eq!(
                matching, 1,
                "audio export must record an EXPORT_RUN audit row"
            );
        }

        // Overwriting an existing WAV replaces it atomically and leaves no temp files.
        export_audio_guarded(&db, tmp.path(), &rec.id.to_string(), &out)
            .expect("atomic overwrite succeeds");
        let reader2 = hound::WavReader::open(&out).expect("overwritten wav parses cleanly");
        assert_eq!(reader2.duration(), 64);
        assert!(temp_files_in(tmp.path()).is_empty());
    }

    #[test]
    fn export_audio_failure_preserves_existing_destination_and_leaves_zero_temp_files() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let out = tmp.path().join("existing.wav");
        let sentinel = b"EXISTING_DESTINATION_AUDIO_MUST_REMAIN_INTACT";
        std::fs::write(&out, sentinel).expect("write existing dest");

        // 1. Mid-stream decode failure (samples are written to the temp file,
        //    then the truncated final sample triggers UnexpectedEof).
        let mut truncated = sample_wav_bytes();
        truncated.pop();
        let src_trunc = tmp.path().join("truncated.wav");
        std::fs::write(&src_trunc, &truncated).expect("write truncated wav");
        let rec_trunc = Recording::new("truncated.wav".to_string(), src_trunc);

        let err = write_pcm16_wav_export(&rec_trunc, &out)
            .expect_err("mid-stream decode error must fail");
        assert!(matches!(err, AppError::Audio { .. }));
        assert_eq!(
            std::fs::read(&out).expect("existing dest still readable"),
            sentinel,
            "existing destination must remain unmodified and untruncated on mid-export failure"
        );
        assert!(
            temp_files_in(tmp.path()).is_empty(),
            "temp file must be shredded and unlinked on mid-export failure"
        );

        // 2. Unreadable / missing source file leaves destination intact and no temp files.
        let rec_missing = Recording::new(
            "missing.wav".to_string(),
            tmp.path().join("does-not-exist.wav"),
        );
        assert!(write_pcm16_wav_export(&rec_missing, &out).is_err());
        assert_eq!(std::fs::read(&out).unwrap(), sentinel);
        assert!(temp_files_in(tmp.path()).is_empty());

        // 3. Invalid target (directory and nonexistent parent) leaves no temp files.
        let src_valid = tmp.path().join("valid.wav");
        std::fs::write(&src_valid, sample_wav_bytes()).expect("write valid wav");
        let rec_valid = Recording::new("valid.wav".to_string(), src_valid);
        assert!(write_pcm16_wav_export(&rec_valid, tmp.path()).is_err());
        assert!(temp_files_in(tmp.path()).is_empty());
        assert!(
            write_pcm16_wav_export(&rec_valid, &tmp.path().join("missing-parent/out.wav")).is_err()
        );
        assert!(temp_files_in(tmp.path()).is_empty());

        // 4. Panic mid-write triggers RAII ShredTempFileGuard, preserving `out`
        //    and leaving zero temp files behind.
        let panic_res = std::panic::catch_unwind(|| {
            let _ = write_export_file_atomic(&out, AppError::audio, |file| {
                file.write_all(b"PARTIAL_SENSITIVE_PHI_PAYLOAD")
                    .map_err(|e| AppError::audio(e.to_string()))?;
                panic!("simulated mid-export panic");
            });
        });
        assert!(panic_res.is_err(), "simulated panic should unwind");
        assert_eq!(
            std::fs::read(&out).unwrap(),
            sentinel,
            "existing destination must remain intact after mid-write panic"
        );
        assert!(
            temp_files_in(tmp.path()).is_empty(),
            "RAII guard must shred and unlink temp file even on panic"
        );
    }
}
