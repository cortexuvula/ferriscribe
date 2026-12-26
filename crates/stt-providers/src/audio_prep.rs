//! Audio preprocessing: resample to 16 kHz mono for Whisper and pyannote.
//!
//! Both Whisper and pyannote expect 16 kHz mono audio. This module handles:
//! - **Resampling** via rubato polyphase sinc interpolation (Blackman-Harris window)
//! - **Downmixing** stereo/multi-channel to mono by averaging
//! - **Format conversion** between f32 PCM and i16 PCM
//! - **WAV encoding** for upload to remote Whisper servers

use medical_core::types::AudioData;
use rubato::{
    Resampler, SincFixedIn, SincInterpolationParameters, SincInterpolationType, WindowFunction,
};

const TARGET_RATE: u32 = 16_000;
const RESAMPLE_CHUNK: usize = 4096;

#[inline]
fn sanitize_sample(s: f32) -> f32 {
    if s.is_finite() { s } else { 0.0 }
}

/// Resample audio to 16 kHz mono f32 using polyphase sinc interpolation
/// (rubato SincFixedIn with a Blackman-Harris windowed sinc).
///
/// Replaces the old linear-interpolation resampler: linear interpolation has
/// no anti-aliasing filter, so frequency content between 8 kHz and the source
/// Nyquist aliases back into the speech band, degrading consonant features
/// that Whisper relies on.
///
/// Non-finite (`NaN`/`±Inf`) samples are sanitized to `0.0`. Corrupt headers
/// with `sample_rate == 0` or `channels == 0` (or an extreme ratio rejected by
/// rubato) return an empty buffer with a warning rather than silently
/// misinterpreting the buffer as 16 kHz audio.
pub fn to_16k_mono_f32(audio: &AudioData) -> Vec<f32> {
    if audio.samples.is_empty() {
        return Vec::new();
    }
    if audio.sample_rate == 0 || audio.channels == 0 {
        tracing::warn!(
            sample_rate = audio.sample_rate,
            channels = audio.channels,
            "invalid audio header (zero sample_rate or channels); returning empty buffer"
        );
        return Vec::new();
    }
    let channels = audio.channels as usize;
    let mono: Vec<f32> = if channels > 1 {
        audio
            .samples
            .chunks_exact(channels)
            .map(|frame| frame.iter().map(|&s| sanitize_sample(s)).sum::<f32>() / channels as f32)
            .collect()
    } else {
        audio.samples.iter().map(|&s| sanitize_sample(s)).collect()
    };
    if mono.is_empty() || audio.sample_rate == TARGET_RATE {
        return mono;
    }

    let params = SincInterpolationParameters {
        sinc_len: 256,
        f_cutoff: 0.95,
        interpolation: SincInterpolationType::Linear,
        oversampling_factor: 256,
        window: WindowFunction::BlackmanHarris2,
    };
    let ratio = TARGET_RATE as f64 / audio.sample_rate as f64;
    let mut resampler = match SincFixedIn::<f32>::new(ratio, 2.0, params, RESAMPLE_CHUNK, 1) {
        Ok(r) => r,
        Err(_) => {
            tracing::warn!(
                sample_rate = audio.sample_rate,
                "unsupported sample rate for 16 kHz resampling; returning empty buffer"
            );
            return Vec::new();
        }
    };

    let delay = resampler.output_delay();
    let expected_len = ((mono.len() as f64) * ratio).round() as usize;
    let mut out: Vec<f32> = Vec::with_capacity(delay + expected_len + RESAMPLE_CHUNK);
    let mut in_buf = vec![vec![0.0_f32; RESAMPLE_CHUNK]];
    let mut pos = 0;
    while pos + RESAMPLE_CHUNK <= mono.len() {
        in_buf[0].copy_from_slice(&mono[pos..pos + RESAMPLE_CHUNK]);
        if let Ok(o) = resampler.process(&in_buf, None) {
            out.extend_from_slice(&o[0]);
        }
        pos += RESAMPLE_CHUNK;
    }
    // Zero-pad the final fractional chunk so the resampler processes all input.
    if pos < mono.len() {
        let tail = mono.len() - pos;
        in_buf[0][..tail].copy_from_slice(&mono[pos..]);
        in_buf[0][tail..].fill(0.0);
        if let Ok(o) = resampler.process(&in_buf, None) {
            out.extend_from_slice(&o[0]);
        }
    }
    // Flush the resampler's internal filter delay if exact-chunk input or a
    // large tail left samples buffered inside rubato.
    while out.len() < delay + expected_len {
        in_buf[0].fill(0.0);
        match resampler.process(&in_buf, None) {
            Ok(o) if !o[0].is_empty() => out.extend_from_slice(&o[0]),
            _ => break,
        }
    }
    let start = delay.min(out.len());
    let end = (start + expected_len).min(out.len());
    out[start..end].to_vec()
}

/// Convert f32 PCM samples to i16 (for diarization APIs that expect i16 input).
pub fn f32_to_i16(samples: &[f32]) -> Vec<i16> {
    samples
        .iter()
        .map(|&s| (sanitize_sample(s) * 32_767.0).clamp(-32_768.0, 32_767.0) as i16)
        .collect()
}

/// RMS gate below which a 200 ms window counts as silence (~-60 dBFS).
///
/// Aligned with the stop-time / `check_recording_audio_levels` silence floor
/// (`0.001`) so quiet consults that pass the silence check are never silently
/// truncated before Whisper sees them. Callers still run [`boost_quiet_audio`]
/// first so ultra-quiet loopback captures clear the gate too.
pub const SILENCE_RMS: f32 = 0.001;

/// RMS the high-percentile active one-second window is boosted to when a
/// recording is quiet. 0.02 ≈ -34 dBFS — well above the gate.
const NORMALIZE_TARGET_RMS: f32 = 0.02;

/// Minimum 1 s window RMS considered "active" when computing the percentile
/// reference level for [`boost_quiet_audio`] (~-74 dBFS). Excludes silent
/// pauses so long silent gaps do not skew the percentile downward, while
/// falling back to any non-zero window if the entire clip sits below this floor.
const ACTIVE_WINDOW_MIN_RMS: f32 = 0.0002;

/// Ceiling on the boost (20 dB). A recording whose active reference window stays
/// under `SILENCE_RMS / MAX_BOOST_GAIN` (~-80 dBFS) stays below [`SILENCE_RMS`]
/// and is treated as genuinely silent.
const MAX_BOOST_GAIN: f32 = 10.0;

#[inline]
fn window_rms(window: &[f32]) -> f32 {
    if window.is_empty() {
        return 0.0;
    }
    let sum_sq: f64 = window
        .iter()
        .map(|&s| {
            let s = sanitize_sample(s) as f64;
            s * s
        })
        .sum();
    (sum_sq / window.len() as f64).sqrt() as f32
}

/// High-percentile (95th percentile) RMS across active one-second windows.
///
/// Using a high percentile of active windows rather than the absolute maximum
/// prevents a single brief mic-placement thump, cough, or door slam from
/// disabling [`boost_quiet_audio`] for an otherwise quiet consult.
fn reference_active_window_rms(samples: &[f32]) -> f32 {
    const WINDOW: usize = 16_000; // 1 second at 16 kHz
    if samples.is_empty() {
        return 0.0;
    }
    let mut all_nonzero = Vec::new();
    let mut active = Vec::new();
    let mut pos = 0;
    while pos < samples.len() {
        let end = (pos + WINDOW).min(samples.len());
        // Skip tiny trailing stubs (< 250 ms) when full windows exist so they
        // don't skew percentile ranks.
        if pos > 0 && end - pos < WINDOW / 4 {
            break;
        }
        let rms = window_rms(&samples[pos..end]);
        if rms > 0.0 {
            all_nonzero.push(rms);
            if rms >= ACTIVE_WINDOW_MIN_RMS {
                active.push(rms);
            }
        }
        pos = end;
    }
    let mut pool = if !active.is_empty() {
        active
    } else {
        all_nonzero
    };
    if pool.is_empty() {
        return 0.0;
    }
    pool.sort_by(f32::total_cmp);
    // For 1-2 active windows keep the max so short 2 s clips with 1 s of loud
    // speech aren't over-boosted; for >= 3 active windows take the 95th
    // percentile index so isolated transient bumps cannot suppress gain.
    let idx = if pool.len() <= 2 {
        pool.len() - 1
    } else {
        ((pool.len() - 1) * 95) / 100
    };
    pool[idx]
}

/// Boost a quiet recording until its 95th-percentile active one-second window
/// reaches [`NORMALIZE_TARGET_RMS`], returning the gain applied (1.0 = untouched).
///
/// Microphones and virtual loopback devices can deliver speech around -56 dBFS
/// RMS. Boosting first gives Whisper/Cohere a healthier input level and keeps
/// quiet captures above [`SILENCE_RMS`]. Using the 95th percentile of active
/// windows ensures a single transient mic bump does not disable boost for the
/// rest of the consult. Audio already at or above the target is left alone
/// (except any non-finite samples are zeroed), the gain is capped at
/// [`MAX_BOOST_GAIN`] so digital near-silence isn't blown up into noise, and
/// boosted samples are clamped to `[-1.0, 1.0]` so transients never clip out of
/// range.
pub fn boost_quiet_audio(samples: &mut [f32]) -> f32 {
    if samples.is_empty() {
        return 1.0;
    }
    // Sanitize non-finite samples so NaN/Inf cannot propagate into RMS or STT.
    for s in samples.iter_mut() {
        if !s.is_finite() {
            *s = 0.0;
        }
    }
    let reference = reference_active_window_rms(samples);
    if reference >= NORMALIZE_TARGET_RMS || reference <= 0.0 {
        return 1.0;
    }
    let gain = (NORMALIZE_TARGET_RMS / reference).min(MAX_BOOST_GAIN);
    for s in samples.iter_mut() {
        *s = (*s * gain).clamp(-1.0, 1.0);
    }
    gain
}

/// Trim trailing silence from 16 kHz mono f32 audio.
///
/// Scans backward from the end of the buffer in 200 ms windows (3,200 samples).
/// Using short 200 ms windows avoids diluting brief closing words ("yes"/"no")
/// with surrounding silence. If a window's RMS energy is below `threshold`,
/// it is considered silence and removed. The scan continues backward until a
/// window meets or exceeds `threshold` or the entire buffer is consumed — in
/// the all-silent case, the buffer is truncated to a 0.5 s minimal stub
/// (`8,000` samples, or the full buffer if shorter) so Whisper does not
/// hallucinate loops over minutes of dead air.
///
/// A 1.0 s hangover pad (`16,000` samples) is kept after the last audible
/// window so quiet trailing consonants and breaths are never cut off.
///
/// # Parameters
/// - `samples`: 16 kHz mono f32 PCM
/// - `threshold`: RMS energy threshold below which a 200 ms window is silent.
///   [`SILENCE_RMS`] (0.001 ≈ -60 dBFS) trims dead room tone while staying
///   aligned with the stop-time silence floor so quiet consults survive.
pub fn trim_trailing_silence(samples: &[f32], threshold: f32) -> Vec<f32> {
    if samples.is_empty() {
        return Vec::new();
    }
    const WINDOW: usize = 3_200; // 200 ms at 16 kHz
    const TAIL_PAD: usize = 16_000; // 1.0 s hangover after last audible window
    const ALL_SILENT_STUB: usize = 8_000; // 0.5 s minimal stub when all-silent

    let total = samples.len();
    if total <= WINDOW {
        return samples.to_vec();
    }

    // Scan backward from the end in 200 ms windows.
    let mut last_audible_end = None;
    let mut pos = total;
    while pos >= WINDOW {
        let rms = window_rms(&samples[pos - WINDOW..pos]);
        if rms >= threshold {
            last_audible_end = Some(pos);
            break;
        }
        pos -= WINDOW;
    }

    // Inspect any leading partial window (< WINDOW samples) that the full-window
    // backward scan did not reach, so short utterances followed by trailing
    // silence are not mistaken for an all-silent recording.
    if last_audible_end.is_none() && pos > 0 {
        let rms = window_rms(&samples[..pos]);
        if rms >= threshold {
            last_audible_end = Some(pos);
        }
    }

    match last_audible_end {
        None => {
            // Entire audio is silent. Return a minimal 0.5 s stub.
            tracing::warn!("entire recording is silent; trimming to minimal stub");
            samples[..ALL_SILENT_STUB.min(total)].to_vec()
        }
        Some(end) if end == total => {
            // No trailing silence found.
            samples.to_vec()
        }
        Some(end) => {
            // Keep a 1.0 s hangover pad after the last audible content.
            let trimmed_end = (end + TAIL_PAD).min(total);
            let trimmed = samples[..trimmed_end].to_vec();
            tracing::info!(
                original_samples = total,
                trimmed_samples = trimmed.len(),
                removed_seconds = ((total - trimmed.len()) as f64 / 16_000.0 * 10.0).round() / 10.0,
                "trimmed trailing silence before transcription"
            );
            trimmed
        }
    }
}

/// Encode a 16 kHz mono PCM16 buffer as an in-memory WAV file.
///
/// Produces a RIFF/WAVE payload suitable for upload to any OpenAI-compatible
/// Whisper server. No extra heap allocations after the initial `Vec::with_capacity`.
pub fn write_pcm16_wav_bytes(samples: &[i16], sample_rate: u32) -> Vec<u8> {
    let data_len = (samples.len() * 2) as u32;
    let mut buf = Vec::with_capacity(44 + data_len as usize);

    // RIFF header
    buf.extend_from_slice(b"RIFF");
    buf.extend_from_slice(&(36 + data_len).to_le_bytes());
    buf.extend_from_slice(b"WAVE");

    // fmt chunk (PCM, mono, 16-bit)
    buf.extend_from_slice(b"fmt ");
    buf.extend_from_slice(&16u32.to_le_bytes()); // subchunk size
    buf.extend_from_slice(&1u16.to_le_bytes()); // PCM
    buf.extend_from_slice(&1u16.to_le_bytes()); // 1 channel
    buf.extend_from_slice(&sample_rate.to_le_bytes());
    let byte_rate = sample_rate * 2; // sample_rate * channels * bits_per_sample/8
    buf.extend_from_slice(&byte_rate.to_le_bytes());
    buf.extend_from_slice(&2u16.to_le_bytes()); // block align
    buf.extend_from_slice(&16u16.to_le_bytes()); // bits per sample

    // data chunk
    buf.extend_from_slice(b"data");
    buf.extend_from_slice(&data_len.to_le_bytes());
    for s in samples {
        buf.extend_from_slice(&s.to_le_bytes());
    }

    buf
}

#[cfg(test)]
mod wav_encode_tests {
    use super::*;

    #[test]
    fn encodes_header_and_data_length() {
        let samples = [0i16, 1, -1, 32767, -32768];
        let wav = write_pcm16_wav_bytes(&samples, 16000);
        // RIFF header
        assert_eq!(&wav[0..4], b"RIFF");
        // file size (36 + data)
        let file_size = u32::from_le_bytes(wav[4..8].try_into().unwrap());
        assert_eq!(file_size, 36 + 10);
        assert_eq!(&wav[8..12], b"WAVE");
        // data chunk length
        let data_len = u32::from_le_bytes(wav[40..44].try_into().unwrap());
        assert_eq!(data_len, 10);
        // total bytes
        assert_eq!(wav.len(), 44 + 10);
    }

    #[test]
    fn sample_rate_in_header_matches_input() {
        let wav = write_pcm16_wav_bytes(&[0i16; 4], 22050);
        let sr = u32::from_le_bytes(wav[24..28].try_into().unwrap());
        assert_eq!(sr, 22050);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use medical_core::types::AudioData;

    #[test]
    fn passthrough_16k_mono() {
        let samples: Vec<f32> = (0..160).map(|i| i as f32 / 160.0).collect();
        let audio = AudioData {
            samples: samples.clone(),
            sample_rate: 16_000,
            channels: 1,
        };
        let result = to_16k_mono_f32(&audio);
        assert_eq!(result.len(), samples.len());
        for (a, b) in result.iter().zip(samples.iter()) {
            assert!((a - b).abs() < 1e-6, "passthrough mismatch: {a} vs {b}");
        }
    }

    #[test]
    fn stereo_to_mono() {
        // L=1.0, R=0.0 interleaved: [1.0, 0.0, 1.0, 0.0, ...]
        let samples: Vec<f32> = (0..20)
            .map(|i| if i % 2 == 0 { 1.0 } else { 0.0 })
            .collect();
        let audio = AudioData {
            samples,
            sample_rate: 16_000,
            channels: 2,
        };
        let result = to_16k_mono_f32(&audio);
        assert_eq!(result.len(), 10);
        for &v in &result {
            assert!((v - 0.5).abs() < 1e-6, "stereo mix expected 0.5, got {v}");
        }
    }

    #[test]
    fn downsample_44100_to_16000() {
        let num_samples = 44_100usize;
        let samples: Vec<f32> = (0..num_samples).map(|i| (i as f32).sin()).collect();
        let audio = AudioData {
            samples,
            sample_rate: 44_100,
            channels: 1,
        };
        let result = to_16k_mono_f32(&audio);
        // Expected ~16000 samples. Rubato's polyphase resampler adds a small
        // amount of latency + chunk-padding at the boundary, so the output
        // length can differ by a few percent from the strict rate-ratio calc.
        // ±5% is well within the tolerance downstream callers need.
        let expected = (num_samples as f64 * 16_000.0 / 44_100.0).ceil() as usize;
        let delta = (result.len() as isize - expected as isize).unsigned_abs();
        assert!(
            delta * 100 <= expected * 5,
            "expected ~{expected} samples, got {} ({} off, >{}% delta)",
            result.len(),
            delta,
            5
        );
    }

    #[test]
    fn f32_to_i16_conversion() {
        let samples = vec![1.0f32, -1.0, 0.0, 0.5];
        let result = f32_to_i16(&samples);
        assert_eq!(result[0], 32_767);
        assert_eq!(result[1], -32_767);
        assert_eq!(result[2], 0);
        // 0.5 * 32767 = 16383.5 → truncates to 16383
        assert_eq!(result[3], 16_383);
    }

    #[test]
    fn empty_audio() {
        let audio = AudioData {
            samples: vec![],
            sample_rate: 44_100,
            channels: 1,
        };
        let resampled = to_16k_mono_f32(&audio);
        assert!(
            resampled.is_empty(),
            "expected empty output for empty input"
        );

        let converted = f32_to_i16(&[]);
        assert!(
            converted.is_empty(),
            "expected empty i16 output for empty input"
        );
    }

    #[test]
    fn trim_removes_trailing_silence() {
        // 3s loud + 2s silence = 80,000 samples at 16kHz
        let mut samples = vec![0.5f32; 48_000]; // 3s of speech
        samples.extend(vec![0.0f32; 32_000]); // 2s silence
        let trimmed = trim_trailing_silence(&samples, 0.01);
        assert!(
            trimmed.len() < samples.len(),
            "should have trimmed silence: {} vs {}",
            trimmed.len(),
            samples.len()
        );
        // Should keep 3s speech + 1.0s hangover pad = 64,000 samples
        assert!(
            trimmed.len() >= 48_000,
            "should keep the speech: got {}",
            trimmed.len()
        );
        assert!(
            trimmed.len() <= 64_000,
            "should keep speech + 1.0s hangover pad max: got {}",
            trimmed.len()
        );
    }

    #[test]
    fn trim_keeps_audio_without_trailing_silence() {
        // 2s loud, no silence
        let samples = vec![0.5f32; 32_000];
        let trimmed = trim_trailing_silence(&samples, 0.01);
        assert_eq!(
            trimmed.len(),
            samples.len(),
            "no trailing silence = unchanged"
        );
    }

    #[test]
    fn trim_preserves_short_audio() {
        // Shorter than 1 window
        let samples = vec![0.5f32; 100];
        let trimmed = trim_trailing_silence(&samples, 0.01);
        assert_eq!(trimmed.len(), samples.len(), "short audio unchanged");
    }

    #[test]
    fn trim_handles_all_silence() {
        // 5s of pure silence
        let samples = vec![0.0f32; 80_000];
        let trimmed = trim_trailing_silence(&samples, 0.01);
        // Should trim heavily but keep the tail pad
        assert!(
            trimmed.len() <= 8_000,
            "all-silence should be trimmed to ~tail pad: got {}",
            trimmed.len()
        );
    }

    /// 1 kHz sine at `amplitude`, `secs` long, 16 kHz mono.
    fn sine(amplitude: f32, secs: f32) -> Vec<f32> {
        let n = (16_000.0 * secs) as usize;
        (0..n)
            .map(|i| amplitude * (2.0 * std::f32::consts::PI * 1000.0 * i as f32 / 16_000.0).sin())
            .collect()
    }

    fn rms(samples: &[f32]) -> f32 {
        (samples.iter().map(|s| s * s).sum::<f32>() / samples.len() as f32).sqrt()
    }

    #[test]
    fn boost_leaves_loud_audio_untouched() {
        // -20 dBFS-ish speech: already well above the gate.
        let mut samples = sine(0.3, 2.0);
        let before = samples.clone();
        let gain = boost_quiet_audio(&mut samples);
        assert_eq!(gain, 1.0, "loud audio should not be boosted");
        assert_eq!(samples, before, "loud audio must be byte-identical");
    }

    #[test]
    fn boost_ignores_digital_silence() {
        let mut samples = vec![0.0f32; 32_000];
        let gain = boost_quiet_audio(&mut samples);
        assert_eq!(gain, 1.0, "pure zeros must not be amplified");
        assert!(samples.iter().all(|s| *s == 0.0), "no NaN from 0/0");
        // Empty buffer is a no-op too.
        let mut empty: Vec<f32> = Vec::new();
        assert_eq!(boost_quiet_audio(&mut empty), 1.0);
    }

    #[test]
    fn boost_caps_gain_on_near_silence() {
        // ~ -74 dBFS room tone: gain must clamp at MAX_BOOST_GAIN.
        let mut samples = sine(0.00028, 2.0);
        let before = rms(&samples);
        let gain = boost_quiet_audio(&mut samples);
        assert!(gain <= MAX_BOOST_GAIN + 1e-6, "gain must be capped: {gain}");
        assert!(
            (rms(&samples) - before * gain).abs() < 1e-6,
            "samples must be scaled by the returned gain"
        );
    }

    #[test]
    fn boost_lifts_quiet_speech_past_the_gate() {
        // Ultra-quiet virtual loopback recording (-64 dBFS RMS ≈ 0.00064):
        // sits under SILENCE_RMS (0.001) unboosted, clears it after boost.
        let mut samples = sine(0.0009, 3.0);
        assert!(
            reference_active_window_rms(&samples) < SILENCE_RMS,
            "fixture must sit under the gate"
        );
        let gain = boost_quiet_audio(&mut samples);
        assert!(gain > 1.0, "quiet speech must be boosted");
        assert!(
            reference_active_window_rms(&samples) >= SILENCE_RMS,
            "boosted audio must clear the gate"
        );
        // No clipping: the whole point is a clean gain, not a limiter.
        assert!(samples.iter().all(|s| s.abs() < 1.0), "boost must not clip");
    }

    #[test]
    fn quiet_recording_survives_trim_after_boost() {
        // The regression: boost + trim keeps all 3 s instead of stubbing it.
        let mut quiet = sine(0.0009, 3.0);
        let stubbed = trim_trailing_silence(&quiet, SILENCE_RMS);
        assert!(
            stubbed.len() <= 8_000,
            "unboosted ultra-quiet audio collapses to the stub: got {}",
            stubbed.len()
        );

        boost_quiet_audio(&mut quiet);
        let kept = trim_trailing_silence(&quiet, SILENCE_RMS);
        assert_eq!(
            kept.len(),
            quiet.len(),
            "boosted quiet audio should keep every sample, got {}",
            kept.len()
        );
    }

    #[test]
    fn boost_still_leaves_real_silence_a_stub() {
        // Boost must not rescue a genuinely silent recording into a full pass.
        let mut samples = sine(0.0001, 5.0); // -80 dBFS hiss
        boost_quiet_audio(&mut samples);
        let trimmed = trim_trailing_silence(&samples, SILENCE_RMS);
        assert!(
            trimmed.len() <= 8_000,
            "near-silence should still trim to the stub, got {}",
            trimmed.len()
        );
    }

    #[test]
    fn trim_preserves_speech_in_leading_partial_window() {
        // 1.5625 s clip (25,000 samples at 16 kHz): 200 ms windows backward from
        // 25,000 leave a leading partial window 0..2,600 (162.5 ms). Speech in
        // 1,000..2,500 followed by silence must survive trimming.
        let mut samples = vec![0.0_f32; 25_000];
        samples[1_000..2_500].fill(0.5);

        let trimmed = trim_trailing_silence(&samples, SILENCE_RMS);
        assert!(
            trimmed.len() >= 2_600,
            "speech in leading partial window must survive trimming, got {} samples",
            trimmed.len()
        );
        // Leading partial window ends at 2,600 + 16,000 (1.0 s) hangover = 18,600.
        assert_eq!(trimmed.len(), 18_600);
        assert!(
            trimmed[1_000..2_500].iter().all(|&s| s == 0.5),
            "speech samples must remain intact"
        );
    }

    #[test]
    fn trim_preserves_distant_quiet_patient_closing_after_loud_clinician() {
        // Clinician near mic (-16 dBFS, RMS ~0.15) -> boost_quiet_audio leaves gain=1.0.
        // Patient sits across the room and speaks quietly at -44 dBFS (amp ~0.009, RMS ~0.0063)
        // for 2 s, followed by a brief 200 ms closing word ("yes") and 3 s of silence.
        let mut samples = sine(0.22, 2.0); // loud clinician (0..2s)
        samples.extend(sine(0.009, 2.0)); // distant quiet patient (2..4s, -44 dBFS)
        samples.extend(vec![0.0; 6_400]); // 0.4 s pause
        samples.extend(sine(0.012, 0.2)); // 200 ms closing word
        let speech_end = samples.len();
        samples.extend(vec![0.0; 48_000]); // 3 s trailing silence

        let gain = boost_quiet_audio(&mut samples);
        assert_eq!(gain, 1.0, "loud clinician means no global boost");

        let trimmed = trim_trailing_silence(&samples, SILENCE_RMS);
        assert!(
            trimmed.len() >= speech_end,
            "distant quiet patient closing remarks must not be truncated: kept {} < speech_end {}",
            trimmed.len(),
            speech_end
        );
        assert!(
            trimmed.len() < samples.len(),
            "trailing 3 s silence after closing remarks should still be trimmed"
        );
    }

    #[test]
    fn boost_clamps_transients_and_sanitizes_non_finite_samples() {
        // Quiet recording with a sharp impulse spike and NaN/Inf corrupt samples.
        let mut samples = sine(0.003, 2.0);
        samples[100] = 0.8; // sharp transient (single sample barely moves 1s RMS)
        samples[200] = f32::NAN;
        samples[300] = f32::INFINITY;
        samples[400] = f32::NEG_INFINITY;

        let gain = boost_quiet_audio(&mut samples);
        assert!(gain > 1.0, "quiet recording should still be boosted");
        assert!(
            samples
                .iter()
                .all(|s| s.is_finite() && (-1.0..=1.0).contains(s)),
            "boosted output must be finite and clamped to [-1.0, 1.0]"
        );
        assert_eq!(samples[100], 1.0, "transient spike must clamp at 1.0");
        assert_eq!(samples[200], 0.0, "NaN must sanitize to 0.0");
        assert_eq!(samples[300], 0.0, "+Inf must sanitize to 0.0");
        assert_eq!(samples[400], 0.0, "-Inf must sanitize to 0.0");
    }

    #[test]
    fn trim_ignores_nan_samples_in_audible_window() {
        let mut samples = vec![0.5f32; 32_000];
        samples[30_000] = f32::NAN; // would poison raw RMS into NaN
        let trimmed = trim_trailing_silence(&samples, SILENCE_RMS);
        assert_eq!(
            trimmed.len(),
            samples.len(),
            "NaN sample inside audible window must not falsely classify it as silence"
        );
    }

    #[test]
    fn zero_sample_rate_and_zero_channels_return_empty_instead_of_corrupt_passthrough() {
        let zero_rate = AudioData {
            samples: vec![0.5; 1000],
            sample_rate: 0,
            channels: 1,
        };
        assert!(to_16k_mono_f32(&zero_rate).is_empty());

        let zero_ch = AudioData {
            samples: vec![0.5; 1000],
            sample_rate: 16_000,
            channels: 0,
        };
        assert!(to_16k_mono_f32(&zero_ch).is_empty());
    }

    #[test]
    fn upsample_8k_to_16k_does_not_append_excessive_trailing_silence() {
        // 0.6 s at 8 kHz = 4,800 samples -> should yield ~9,600 samples at 16 kHz,
        // NOT ~16,384 samples from untrimmed zero-padded chunk flush.
        let samples = vec![0.25f32; 4_800];
        let audio = AudioData {
            samples,
            sample_rate: 8_000,
            channels: 1,
        };
        let out = to_16k_mono_f32(&audio);
        let expected = 9_600usize;
        let delta = (out.len() as isize - expected as isize).unsigned_abs();
        assert!(
            delta <= 32,
            "expected ~{expected} samples, got {} (delta {delta})",
            out.len()
        );
    }

    #[test]
    fn boost_quiet_audio_ignores_single_mic_thump_via_percentile() {
        // 1 s loud mic-placement thump (amp 0.35, RMS ~0.25) followed by 15 s
        // of quiet speech (amp 0.0028, RMS ~0.002). Previously loudest_window_rms
        // saw 0.25 and returned gain = 1.0; p95 of active windows ignores the
        // single transient and boosts the quiet consult.
        let mut samples = sine(0.35, 1.0);
        samples.extend(sine(0.0028, 15.0));

        let gain = boost_quiet_audio(&mut samples);
        assert!(
            gain > 1.5,
            "single 1 s thump must not disable boost for quiet consult; got gain={gain}"
        );
        assert!(
            samples
                .iter()
                .all(|s| s.is_finite() && (-1.0..=1.0).contains(s)),
            "clamped finite output"
        );
        let trimmed = trim_trailing_silence(&samples, SILENCE_RMS);
        assert_eq!(trimmed.len(), samples.len());
    }

    #[test]
    fn trim_trailing_silence_aligned_with_0_001_floor_preserves_quiet_consult() {
        assert_eq!(SILENCE_RMS, 0.001);
        // Sustained loud clinician (3 s) forces gain == 1.0, followed by quiet
        // patient speech at RMS ~0.0015 (above stop-time 0.001 floor, below old
        // 0.0025 SILENCE_RMS) + 3 s of trailing digital silence.
        let mut samples = sine(0.25, 3.0);
        samples.extend(sine(0.0021, 3.0)); // RMS ≈ 0.00148 > 0.001
        let speech_end = samples.len();
        samples.extend(vec![0.0; 48_000]);

        let gain = boost_quiet_audio(&mut samples);
        assert_eq!(gain, 1.0);

        let trimmed = trim_trailing_silence(&samples, SILENCE_RMS);
        assert!(
            trimmed.len() >= speech_end,
            "quiet speech above 0.001 floor must survive trim: kept {} < {speech_end}",
            trimmed.len()
        );
        assert!(trimmed.len() < samples.len());
    }
}
