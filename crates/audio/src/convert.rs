//! Audio format conversion — decode any supported format to WAV.

use std::fs::File;
use std::io::{BufReader, BufWriter, Write};
use std::path::Path;

use rodio::{Decoder, Source};

use crate::capture::create_private_wav_file;
use crate::{AudioError, AudioResult};

/// Maximum payload bytes for a standard 32-bit RIFF WAV file, leaving 1 KiB of
/// headroom for RIFF/fmt/data headers so the 32-bit RIFF chunk size can never
/// overflow `u32::MAX` (4 GiB).
const MAX_WAV_DATA_BYTES: u64 = (u32::MAX as u64) - 1024;

/// Maximum number of 32-bit float samples that fit within [`MAX_WAV_DATA_BYTES`].
const MAX_WAV_SAMPLES: u64 = MAX_WAV_DATA_BYTES / std::mem::size_of::<f32>() as u64;

#[inline]
fn sanitize_sample(s: f32) -> f32 {
    if s.is_finite() { s } else { 0.0 }
}

/// Overwrite a single-link regular file's bytes with zeros and `sync_all()`
/// without following symlinks. Used before unlinking partial PHI WAV outputs
/// when conversion fails mid-stream.
fn shred_partial_file_bytes(path: &Path) -> std::io::Result<()> {
    let meta = std::fs::symlink_metadata(path)?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "refusing to shred symlink or non-regular file",
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if meta.nlink() > 1 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "refusing to shred hard-linked file",
            ));
        }
    }
    let len = meta.len();
    if len == 0 {
        return Ok(());
    }
    let mut file = std::fs::OpenOptions::new().write(true).open(path)?;
    let opened_meta = file.metadata()?;
    let same_regular = opened_meta.is_file() && {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            opened_meta.dev() == meta.dev()
                && opened_meta.ino() == meta.ino()
                && opened_meta.nlink() <= 1
        }
        #[cfg(not(unix))]
        {
            true
        }
    };
    if !same_regular {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "target file changed before shred overwrite",
        ));
    }
    let chunk_size = (len as usize).min(1024 * 1024);
    let zeros = vec![0u8; chunk_size];
    let mut written = 0u64;
    while written < len {
        let to_write = ((len - written) as usize).min(zeros.len());
        file.write_all(&zeros[..to_write])?;
        written += to_write as u64;
    }
    file.sync_all()
}

/// RAII cleanup guard that shreds (zero-overwrite + `sync_all`) and removes a
/// partially written output file if an error occurs before `finalize()`
/// completes.
struct PartialOutputGuard<'a> {
    path: &'a Path,
    active: bool,
}

impl Drop for PartialOutputGuard<'_> {
    fn drop(&mut self) {
        if self.active {
            let _ = shred_partial_file_bytes(self.path);
            let _ = std::fs::remove_file(self.path);
        }
    }
}

/// Stream decoded `f32` samples directly into a 32-bit float WAV file in O(1)
/// memory, validating stream parameters, enforcing `max_samples`, and removing
/// any partial output file on error.
fn write_samples_to_wav<I>(
    samples: I,
    sample_rate: u32,
    channels: u16,
    output: &Path,
    max_samples: u64,
) -> AudioResult<u64>
where
    I: IntoIterator<Item = f32>,
{
    if sample_rate == 0 || channels == 0 {
        return Err(AudioError::Encoding(format!(
            "Invalid audio stream parameters: sample_rate={sample_rate}, channels={channels}"
        )));
    }

    let mut iter = samples.into_iter();
    let Some(first_sample) = iter.next() else {
        return Err(AudioError::Encoding("Decoded audio is empty".into()));
    };

    if max_samples == 0 {
        return Err(AudioError::Encoding(
            "Decoded audio exceeds the 4 GiB RIFF WAV file size limit".into(),
        ));
    }

    let spec = hound::WavSpec {
        channels,
        sample_rate,
        bits_per_sample: 32,
        sample_format: hound::SampleFormat::Float,
    };

    // Declared BEFORE `writer` so Rust's reverse drop order closes the file
    // handle before `PartialOutputGuard::drop` shreds and unlinks `output` on
    // error.
    let mut guard = PartialOutputGuard {
        path: output,
        active: false,
    };

    let file = create_private_wav_file(output)
        .map_err(|e| AudioError::Encoding(format!("Cannot create WAV: {e}")))?;
    // Activate the guard only AFTER exclusive creation succeeded so a failed
    // open against an existing file or symlink can never touch the pre-existing
    // target.
    guard.active = true;
    let mut writer = hound::WavWriter::new(BufWriter::new(file), spec)
        .map_err(|e| AudioError::Encoding(format!("Cannot create WAV: {e}")))?;

    writer
        .write_sample(sanitize_sample(first_sample))
        .map_err(|e| AudioError::Encoding(format!("WAV write error: {e}")))?;
    let mut written: u64 = 1;

    for sample in iter {
        if written >= max_samples {
            return Err(AudioError::Encoding(
                "Decoded audio exceeds the 4 GiB RIFF WAV file size limit".into(),
            ));
        }
        writer
            .write_sample(sanitize_sample(sample))
            .map_err(|e| AudioError::Encoding(format!("WAV write error: {e}")))?;
        written += 1;
    }

    writer
        .finalize()
        .map_err(|e| AudioError::Encoding(format!("WAV finalize error: {e}")))?;
    guard.active = false;

    Ok(written)
}

/// Convert an audio file of any supported format to a 32-bit float WAV file.
///
/// Supported input formats: WAV, MP3, FLAC, OGG Vorbis, AAC/M4A.
/// The output is always a 32-bit float WAV at the source sample rate, streamed
/// in O(1) memory with the 4 GiB RIFF WAV ceiling enforced.
pub fn convert_to_wav(input: &Path, output: &Path) -> AudioResult<()> {
    // Never embed `input.display()` in error messages: imported filenames
    // may contain patient names, DOBs, or MRNs (HIPAA / PHI constraint).
    let file = File::open(input).map_err(|e| {
        AudioError::Encoding(format!("Cannot open input audio file ({:?})", e.kind()))
    })?;

    let reader = BufReader::new(file);

    let decoder = Decoder::new(reader)
        .map_err(|e| AudioError::Encoding(format!("Cannot decode input audio file: {e}")))?;

    let sample_rate = decoder.sample_rate();
    let channels = decoder.channels();

    write_samples_to_wav(
        decoder.convert_samples::<f32>(),
        sample_rate,
        channels,
        output,
        MAX_WAV_SAMPLES,
    )?;

    Ok(())
}

/// Returns true if the file has a WAV extension.
pub fn is_wav_file(path: &Path) -> bool {
    path.extension()
        .map(|ext| ext.eq_ignore_ascii_case("wav"))
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn is_wav_detection() {
        assert!(is_wav_file(Path::new("audio.wav")));
        assert!(is_wav_file(Path::new("audio.WAV")));
        assert!(!is_wav_file(Path::new("audio.mp3")));
        assert!(!is_wav_file(Path::new("audio.flac")));
        assert!(!is_wav_file(Path::new("noext")));
    }

    #[test]
    fn rejects_zero_sample_rate_or_channels_without_creating_output() {
        let dir = tempfile::tempdir().expect("tempdir");
        let out_rate = dir.path().join("zero_rate.wav");
        let err = write_samples_to_wav([0.1_f32], 0, 1, &out_rate, 16)
            .expect_err("zero sample_rate must fail");
        assert!(err.to_string().contains("sample_rate=0"));
        assert!(!out_rate.exists(), "must not leave output file on error");

        let out_ch = dir.path().join("zero_ch.wav");
        let err = write_samples_to_wav([0.1_f32], 16_000, 0, &out_ch, 16)
            .expect_err("zero channels must fail");
        assert!(err.to_string().contains("channels=0"));
        assert!(!out_ch.exists(), "must not leave output file on error");
    }

    #[test]
    fn rejects_empty_stream_without_creating_output() {
        let dir = tempfile::tempdir().expect("tempdir");
        let out = dir.path().join("empty.wav");
        let err = write_samples_to_wav(std::iter::empty::<f32>(), 16_000, 1, &out, 16)
            .expect_err("empty stream must fail");
        assert!(err.to_string().contains("empty"));
        assert!(!out.exists(), "must not leave output file on empty audio");
    }

    #[test]
    fn enforces_wav_size_ceiling_and_removes_partial_output() {
        let dir = tempfile::tempdir().expect("tempdir");
        let out = dir.path().join("too_large.wav");
        let err = write_samples_to_wav([0.25_f32; 5], 16_000, 1, &out, 4)
            .expect_err("exceeding max_samples must fail");
        assert!(err.to_string().contains("4 GiB"));
        assert!(
            !out.exists(),
            "partial WAV output must be deleted when ceiling is exceeded"
        );
    }

    #[test]
    fn streams_samples_and_convert_to_wav_round_trips() {
        let dir = tempfile::tempdir().expect("tempdir");
        let src = dir.path().join("input.wav");
        let dst = dir.path().join("output.wav");

        let input_samples = [0.0_f32, 0.25, -0.5, 0.75];
        let written = write_samples_to_wav(input_samples, 16_000, 1, &src, MAX_WAV_SAMPLES)
            .expect("seed input wav");
        assert_eq!(written, 4);

        convert_to_wav(&src, &dst).expect("convert_to_wav succeeds");
        let mut reader = hound::WavReader::open(&dst).expect("open output wav");
        let spec = reader.spec();
        assert_eq!(spec.sample_rate, 16_000);
        assert_eq!(spec.channels, 1);
        assert_eq!(spec.bits_per_sample, 32);
        let decoded: Vec<f32> = reader
            .samples::<f32>()
            .map(|s| s.expect("valid sample"))
            .collect();
        assert_eq!(decoded.len(), input_samples.len());
        for (a, b) in decoded.iter().zip(input_samples.iter()) {
            assert!((a - b).abs() < 1e-4, "sample mismatch: {a} vs {b}");
        }
    }

    #[test]
    fn write_samples_to_wav_creates_private_exclusive_file_and_rejects_collisions_and_symlinks() {
        let dir = tempfile::tempdir().expect("tempdir");
        let out = dir.path().join("private.wav");

        write_samples_to_wav([0.1_f32, -0.2], 16_000, 1, &out, MAX_WAV_SAMPLES)
            .expect("initial write succeeds");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::symlink_metadata(&out)
                .expect("metadata")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600, "converted WAV must be owner-only 0600");
        }

        // Exclusive creation: writing to an existing path must fail AND leave
        // the existing file untouched (guard must not delete it).
        let original_bytes = std::fs::read(&out).expect("read original");
        assert!(
            write_samples_to_wav([0.5_f32], 16_000, 1, &out, MAX_WAV_SAMPLES).is_err(),
            "existing file must be rejected by O_CREAT|O_EXCL"
        );
        assert_eq!(
            std::fs::read(&out).expect("existing preserved"),
            original_bytes
        );

        #[cfg(unix)]
        {
            let victim = dir.path().join("victim.wav");
            std::fs::write(&victim, b"untouched-patient-audio").expect("seed victim");
            let live_link = dir.path().join("live_link.wav");
            std::os::unix::fs::symlink(&victim, &live_link).expect("live symlink");
            assert!(
                write_samples_to_wav([0.5_f32], 16_000, 1, &live_link, MAX_WAV_SAMPLES).is_err(),
                "live symlink must be rejected"
            );
            assert_eq!(
                std::fs::read(&victim).expect("victim intact"),
                b"untouched-patient-audio"
            );

            let missing_target = dir.path().join("never_created.wav");
            let dangling_link = dir.path().join("dangling_link.wav");
            std::os::unix::fs::symlink(&missing_target, &dangling_link).expect("dangling symlink");
            assert!(
                write_samples_to_wav([0.5_f32], 16_000, 1, &dangling_link, MAX_WAV_SAMPLES)
                    .is_err(),
                "dangling symlink must be rejected"
            );
            assert!(!missing_target.exists());
        }
    }

    #[test]
    fn shred_partial_file_bytes_overwrites_with_zeros_and_refuses_symlinks() {
        let dir = tempfile::tempdir().expect("tempdir");
        let partial = dir.path().join("partial.wav");
        let payload = vec![0xA5u8; 4096];
        std::fs::write(&partial, &payload).expect("seed partial wav");

        shred_partial_file_bytes(&partial).expect("shred overwrites bytes");
        let after = std::fs::read(&partial).expect("read shredded bytes");
        assert_eq!(after.len(), payload.len());
        assert!(
            after.iter().all(|&b| b == 0),
            "every byte of partial output must be overwritten with zeros before unlink"
        );

        #[cfg(unix)]
        {
            let victim = dir.path().join("victim.bin");
            std::fs::write(&victim, b"keep-me").expect("seed victim");
            let link = dir.path().join("link.wav");
            std::os::unix::fs::symlink(&victim, &link).expect("symlink");
            assert!(shred_partial_file_bytes(&link).is_err());
            assert_eq!(std::fs::read(&victim).unwrap(), b"keep-me");
        }
    }

    #[test]
    fn write_samples_to_wav_sanitizes_non_finite_samples() {
        let dir = tempfile::tempdir().expect("tempdir");
        let out = dir.path().join("sanitized.wav");
        let input = [f32::NAN, 0.5, f32::INFINITY, f32::NEG_INFINITY, -0.25];
        write_samples_to_wav(input, 16_000, 1, &out, MAX_WAV_SAMPLES).expect("write");

        let mut reader = hound::WavReader::open(&out).expect("open");
        let decoded: Vec<f32> = reader.samples::<f32>().map(|s| s.unwrap()).collect();
        assert_eq!(decoded, vec![0.0, 0.5, 0.0, 0.0, -0.25]);
    }

    #[test]
    fn convert_to_wav_errors_omit_input_path_for_hipaa() {
        let dir = tempfile::tempdir().expect("tempdir");
        let out = dir.path().join("out.wav");

        // Nonexistent path with PHI-like patient identifier in filename.
        let missing = dir.path().join("John_Doe_DOB_1970_MRN99999.mp3");
        let err = convert_to_wav(&missing, &out)
            .expect_err("missing input must fail")
            .to_string();
        assert!(
            !err.contains("John_Doe") && !err.contains("MRN99999"),
            "open error must never leak input path: {err}"
        );

        // Corrupt non-audio file with PHI-like filename.
        let corrupt = dir.path().join("Jane_Smith_Consult_2026.mp3");
        std::fs::write(&corrupt, b"not valid audio bytes").expect("seed corrupt");
        let err = convert_to_wav(&corrupt, &out)
            .expect_err("corrupt input must fail")
            .to_string();
        assert!(
            !err.contains("Jane_Smith") && !err.contains("Consult_2026"),
            "decode error must never leak input path: {err}"
        );
    }
}
