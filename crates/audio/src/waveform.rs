//! Audio signal analysis utilities.
//!
//! Provides functions for computing RMS level, peak amplitude, decibel
//! conversion, and peak normalization of f32 sample buffers. Used by the
//! capture pipeline and frontend for VU metering and waveform display.

#[inline]
fn sanitize_sample(s: f32) -> f32 {
    if s.is_finite() { s } else { 0.0 }
}

/// Compute the Root Mean Square of the sample buffer.
///
/// Non-finite (`NaN`/`±Inf`) samples are treated as `0.0` and squares are
/// accumulated in `f64` to avoid `f32` precision loss on long buffers.
/// Returns `0.0` for an empty slice.
pub fn rms(samples: &[f32]) -> f32 {
    if samples.is_empty() {
        return 0.0;
    }
    let sum_sq: f64 = samples
        .iter()
        .map(|&s| {
            let x = sanitize_sample(s) as f64;
            x * x
        })
        .sum();
    (sum_sq / samples.len() as f64).sqrt() as f32
}

/// Return the maximum absolute value in the sample buffer.
///
/// Non-finite (`NaN`/`±Inf`) samples are treated as `0.0`.
/// Returns `0.0` for an empty slice.
pub fn peak(samples: &[f32]) -> f32 {
    samples
        .iter()
        .map(|&s| sanitize_sample(s).abs())
        .fold(0.0f32, f32::max)
}

/// Convert a linear amplitude to decibels (dB).
///
/// Returns `f32::NEG_INFINITY` when `amplitude` is `0.0` or non-finite.
pub fn amplitude_to_db(amplitude: f32) -> f32 {
    if !amplitude.is_finite() || amplitude == 0.0 {
        f32::NEG_INFINITY
    } else {
        20.0 * amplitude.abs().log10()
    }
}

/// Scale `samples` so that the peak absolute value equals `1.0`.
///
/// Non-finite (`NaN`/`±Inf`) samples are sanitized to `0.0`.
/// If all finite samples are `0.0` (silence), returns a sanitized zeroed copy.
pub fn normalize(samples: &[f32]) -> Vec<f32> {
    let p = peak(samples);
    if p == 0.0 {
        return samples.iter().map(|&s| sanitize_sample(s)).collect();
    }
    samples.iter().map(|&s| sanitize_sample(s) / p).collect()
}

// ──────────────────────────────────────────────────────────────────────────────
// Tests
// ──────────────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rms_silence() {
        assert_eq!(rms(&[0.0, 0.0, 0.0]), 0.0);
    }

    #[test]
    fn rms_constant() {
        // RMS of a constant signal equals its absolute value.
        let samples = vec![0.5f32; 100];
        assert!((rms(&samples) - 0.5).abs() < 1e-6);
    }

    #[test]
    fn rms_empty() {
        assert_eq!(rms(&[]), 0.0);
    }

    #[test]
    fn peak_samples() {
        let samples = [0.1f32, -0.9, 0.5, -0.2];
        assert!((peak(&samples) - 0.9).abs() < 1e-6);
    }

    #[test]
    fn peak_empty() {
        assert_eq!(peak(&[]), 0.0);
    }

    #[test]
    fn db_unity() {
        // 20 * log10(1.0) = 0 dB
        assert!((amplitude_to_db(1.0) - 0.0).abs() < 1e-5);
    }

    #[test]
    fn db_half() {
        // 20 * log10(0.5) ≈ -6.0206 dB
        let db = amplitude_to_db(0.5);
        assert!((db - (-6.0206)).abs() < 0.001, "got {db}");
    }

    #[test]
    fn db_zero() {
        assert_eq!(amplitude_to_db(0.0), f32::NEG_INFINITY);
    }

    #[test]
    fn normalize_scales() {
        let samples = vec![0.0f32, 0.5, -1.0, 0.25];
        let norm = normalize(&samples);
        assert!((peak(&norm) - 1.0).abs() < 1e-6);
        // Values should be proportionally scaled.
        assert!((norm[2] - (-1.0)).abs() < 1e-6);
        assert!((norm[1] - 0.5).abs() < 1e-6);
    }

    #[test]
    fn normalize_silence() {
        let samples = vec![0.0f32, 0.0, 0.0];
        let norm = normalize(&samples);
        assert_eq!(norm, samples);
    }

    #[test]
    fn non_finite_samples_sanitized_in_rms_peak_normalize_and_db() {
        let mixed = [f32::NAN, f32::INFINITY, f32::NEG_INFINITY, 0.5, -0.5];
        let r = rms(&mixed);
        assert!(r.is_finite(), "rms must be finite, got {r}");
        let expected_rms = ((0.25_f64 + 0.25_f64) / 5.0).sqrt() as f32;
        assert!((r - expected_rms).abs() < 1e-6);

        let p = peak(&mixed);
        assert!((p - 0.5).abs() < 1e-6);

        let norm = normalize(&mixed);
        assert!(norm.iter().all(|s| s.is_finite()));
        assert_eq!(norm[0], 0.0);
        assert_eq!(norm[1], 0.0);
        assert_eq!(norm[2], 0.0);
        assert!((norm[3] - 1.0).abs() < 1e-6);
        assert!((norm[4] - (-1.0)).abs() < 1e-6);

        // All non-finite slice sanitizes to zeros.
        let only_bad = [f32::NAN, f32::INFINITY];
        assert_eq!(rms(&only_bad), 0.0);
        assert_eq!(peak(&only_bad), 0.0);
        assert_eq!(normalize(&only_bad), vec![0.0, 0.0]);

        assert_eq!(amplitude_to_db(f32::NAN), f32::NEG_INFINITY);
        assert_eq!(amplitude_to_db(f32::INFINITY), f32::NEG_INFINITY);
    }

    #[test]
    fn rms_accumulates_in_f64_without_f32_drift() {
        // 2M constant samples: f32 sum loses precision around 2^24, f64 stays exact.
        let samples = vec![0.25f32; 2_000_000];
        let r = rms(&samples);
        assert!((r - 0.25).abs() < 1e-6, "got {r}");
    }
}
