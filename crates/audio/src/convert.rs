//! Audio format conversion — decode any supported format to WAV.

use std::fs::File;
use std::io::BufReader;
use std::path::Path;

use rodio::{Decoder, Source};

use crate::{AudioError, AudioResult};

/// Maximum payload bytes for a standard 32-bit RIFF WAV file, leaving 1 KiB of
/// headroom for RIFF/fmt/data headers so the 32-bit RIFF chunk size can never
/// overflow `u32::MAX` (4 GiB).
const MAX_WAV_DATA_BYTES: u64 = (u32::MAX as u64) - 1024;

/// Maximum number of 32-bit float samples that fit within [`MAX_WAV_DATA_BYTES`].
const MAX_WAV_SAMPLES: u64 = MAX_WAV_DATA_BYTES / std::mem::size_of::<f32>() as u64;

/// RAII cleanup guard that removes a partially written output file if an error
/// occurs before `finalize()` completes.
struct PartialOutputGuard<'a> {
    path: &'a Path,
    active: bool,
}

impl Drop for PartialOutputGuard<'_> {
    fn drop(&mut self) {
        if self.active {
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
    // handle before `PartialOutputGuard::drop` unlinks `output` on error.
    let mut guard = PartialOutputGuard {
        path: output,
        active: false,
    };

    let mut writer = hound::WavWriter::create(output, spec)
        .map_err(|e| AudioError::Encoding(format!("Cannot create WAV: {e}")))?;
    guard.active = true;

    writer
        .write_sample(first_sample)
        .map_err(|e| AudioError::Encoding(format!("WAV write error: {e}")))?;
    let mut written: u64 = 1;

    for sample in iter {
        if written >= max_samples {
            return Err(AudioError::Encoding(
                "Decoded audio exceeds the 4 GiB RIFF WAV file size limit".into(),
            ));
        }
        writer
            .write_sample(sample)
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
    let file = File::open(input)
        .map_err(|e| AudioError::Encoding(format!("Cannot open {}: {e}", input.display())))?;

    let reader = BufReader::new(file);

    let decoder = Decoder::new(reader)
        .map_err(|e| AudioError::Encoding(format!("Cannot decode {}: {e}", input.display())))?;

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
}
