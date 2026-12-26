//! Real-time microphone capture via cpal.
//!
//! Opens an input stream on a selected audio device, pushes samples through a
//! lock-free ring buffer into a drain thread that writes a 32-bit float WAV
//! file and emits downsampled waveform snapshots for UI visualization.

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use cpal::traits::{DeviceTrait, StreamTrait};
use ringbuf::HeapRb;
use ringbuf::traits::{Consumer, Producer, Split};

use crate::{AudioError, AudioResult};

// ──────────────────────────────────────────────────────────────────────────────
// Configuration
// ──────────────────────────────────────────────────────────────────────────────

/// Configuration for the capture pipeline.
#[derive(Debug, Clone)]
pub struct CaptureConfig {
    /// Sample rate in Hz (default 16 000).
    pub sample_rate: u32,
    /// Number of channels (default 1 — mono).
    pub channels: u16,
    /// Ring-buffer capacity in frames (default 4 096).
    pub buffer_size: usize,
}

impl Default for CaptureConfig {
    fn default() -> Self {
        Self {
            sample_rate: 16_000,
            channels: 1,
            buffer_size: 4_096,
        }
    }
}

// ──────────────────────────────────────────────────────────────────────────────
// Capture health watchdog
// ──────────────────────────────────────────────────────────────────────────────

/// A chunk (≈50 ms of audio) counts as "sound" when its RMS reaches this
/// level or a single sample reaches `SOUND_CHUNK_PEAK`. Tuned well below
/// conversational speech (typical RMS 0.02–0.3) and at/above room noise.
pub const SOUND_CHUNK_RMS: f32 = 0.002;
pub const SOUND_CHUNK_PEAK: f32 = 0.02;

/// Maximum payload bytes for a standard 32-bit RIFF WAV file, leaving 1 KiB of
/// headroom for RIFF/fmt/data headers so `hound`'s 32-bit `data_bytes_written`
/// counter can never overflow `u32::MAX` (4 GiB). Matches `convert.rs`.
const MAX_WAV_DATA_BYTES: u64 = (u32::MAX as u64) - 1024;

/// Maximum number of 32-bit float samples that fit within [`MAX_WAV_DATA_BYTES`].
const MAX_WAV_SAMPLES: u64 = MAX_WAV_DATA_BYTES / std::mem::size_of::<f32>() as u64;

#[inline]
fn sanitize_sample(s: f32) -> f32 {
    if s.is_finite() { s } else { 0.0 }
}

/// Peak and sum-of-squares over a sample slice (the shared stats kernel for
/// the watchdog and the device probe). Non-finite (`NaN`/`±Inf`) samples are
/// sanitized to `0.0` so a driver glitch can never poison `peak`/`rms`.
fn sample_stats(samples: &[f32]) -> (f32, f64) {
    let mut peak = 0.0f32;
    let mut sum_sq = 0.0f64;
    for &raw in samples {
        let s = sanitize_sample(raw);
        let a = s.abs();
        if a > peak {
            peak = a;
        }
        sum_sq += (s as f64) * (s as f64);
    }
    (peak, sum_sq)
}

/// Whether a chunk should count as captured speech/signal for the watchdog.
fn chunk_qualifies_as_sound(chunk: &[f32]) -> bool {
    if chunk.is_empty() {
        return false;
    }
    let (peak, sum_sq) = sample_stats(chunk);
    let rms = (sum_sq / chunk.len() as f64).sqrt() as f32;
    rms >= SOUND_CHUNK_RMS || peak >= SOUND_CHUNK_PEAK
}

/// Live signal-health accumulator for an in-progress capture.
///
/// The drain thread is the single writer (one `note_*` call per ~50 ms
/// chunk); the capture-stream error callback records errors non-blockingly
/// via `try_lock` + atomic fallback flags (never blocking or logging on the
/// real-time audio thread), and the drain thread flushes any pending stream
/// error to `tracing::error!`. Updated stats are pure numbers — levels and
/// timestamps, never audio content — so they are safe to log and emit under
/// the app's PHI rules.
pub struct CaptureHealth {
    started_at: Instant,
    actual_rate: u32,
    actual_channels: u16,
    is_paused: Arc<AtomicBool>,
    inner: Mutex<HealthInner>,
    /// Set atomically by the real-time cpal error callback so a stream error
    /// is never lost even if `inner` is briefly contended during `try_lock()`.
    stream_error_seen: AtomicBool,
    /// Set once `inner.stream_error` has been populated (first-wins fast path).
    stream_error_recorded: AtomicBool,
    /// Signals the drain thread to log the stream error off the RT thread.
    stream_error_unlogged: AtomicBool,
    /// Total number of samples dropped in the real-time cpal audio callback
    /// because the lock-free ring buffer was full. Wait-free `Relaxed` add.
    overrun_samples: AtomicUsize,
}

#[derive(Default)]
struct HealthInner {
    peak: f32,
    sum_sq: f64,
    total_samples: u64,
    /// Active (pause-excluded) elapsed offset when the first sound-qualifying
    /// chunk arrived.
    first_sound_active: Option<Duration>,
    /// Active (pause-excluded) elapsed offset when the most recent
    /// sound-qualifying chunk arrived.
    last_sound_active: Option<Duration>,
    /// Active (pause-excluded) elapsed offset when the device last delivered
    /// any samples.
    last_data_active: Option<Duration>,
    /// When the current pause began, if paused.
    paused_at: Option<Instant>,
    /// Total time spent in completed pause intervals.
    accumulated_pause: Duration,
    /// Wall-clock timestamp of the most recent resume.
    resumed_at: Option<Instant>,
    /// Active (pause-excluded) elapsed offset at the most recent resume —
    /// resets staleness grace for data/sound recorded before the pause so
    /// resuming never fires an immediate false silence/dead-mic banner.
    resumed_active: Option<Duration>,
    stream_error: Option<String>,
    write_error: Option<String>,
}

impl HealthInner {
    /// Active (pause-excluded) time elapsed between `started_at` and `now`.
    fn active_elapsed(&self, started_at: Instant, now: Instant) -> Duration {
        let wall = now.saturating_duration_since(started_at);
        let current_pause = self
            .paused_at
            .map(|p| now.saturating_duration_since(p))
            .unwrap_or(Duration::ZERO);
        let total_pause = self.accumulated_pause.saturating_add(current_pause);
        wall.saturating_sub(total_pause)
    }
}

/// Point-in-time view of a capture's signal health.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct CaptureHealthSnapshot {
    /// True while the user has capture paused (suppresses data/silence alerts).
    pub paused: bool,
    /// Active wall-clock time since capture start (excludes pauses).
    pub elapsed_secs: f64,
    /// Sample-derived audio duration (excludes pauses — no samples flow then).
    pub duration_secs: f64,
    /// Active (pause-excluded) span between the first and last chunk that
    /// qualified as signal.
    pub signal_secs: Option<f64>,
    /// Maximum absolute sample so far (0.0–1.0 for float PCM).
    pub peak: f32,
    /// Root-mean-square level over all captured samples.
    pub rms: f32,
    pub total_samples: u64,
    /// Whether any chunk has qualified as signal yet.
    pub has_signal: bool,
    /// Active seconds since the device last delivered ANY samples (excludes
    /// pauses and resets grace on resume; None = never).
    pub secs_since_last_data: Option<f64>,
    /// Active seconds since the last chunk that qualified as signal (excludes
    /// pauses and resets grace on resume; None = never).
    pub secs_since_last_sound: Option<f64>,
    /// First OS-level stream error, if the capture callback reported one.
    pub stream_error: Option<String>,
    /// First WAV-file write failure (disk full, unwritable recordings
    /// folder, failed finalize). The capture keeps draining so health
    /// events continue, but the file on disk is empty or truncated.
    pub write_error: Option<String>,
    /// Total samples dropped in the real-time audio callback because the ring
    /// buffer was full (0 under healthy scheduling).
    pub overrun_samples: usize,
}

impl CaptureHealth {
    fn new(actual_rate: u32, actual_channels: u16, is_paused: Arc<AtomicBool>) -> Self {
        Self {
            started_at: Instant::now(),
            actual_rate,
            actual_channels,
            is_paused,
            inner: Mutex::new(HealthInner::default()),
            stream_error_seen: AtomicBool::new(false),
            stream_error_recorded: AtomicBool::new(false),
            stream_error_unlogged: AtomicBool::new(false),
            overrun_samples: AtomicUsize::new(0),
        }
    }

    /// Record samples dropped by the real-time cpal callback when the ring
    /// buffer was full. Wait-free so it is safe on the RT audio thread.
    fn note_overrun(&self, dropped: usize) {
        if dropped > 0 {
            self.overrun_samples.fetch_add(dropped, Ordering::Relaxed);
        }
    }

    /// Record that capture paused at `now` (idempotent if already paused).
    pub(crate) fn note_pause(&self, now: Instant) {
        if let Ok(mut inner) = self.inner.lock()
            && inner.paused_at.is_none()
        {
            inner.paused_at = Some(now);
        }
    }

    /// Record that capture resumed at `now`, folding the finished pause
    /// interval into `accumulated_pause` and anchoring the post-resume
    /// freshness grace window. Idempotent no-op if not currently paused.
    pub(crate) fn note_resume(&self, now: Instant) {
        if let Ok(mut inner) = self.inner.lock()
            && let Some(paused_at) = inner.paused_at.take()
        {
            inner.accumulated_pause = inner
                .accumulated_pause
                .saturating_add(now.saturating_duration_since(paused_at));
            let active = inner.active_elapsed(self.started_at, now);
            inner.resumed_at = Some(now);
            inner.resumed_active = Some(active);
        }
    }

    /// Record that the device delivered samples (any content, including
    /// digital silence) at `now`.
    fn note_data(&self, now: Instant) {
        if let Ok(mut inner) = self.inner.lock() {
            let active = inner.active_elapsed(self.started_at, now);
            inner.last_data_active = Some(active);
        }
    }

    /// Fold a chunk into the running stats; updates first/last-sound when
    /// the chunk qualifies as signal.
    fn note_chunk(&self, chunk: &[f32], now: Instant) {
        if let Ok(mut inner) = self.inner.lock() {
            let (peak, sum_sq) = sample_stats(chunk);
            if peak > inner.peak {
                inner.peak = peak;
            }
            inner.sum_sq += sum_sq;
            inner.total_samples += chunk.len() as u64;
            if chunk_qualifies_as_sound(chunk) {
                let active = inner.active_elapsed(self.started_at, now);
                if inner.first_sound_active.is_none() {
                    inner.first_sound_active = Some(active);
                }
                inner.last_sound_active = Some(active);
            }
        }
    }

    /// Record an OS-level stream error from the real-time cpal error callback.
    ///
    /// Strictly non-blocking: uses `try_lock()` and atomic flags so the
    /// real-time audio thread never blocks on a mutex or calls `tracing::*`.
    /// If `inner` is momentarily contended, `stream_error_seen` ensures a
    /// fallback message is still surfaced by `snapshot()` and logged by the
    /// drain thread via [`flush_stream_error_log`](Self::flush_stream_error_log).
    fn note_stream_error(&self, message: String) {
        if self.stream_error_recorded.load(Ordering::Acquire) {
            return;
        }
        self.stream_error_seen.store(true, Ordering::Release);
        self.stream_error_unlogged.store(true, Ordering::Release);
        if let Ok(mut inner) = self.inner.try_lock() {
            if inner.stream_error.is_none() {
                inner.stream_error = Some(message);
            }
            self.stream_error_recorded.store(true, Ordering::Release);
        }
    }

    /// Log any pending cpal stream error from the non-real-time drain thread.
    fn flush_stream_error_log(&self) {
        if !self.stream_error_unlogged.swap(false, Ordering::AcqRel) {
            return;
        }
        let message = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if inner.stream_error.is_none() {
                inner.stream_error = Some("cpal input stream error".to_string());
            }
            self.stream_error_recorded.store(true, Ordering::Release);
            inner.stream_error.clone()
        };
        if let Some(err_msg) = message {
            tracing::error!("cpal input stream error: {err_msg}");
        }
    }

    /// Record the first WAV write failure (see `CaptureHealthSnapshot::
    /// write_error`). First-wins, same as stream errors.
    fn note_write_error(&self, message: String) {
        if let Ok(mut inner) = self.inner.lock()
            && inner.write_error.is_none()
        {
            inner.write_error = Some(message);
        }
    }

    /// Compute the current snapshot. Call after the drain thread has joined
    /// for the authoritative final stats.
    pub fn snapshot(&self, now: Instant) -> CaptureHealthSnapshot {
        // A poisoned lock means the drain thread panicked — report what the
        // default (zeroed) state implies: no signal ever seen.
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let active_now = inner.active_elapsed(self.started_at, now);
        let elapsed_secs = active_now.as_secs_f64();
        let duration_secs = inner.total_samples as f64
            / (self.actual_rate as f64 * self.actual_channels.max(1) as f64);
        // For staleness counters (`secs_since_last_data` / `secs_since_last_sound`),
        // anchor pre-resume timestamps at `resumed_active` so resuming after a
        // pause starts with a clean grace window instead of immediately firing
        // stale silence or dead-mic alerts.
        let resumed_floor = inner
            .resumed_at
            .filter(|&r| now >= r)
            .and(inner.resumed_active);
        let active_since = |last_active: Duration| -> f64 {
            let effective_anchor = match resumed_floor {
                Some(resumed) if last_active < resumed => resumed,
                _ => last_active,
            };
            active_now.saturating_sub(effective_anchor).as_secs_f64()
        };
        CaptureHealthSnapshot {
            paused: self.is_paused.load(Ordering::Acquire),
            elapsed_secs,
            duration_secs,
            signal_secs: inner
                .first_sound_active
                .zip(inner.last_sound_active)
                .map(|(first, last)| last.saturating_sub(first).as_secs_f64()),
            peak: inner.peak,
            rms: if inner.total_samples > 0 {
                (inner.sum_sq / inner.total_samples as f64).sqrt() as f32
            } else {
                0.0
            },
            total_samples: inner.total_samples,
            has_signal: inner.first_sound_active.is_some(),
            secs_since_last_data: inner.last_data_active.map(active_since),
            secs_since_last_sound: inner.last_sound_active.map(active_since),
            stream_error: inner.stream_error.clone().or_else(|| {
                self.stream_error_seen
                    .load(Ordering::Acquire)
                    .then(|| "cpal input stream error".to_string())
            }),
            write_error: inner.write_error.clone(),
            overrun_samples: self.overrun_samples.load(Ordering::Relaxed),
        }
    }
}

// ──────────────────────────────────────────────────────────────────────────────
// CaptureHandle
// ──────────────────────────────────────────────────────────────────────────────

/// A handle to an in-progress audio capture session.
///
/// Dropping the handle stops capture and joins the drain thread.
pub struct CaptureHandle {
    is_paused: Arc<AtomicBool>,
    stop_flag: Arc<AtomicBool>,
    drain_thread: Option<thread::JoinHandle<()>>,
    // Kept in an Option so `do_stop()` can pause and drop the cpal stream
    // BEFORE signalling `stop_flag` and joining `drain_thread`.
    stream: Option<cpal::Stream>,
    /// Shared watchdog stats — keeps accumulating until the drain thread
    /// joins; `health()` clones the Arc so callers can read a final
    /// snapshot after `stop()` consumed the handle.
    health: Arc<CaptureHealth>,
    /// Negotiated capture sample rate (Hz).
    actual_rate: u32,
    /// Negotiated capture channel count.
    actual_channels: u16,
    /// Optional non-blocking tap sender receiving copies of raw interleaved f32
    /// drain chunks (e.g. for live streaming diarization). Never stalls WAV I/O.
    audio_tap: Arc<Mutex<Option<mpsc::SyncSender<Vec<f32>>>>>,
    /// Fast-path indicator for whether `audio_tap` currently holds `Some(_)`.
    /// Avoids mutex locks and spurious `try_lock` drop counts when no tap is
    /// attached.
    tap_attached: Arc<AtomicBool>,
    /// Count of tap chunks dropped because the bounded tap channel was full.
    tap_dropped_chunks: Arc<AtomicUsize>,
}

impl CaptureHandle {
    /// Arc handle to this capture's health accumulator.
    pub fn health(&self) -> Arc<CaptureHealth> {
        Arc::clone(&self.health)
    }

    /// Negotiated capture sample rate in Hz.
    pub fn sample_rate(&self) -> u32 {
        self.actual_rate
    }

    /// Negotiated capture channel count.
    pub fn channels(&self) -> u16 {
        self.actual_channels
    }

    /// Attach, replace, or clear the optional non-blocking raw PCM audio tap.
    ///
    /// Chunks are delivered from the drain thread via `try_send`: if the
    /// bounded channel is full, the tap chunk is dropped silently (and counted
    /// in [`tap_dropped_chunks`](Self::tap_dropped_chunks)) without stalling
    /// WAV recording. Passing `None` detaches the tap immediately.
    pub fn set_audio_tap(&self, tap: Option<mpsc::SyncSender<Vec<f32>>>) {
        let attached = tap.is_some();
        let mut guard = self
            .audio_tap
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *guard = tap;
        self.tap_attached.store(attached, Ordering::Release);
    }

    /// Number of raw audio tap chunks dropped due to back-pressure on the
    /// bounded tap channel.
    pub fn tap_dropped_chunks(&self) -> usize {
        self.tap_dropped_chunks.load(Ordering::Relaxed)
    }

    /// Pause audio capture (samples are discarded while paused).
    pub fn pause(&self) {
        self.is_paused.store(true, Ordering::SeqCst);
        self.health.note_pause(Instant::now());
    }

    /// Resume audio capture after a pause.
    pub fn resume(&self) {
        // Update pause accounting BEFORE clearing `is_paused` so a concurrent
        // 1 Hz health snapshot cannot observe `paused == false` with stale
        // pre-pause timers.
        self.health.note_resume(Instant::now());
        self.is_paused.store(false, Ordering::SeqCst);
    }

    /// Stop capture and flush the remaining samples to the WAV file.
    ///
    /// Calling `stop()` is equivalent to dropping the handle, but gives you
    /// an explicit place to handle any panic from the drain thread.
    pub fn stop(mut self) {
        self.do_stop();
    }

    fn do_stop(&mut self) {
        // Pause and drop the cpal stream BEFORE setting `stop_flag` and
        // joining `drain_thread`. Otherwise callbacks can keep filling the
        // ring buffer faster than the drain thread empties it (livelock), or
        // push trailing samples after the drain thread exits (silent loss).
        if let Some(stream) = self.stream.take() {
            let _ = stream.pause();
            drop(stream);
        }
        self.stop_flag.store(true, Ordering::Release);
        if let Some(handle) = self.drain_thread.take() {
            let _ = handle.join();
        }
        // Release any retained tap sender so downstream receivers observe EOF
        // cleanly as soon as stop() finishes.
        self.tap_attached.store(false, Ordering::Release);
        let mut guard = self
            .audio_tap
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *guard = None;
    }
}

/// Forward a drained batch of interleaved `f32` PCM samples to an optional
/// non-blocking tap channel.
///
/// Never blocks or affects WAV recording:
/// - `None` tap performs zero allocations.
/// - `Full` drops the chunk silently and increments `dropped`.
/// - `Disconnected` clears the tap slot silently so future batches skip work.
fn forward_audio_tap(
    tap_attached: &AtomicBool,
    tap_slot: &Mutex<Option<mpsc::SyncSender<Vec<f32>>>>,
    dropped: &AtomicUsize,
    samples: &[f32],
) {
    if samples.is_empty() || !tap_attached.load(Ordering::Acquire) {
        return;
    }
    let Ok(mut guard) = tap_slot.try_lock() else {
        dropped.fetch_add(1, Ordering::Relaxed);
        return;
    };
    let disconnect = match guard.as_ref() {
        Some(tx) => match tx.try_send(samples.to_vec()) {
            Ok(()) => false,
            Err(mpsc::TrySendError::Full(_)) => {
                dropped.fetch_add(1, Ordering::Relaxed);
                false
            }
            Err(mpsc::TrySendError::Disconnected(_)) => true,
        },
        None => false,
    };
    if disconnect {
        *guard = None;
        tap_attached.store(false, Ordering::Release);
    }
}

impl Drop for CaptureHandle {
    fn drop(&mut self) {
        self.do_stop();
    }
}

// ──────────────────────────────────────────────────────────────────────────────
// Public API
// ──────────────────────────────────────────────────────────────────────────────

/// Sample formats we can build a `cpal` input stream for and convert to `f32`.
fn is_supported_sample_format(fmt: cpal::SampleFormat) -> bool {
    matches!(
        fmt,
        cpal::SampleFormat::F32
            | cpal::SampleFormat::I16
            | cpal::SampleFormat::U16
            | cpal::SampleFormat::I32
            | cpal::SampleFormat::U32
            | cpal::SampleFormat::I8
            | cpal::SampleFormat::U8
            | cpal::SampleFormat::F64
    )
}

/// Pure selection kernel for [`negotiate_stream_config`]: chooses the best
/// `(StreamConfig, SampleFormat)` from a device's supported config ranges.
///
/// Format priority: `F32` (native, zero conversion), then `I16` (most common on
/// Linux ALSA USB mics and Bluetooth HFP headsets), then `U16`, then any other
/// supported format we can convert to `f32`. Within the chosen format pool,
/// tries the requested sample rate first, then common rates, then the first
/// range's max rate.
fn select_stream_config(
    all_supported: &[cpal::SupportedStreamConfigRange],
    desired: &CaptureConfig,
) -> Option<(cpal::StreamConfig, cpal::SampleFormat)> {
    let pick_pool = |fmt: cpal::SampleFormat| -> Vec<&cpal::SupportedStreamConfigRange> {
        all_supported
            .iter()
            .filter(|r| r.sample_format() == fmt)
            .collect()
    };

    let pool: Vec<&cpal::SupportedStreamConfigRange> = {
        let f32_pool = pick_pool(cpal::SampleFormat::F32);
        if !f32_pool.is_empty() {
            f32_pool
        } else {
            let i16_pool = pick_pool(cpal::SampleFormat::I16);
            if !i16_pool.is_empty() {
                i16_pool
            } else {
                let u16_pool = pick_pool(cpal::SampleFormat::U16);
                if !u16_pool.is_empty() {
                    u16_pool
                } else {
                    all_supported
                        .iter()
                        .filter(|r| is_supported_sample_format(r.sample_format()))
                        .collect()
                }
            }
        }
    };

    if pool.is_empty() {
        return None;
    }

    // Rates to try, in priority order: requested rate first, then common rates.
    let candidate_rates: &[u32] = &[desired.sample_rate, 48_000, 44_100, 16_000, 22_050, 96_000];

    fn pick_best_channel_range<'a>(
        candidates: &[&'a cpal::SupportedStreamConfigRange],
        desired_channels: u16,
    ) -> Option<&'a cpal::SupportedStreamConfigRange> {
        // Prefer exact match for `desired.channels` (default 1 = mono);
        // otherwise select the smallest channel count so multi-channel
        // interfaces (e.g. 8ch USB) don't needlessly inflate WAV size and
        // dilute mono mic RMS.
        if let Some(exact) = candidates
            .iter()
            .copied()
            .find(|r| r.channels() == desired_channels)
        {
            return Some(exact);
        }
        candidates.iter().copied().min_by_key(|r| r.channels())
    }

    for &rate in candidate_rates {
        let rate_matches: Vec<&cpal::SupportedStreamConfigRange> = pool
            .iter()
            .copied()
            .filter(|r| r.min_sample_rate().0 <= rate && rate <= r.max_sample_rate().0)
            .collect();
        if let Some(range) = pick_best_channel_range(&rate_matches, desired.channels) {
            return Some((
                cpal::StreamConfig {
                    channels: range.channels(),
                    sample_rate: cpal::SampleRate(rate),
                    buffer_size: cpal::BufferSize::Default,
                },
                range.sample_format(),
            ));
        }
    }

    // If none of the candidate rates match, pick the best channel-matching
    // range from the pool at its max sample rate.
    let fallback = pick_best_channel_range(&pool, desired.channels)?;
    Some((
        cpal::StreamConfig {
            channels: fallback.channels(),
            sample_rate: fallback.max_sample_rate(),
            buffer_size: cpal::BufferSize::Default,
        },
        fallback.sample_format(),
    ))
}

/// Negotiate a supported `(StreamConfig, SampleFormat)` from the device.
///
/// Tries the requested sample rate first, then falls back to common rates
/// (48 kHz, 44.1 kHz, 16 kHz) and finally the device's default config.
///
/// Two device-side constraints cpal is strict about (especially on Windows
/// WASAPI and Linux ALSA, where this otherwise surfaces as the unhelpful
/// "stream configuration is not supported by the device" error):
/// - The capture/probe stream MUST be built with the exact sample type matching
///   the negotiated `SampleFormat`. We prefer `F32` when available and convert
///   integer formats (`I16`, `U16`, etc.) to `f32` in the callback.
/// - The channel count in the returned `StreamConfig` MUST equal the
///   matched range's `channels()`. Asking for mono on a stereo-only
///   device fails. Downstream `audio_prep::to_mono` mixes multi-channel
///   captures down for transcription, so returning the device's native
///   channel count is safe.
fn negotiate_stream_config(
    device: &cpal::Device,
    desired: &CaptureConfig,
) -> AudioResult<(cpal::StreamConfig, cpal::SampleFormat)> {
    let all_supported: Vec<cpal::SupportedStreamConfigRange> = device
        .supported_input_configs()
        .map_err(|e| AudioError::Capture(format!("Cannot query device configs: {e}")))?
        .collect();

    if let Some(selected) = select_stream_config(&all_supported, desired) {
        return Ok(selected);
    }

    // Last resort: ask cpal for its own default.
    device
        .default_input_config()
        .map(|c| {
            let fmt = c.sample_format();
            (c.into(), fmt)
        })
        .map_err(|e| AudioError::Capture(format!("No supported configs: {e}")))
}

/// Push converted samples of any `cpal::Sample` type into an `f32` ring-buffer
/// producer without heap allocation on the real-time audio callback thread.
/// Returns the number of samples dropped due to ring-buffer overrun.
fn push_converted_samples<T, P>(prod: &mut P, data: &[T]) -> usize
where
    T: cpal::SizedSample,
    f32: cpal::FromSample<T>,
    P: Producer<Item = f32>,
{
    let pushed = prod.push_iter(data.iter().map(|&s| s.to_sample::<f32>()));
    data.len().saturating_sub(pushed)
}

fn build_capture_stream_f32<P>(
    device: &cpal::Device,
    stream_config: &cpal::StreamConfig,
    mut prod: P,
    is_paused_cb: Arc<AtomicBool>,
    health_error_cb: Arc<CaptureHealth>,
) -> AudioResult<cpal::Stream>
where
    P: Producer<Item = f32> + Send + 'static,
{
    let health_data_cb = Arc::clone(&health_error_cb);
    device
        .build_input_stream(
            stream_config,
            move |data: &[f32], _info: &cpal::InputCallbackInfo| {
                if is_paused_cb.load(Ordering::Relaxed) {
                    return;
                }
                // Push as many samples as fit; record dropped count when the
                // ring buffer is full (wait-free atomic add on RT thread).
                let pushed = prod.push_slice(data);
                let dropped = data.len().saturating_sub(pushed);
                if dropped > 0 {
                    health_data_cb.note_overrun(dropped);
                }
            },
            move |err| {
                // Never block or log inside the real-time audio error callback:
                // record non-blockingly and let the drain thread log it.
                health_error_cb.note_stream_error(err.to_string());
            },
            None,
        )
        .map_err(|e| AudioError::Capture(e.to_string()))
}

fn build_capture_stream_converted<T, P>(
    device: &cpal::Device,
    stream_config: &cpal::StreamConfig,
    mut prod: P,
    is_paused_cb: Arc<AtomicBool>,
    health_error_cb: Arc<CaptureHealth>,
) -> AudioResult<cpal::Stream>
where
    T: cpal::SizedSample,
    f32: cpal::FromSample<T>,
    P: Producer<Item = f32> + Send + 'static,
{
    let health_data_cb = Arc::clone(&health_error_cb);
    device
        .build_input_stream(
            stream_config,
            move |data: &[T], _info: &cpal::InputCallbackInfo| {
                if is_paused_cb.load(Ordering::Relaxed) {
                    return;
                }
                let dropped = push_converted_samples(&mut prod, data);
                if dropped > 0 {
                    health_data_cb.note_overrun(dropped);
                }
            },
            move |err| {
                health_error_cb.note_stream_error(err.to_string());
            },
            None,
        )
        .map_err(|e| AudioError::Capture(e.to_string()))
}

fn build_capture_stream<P>(
    device: &cpal::Device,
    stream_config: &cpal::StreamConfig,
    sample_format: cpal::SampleFormat,
    prod: P,
    is_paused_cb: Arc<AtomicBool>,
    health_error_cb: Arc<CaptureHealth>,
) -> AudioResult<cpal::Stream>
where
    P: Producer<Item = f32> + Send + 'static,
{
    match sample_format {
        cpal::SampleFormat::F32 => {
            build_capture_stream_f32(device, stream_config, prod, is_paused_cb, health_error_cb)
        }
        cpal::SampleFormat::I16 => build_capture_stream_converted::<i16, _>(
            device,
            stream_config,
            prod,
            is_paused_cb,
            health_error_cb,
        ),
        cpal::SampleFormat::U16 => build_capture_stream_converted::<u16, _>(
            device,
            stream_config,
            prod,
            is_paused_cb,
            health_error_cb,
        ),
        cpal::SampleFormat::I32 => build_capture_stream_converted::<i32, _>(
            device,
            stream_config,
            prod,
            is_paused_cb,
            health_error_cb,
        ),
        cpal::SampleFormat::U32 => build_capture_stream_converted::<u32, _>(
            device,
            stream_config,
            prod,
            is_paused_cb,
            health_error_cb,
        ),
        cpal::SampleFormat::I8 => build_capture_stream_converted::<i8, _>(
            device,
            stream_config,
            prod,
            is_paused_cb,
            health_error_cb,
        ),
        cpal::SampleFormat::U8 => build_capture_stream_converted::<u8, _>(
            device,
            stream_config,
            prod,
            is_paused_cb,
            health_error_cb,
        ),
        cpal::SampleFormat::F64 => build_capture_stream_converted::<f64, _>(
            device,
            stream_config,
            prod,
            is_paused_cb,
            health_error_cb,
        ),
        other => Err(AudioError::Capture(format!(
            "Unsupported input sample format: {other:?}"
        ))),
    }
}

fn build_probe_stream_converted<T, P>(
    device: &cpal::Device,
    stream_config: &cpal::StreamConfig,
    mut prod: P,
    probe_error: Arc<AtomicBool>,
) -> AudioResult<cpal::Stream>
where
    T: cpal::SizedSample,
    f32: cpal::FromSample<T>,
    P: Producer<Item = f32> + Send + 'static,
{
    device
        .build_input_stream(
            stream_config,
            move |data: &[T], _info: &cpal::InputCallbackInfo| {
                push_converted_samples(&mut prod, data);
            },
            move |_err| {
                probe_error.store(true, Ordering::Release);
            },
            None,
        )
        .map_err(|e| AudioError::Capture(e.to_string()))
}

fn build_probe_stream<P>(
    device: &cpal::Device,
    stream_config: &cpal::StreamConfig,
    sample_format: cpal::SampleFormat,
    mut prod: P,
    probe_error: Arc<AtomicBool>,
) -> AudioResult<cpal::Stream>
where
    P: Producer<Item = f32> + Send + 'static,
{
    match sample_format {
        cpal::SampleFormat::F32 => device
            .build_input_stream(
                stream_config,
                move |data: &[f32], _info: &cpal::InputCallbackInfo| {
                    prod.push_slice(data);
                },
                move |_err| {
                    probe_error.store(true, Ordering::Release);
                },
                None,
            )
            .map_err(|e| AudioError::Capture(e.to_string())),
        cpal::SampleFormat::I16 => {
            build_probe_stream_converted::<i16, _>(device, stream_config, prod, probe_error)
        }
        cpal::SampleFormat::U16 => {
            build_probe_stream_converted::<u16, _>(device, stream_config, prod, probe_error)
        }
        cpal::SampleFormat::I32 => {
            build_probe_stream_converted::<i32, _>(device, stream_config, prod, probe_error)
        }
        cpal::SampleFormat::U32 => {
            build_probe_stream_converted::<u32, _>(device, stream_config, prod, probe_error)
        }
        cpal::SampleFormat::I8 => {
            build_probe_stream_converted::<i8, _>(device, stream_config, prod, probe_error)
        }
        cpal::SampleFormat::U8 => {
            build_probe_stream_converted::<u8, _>(device, stream_config, prod, probe_error)
        }
        cpal::SampleFormat::F64 => {
            build_probe_stream_converted::<f64, _>(device, stream_config, prod, probe_error)
        }
        other => Err(AudioError::Capture(format!(
            "Unsupported input sample format: {other:?}"
        ))),
    }
}

/// Open a brand-new private WAV file (`0600` on Unix, `O_CREAT | O_EXCL` so
/// existing files and symlinks — including dangling symlinks — are rejected).
pub(crate) fn create_private_wav_file(path: &Path) -> std::io::Result<std::fs::File> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        let file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)?;
        // Enforce 0600 on the descriptor regardless of umask and verify it is
        // a regular file.
        file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        if !file.metadata()?.is_file() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "refusing non-regular audio output file",
            ));
        }
        Ok(file)
    }
    #[cfg(not(unix))]
    {
        if let Ok(meta) = std::fs::symlink_metadata(path) {
            if meta.file_type().is_symlink() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "refusing symlink audio output path",
                ));
            }
            return Err(std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                "audio output file already exists",
            ));
        }
        let file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)?;
        if !file.metadata()?.is_file() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "refusing non-regular audio output file",
            ));
        }
        Ok(file)
    }
}

fn create_wav_writer(
    output_path: &Path,
    wav_spec: hound::WavSpec,
    private_file: bool,
) -> Result<hound::WavWriter<std::io::BufWriter<std::fs::File>>, hound::Error> {
    if !private_file {
        return hound::WavWriter::create(output_path, wav_spec);
    }
    let file = create_private_wav_file(output_path)?;
    hound::WavWriter::new(std::io::BufWriter::new(file), wav_spec)
}

/// Start an audio capture session.
///
/// Returns a `(CaptureHandle, Receiver<Vec<f32>>)`.  The receiver delivers
/// downsampled waveform snapshots (~128 points, every ~50 ms) so callers can
/// draw a live VU meter without seeing every raw sample.
///
/// Samples are written to `output_path` as a 32-bit float WAV file.
pub fn start_capture(
    device: &cpal::Device,
    config: CaptureConfig,
    output_path: &Path,
) -> AudioResult<(CaptureHandle, mpsc::Receiver<Vec<f32>>)> {
    start_capture_with_tap(device, config, output_path, None)
}

/// Start an audio capture session writing to a private (`0600` on Unix,
/// `O_CREAT | O_EXCL` / symlink-refusing) WAV file. Used for ephemeral
/// plaintext PHI captures (e.g. Translate-tab utterances).
pub fn start_capture_private(
    device: &cpal::Device,
    config: CaptureConfig,
    output_path: &Path,
) -> AudioResult<(CaptureHandle, mpsc::Receiver<Vec<f32>>)> {
    start_capture_inner(device, config, output_path, true, move |_, _| None)
}

/// Start an audio capture session with an optional non-blocking raw PCM tap.
///
/// Behaves identically to [`start_capture`], while additionally forwarding
/// drained interleaved `f32` chunks to `audio_tap` via `try_send`. If the tap
/// channel is full or disconnected, tap chunks are dropped silently and WAV
/// recording is never stalled.
pub fn start_capture_with_tap(
    device: &cpal::Device,
    config: CaptureConfig,
    output_path: &Path,
    audio_tap: Option<mpsc::SyncSender<Vec<f32>>>,
) -> AudioResult<(CaptureHandle, mpsc::Receiver<Vec<f32>>)> {
    start_capture_with_tap_factory(device, config, output_path, move |_, _| audio_tap)
}

/// Start an audio capture session, creating the optional raw PCM tap from the
/// actual negotiated `(sample_rate, channels)` BEFORE the drain thread starts.
///
/// Unlike calling [`CaptureHandle::set_audio_tap`] after [`start_capture`],
/// this guarantees frame-0 alignment between the WAV file and the tap consumer
/// with zero missed initial batches and zero `try_lock` contention.
pub fn start_capture_with_tap_factory<F>(
    device: &cpal::Device,
    config: CaptureConfig,
    output_path: &Path,
    tap_factory: F,
) -> AudioResult<(CaptureHandle, mpsc::Receiver<Vec<f32>>)>
where
    F: FnOnce(u32, u16) -> Option<mpsc::SyncSender<Vec<f32>>>,
{
    start_capture_inner(device, config, output_path, true, tap_factory)
}

fn start_capture_inner<F>(
    device: &cpal::Device,
    config: CaptureConfig,
    output_path: &Path,
    private_file: bool,
    tap_factory: F,
) -> AudioResult<(CaptureHandle, mpsc::Receiver<Vec<f32>>)>
where
    F: FnOnce(u32, u16) -> Option<mpsc::SyncSender<Vec<f32>>>,
{
    // ── Build cpal StreamConfig ───────────────────────────────────────────────
    let (stream_config, sample_format) = negotiate_stream_config(device, &config)?;

    // Use the negotiated values (may differ from the requested config).
    let actual_rate = stream_config.sample_rate.0;
    let actual_channels = stream_config.channels;

    tracing::info!(
        "Audio capture: requested {}Hz {}ch, using {}Hz {}ch ({:?})",
        config.sample_rate,
        config.channels,
        actual_rate,
        actual_channels,
        sample_format
    );

    // ── Ring buffer (2 seconds of audio) ─────────────────────────────────────
    let ring_capacity = (actual_rate as usize)
        .saturating_mul(actual_channels as usize)
        .saturating_mul(2)
        .max(config.buffer_size.saturating_mul(4));
    let rb = HeapRb::<f32>::new(ring_capacity);
    let (prod, mut cons) = rb.split();

    let is_paused = Arc::new(AtomicBool::new(false));
    let stop_flag = Arc::new(AtomicBool::new(false));

    let is_paused_cb = Arc::clone(&is_paused);

    let health = Arc::new(CaptureHealth::new(
        actual_rate,
        actual_channels,
        Arc::clone(&is_paused),
    ));
    let health_error_cb = Arc::clone(&health);

    // ── cpal input stream callback ────────────────────────────────────────────
    let stream = build_capture_stream(
        device,
        &stream_config,
        sample_format,
        prod,
        is_paused_cb,
        health_error_cb,
    )?;

    stream
        .play()
        .map_err(|e| AudioError::Capture(e.to_string()))?;

    // ── WAV writer setup ──────────────────────────────────────────────────────
    let wav_spec = hound::WavSpec {
        channels: actual_channels,
        sample_rate: actual_rate,
        bits_per_sample: 32,
        sample_format: hound::SampleFormat::Float,
    };

    let output_path = output_path.to_path_buf();
    let stop_flag_drain = Arc::clone(&stop_flag);

    // ── waveform channel ──────────────────────────────────────────────────────
    // Bounded channel — if the UI-side consumer stalls (slow event system,
    // backgrounded app, etc.), the drain thread drops the newest waveform
    // frames via try_send rather than growing the queue without limit.
    // 32 × 50 ms ≈ 1.6 s of buffered waveform — plenty for a responsive UI,
    // cheap to drop if the consumer is gone.
    let (waveform_tx, waveform_rx) = mpsc::sync_channel::<Vec<f32>>(32);

    // Chunk size to accumulate before computing & sending a waveform
    // snapshot: ~50 ms of FRAMES. The ring buffer carries interleaved
    // samples, so a stereo capture needs rate × channels / 20 samples for
    // 50 ms of audio — without the channel factor the chunks were
    // half-length and straddled frame boundaries (cosmetic for the
    // waveform, but it also halved the watchdog's sound-chunk cadence).
    let waveform_chunk =
        ((actual_rate as usize).saturating_mul(actual_channels as usize) / 20).max(1);

    // ── Drain thread ──────────────────────────────────────────────────────────
    // Build the optional tap now that the stream is playing and actual_rate /
    // actual_channels are known, BEFORE the drain thread pops a single sample
    // from the ring buffer.
    let audio_tap_init = tap_factory(actual_rate, actual_channels);
    let tap_attached = Arc::new(AtomicBool::new(audio_tap_init.is_some()));
    let audio_tap = Arc::new(Mutex::new(audio_tap_init));
    let tap_dropped_chunks = Arc::new(AtomicUsize::new(0));
    let tap_attached_drain = Arc::clone(&tap_attached);
    let audio_tap_drain = Arc::clone(&audio_tap);
    let tap_dropped_drain = Arc::clone(&tap_dropped_chunks);
    let health_drain = Arc::clone(&health);
    let drain_handle = thread::spawn(move || {
        // The writer is Option so a write failure (disk full, unwritable
        // recordings folder) doesn't kill the drain thread: the capture
        // keeps draining so waveform + health events keep flowing, and the
        // failure is flagged on the watchdog for live alerting. The old
        // behavior returned early on a create failure — the channel closed
        // instantly and the UI got NO signal at all until the stop dialog.
        let mut writer = match create_wav_writer(&output_path, wav_spec, private_file) {
            Ok(w) => Some(w),
            Err(e) => {
                tracing::error!("failed to create WAV writer: {e}");
                health_drain.note_write_error(format!("could not create the audio file: {e}"));
                None
            }
        };
        let mut write_failed = writer.is_none();
        let mut samples_written: u64 = 0;

        let mut acc: Vec<f32> = Vec::with_capacity(waveform_chunk * 2);
        let mut batch: Vec<f32> = Vec::with_capacity(waveform_chunk * 4);

        loop {
            health_drain.flush_stream_error_log();

            // Drain available samples from the ring buffer.
            batch.clear();
            batch.extend(cons.pop_iter());

            if !batch.is_empty() {
                // The device delivered samples (any content) — feeds the
                // "no data arriving" side of the watchdog.
                health_drain.note_data(Instant::now());

                if !write_failed {
                    write_wav_batch_capped(
                        &mut writer,
                        &batch,
                        &mut samples_written,
                        MAX_WAV_SAMPLES,
                        &mut write_failed,
                        &health_drain,
                    );
                }
                // All delivered samples count toward stats/waveform even
                // after a write failure — the watchdog's duration reflects
                // what the MICROPHONE delivered, while write_error says the
                // file on disk is empty or truncated.
                forward_audio_tap(
                    &tap_attached_drain,
                    &audio_tap_drain,
                    &tap_dropped_drain,
                    &batch,
                );
                acc.extend_from_slice(&batch);

                // Emit waveform snapshot(s). try_send drops on full so a
                // stalled UI consumer can't grow the channel without bound.
                while acc.len() >= waveform_chunk {
                    let chunk = acc.drain(..waveform_chunk).collect::<Vec<_>>();
                    health_drain.note_chunk(&chunk, Instant::now());
                    let waveform = downsample_waveform(&chunk, 128);
                    let _ = waveform_tx.try_send(waveform);
                }
            } else if stop_flag_drain.load(Ordering::Acquire) {
                // Flush remaining accumulator.
                if !acc.is_empty() {
                    health_drain.note_chunk(&acc, Instant::now());
                    let waveform = downsample_waveform(&acc, 128);
                    let _ = waveform_tx.try_send(waveform);
                }
                // Final drain: capture any samples that arrived between the
                // empty-check above and the stop_flag-check (race window).
                loop {
                    batch.clear();
                    batch.extend(cons.pop_iter());
                    if batch.is_empty() {
                        break;
                    }
                    if !write_failed {
                        write_wav_batch_capped(
                            &mut writer,
                            &batch,
                            &mut samples_written,
                            MAX_WAV_SAMPLES,
                            &mut write_failed,
                            &health_drain,
                        );
                    }
                    forward_audio_tap(
                        &tap_attached_drain,
                        &audio_tap_drain,
                        &tap_dropped_drain,
                        &batch,
                    );
                    health_drain.note_chunk(&batch, Instant::now());
                }
                break;
            } else {
                thread::sleep(Duration::from_millis(5));
            }
        }

        health_drain.flush_stream_error_log();

        if let Some(w) = writer
            && let Err(e) = w.finalize()
        {
            tracing::error!("WAV finalize error: {e}");
            health_drain.note_write_error(format!("audio file finalize failed: {e}"));
        }
    });

    let handle = CaptureHandle {
        is_paused,
        stop_flag,
        drain_thread: Some(drain_handle),
        stream: Some(stream),
        health,
        actual_rate,
        actual_channels,
        audio_tap,
        tap_attached,
        tap_dropped_chunks,
    };

    Ok((handle, waveform_rx))
}

// ──────────────────────────────────────────────────────────────────────────────
// Device probe
// ──────────────────────────────────────────────────────────────────────────────

/// Result of a short `probe_device` capture.
#[derive(Debug, Clone, PartialEq)]
pub struct DeviceProbe {
    pub sample_rate: u32,
    pub channels: u16,
    pub samples: usize,
    pub peak: f32,
    pub rms: f64,
}

/// Capture `duration` of audio from `device` and report its level stats —
/// the "Test microphone" pre-flight used by Settings → Audio so a dead/
/// muted input can be caught before clinic starts. No file is written.
///
/// Must run on a dedicated thread (the cpal stream is !Send); a probe
/// while a recording is in progress is the caller's call — most platforms
/// allow a second stream on the same device.
pub fn probe_device(device: &cpal::Device, duration: Duration) -> AudioResult<DeviceProbe> {
    let (stream_config, sample_format) = negotiate_stream_config(
        device,
        &CaptureConfig {
            sample_rate: 16_000,
            ..CaptureConfig::default()
        },
    )?;

    // Bounded lock-free ring buffer keeps the real-time probe callback free of
    // heap allocations and mutex/channel contention.
    let ring_capacity = (stream_config.sample_rate.0 as usize)
        .saturating_mul(stream_config.channels as usize)
        .saturating_mul(2)
        .clamp(16_384, 1_048_576);
    let rb = HeapRb::<f32>::new(ring_capacity);
    let (prod, mut cons) = rb.split();
    let probe_error = Arc::new(AtomicBool::new(false));
    let stream = build_probe_stream(
        device,
        &stream_config,
        sample_format,
        prod,
        Arc::clone(&probe_error),
    )?;

    stream
        .play()
        .map_err(|e| AudioError::Capture(e.to_string()))?;

    let mut total_samples: usize = 0;
    let mut peak: f32 = 0.0;
    let mut sum_sq: f64 = 0.0;
    let mut drain_buf: Vec<f32> = Vec::with_capacity(4_096);
    let mut fold_consumer = |cons: &mut ringbuf::HeapCons<f32>| {
        drain_buf.clear();
        drain_buf.extend(cons.pop_iter());
        if !drain_buf.is_empty() {
            let (p, sq) = sample_stats(&drain_buf);
            if p > peak {
                peak = p;
            }
            sum_sq += sq;
            total_samples = total_samples.saturating_add(drain_buf.len());
            true
        } else {
            false
        }
    };

    let deadline = Instant::now() + duration;
    loop {
        let got_data = fold_consumer(&mut cons);
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        if !got_data {
            let remaining = deadline.saturating_duration_since(now);
            thread::sleep(remaining.min(Duration::from_millis(10)));
        }
    }
    // Pause and drop the stream before the final ring-buffer drain so no
    // callback can push while we tally remaining samples.
    let _ = stream.pause();
    drop(stream);
    fold_consumer(&mut cons);

    if probe_error.load(Ordering::Acquire) {
        tracing::warn!("cpal probe stream reported an audio callback error");
    }

    if total_samples < 100 {
        return Err(AudioError::Capture(
            "the microphone delivered no samples during the probe — check that the device is connected and not exclusively held by another app".to_string(),
        ));
    }
    let rms = (sum_sq / total_samples as f64).sqrt();
    Ok(DeviceProbe {
        sample_rate: stream_config.sample_rate.0,
        channels: stream_config.channels,
        samples: total_samples,
        peak,
        rms,
    })
}

// ──────────────────────────────────────────────────────────────────────────────
// Waveform helper
// ──────────────────────────────────────────────────────────────────────────────

/// Write sanitized `f32` samples to `writer` while enforcing the 4 GiB RIFF
/// WAV sample ceiling (`max_samples`). If the cap is reached, finalizes the
/// WAV cleanly so the audio captured up to the cap has a valid RIFF header,
/// records a `write_error`, and stops further writes.
fn write_wav_batch_capped<W: std::io::Write + std::io::Seek>(
    writer: &mut Option<hound::WavWriter<W>>,
    batch: &[f32],
    samples_written: &mut u64,
    max_samples: u64,
    write_failed: &mut bool,
    health: &CaptureHealth,
) {
    let mut hit_cap = false;
    let mut failed: Option<hound::Error> = None;
    if let Some(w) = writer.as_mut() {
        for &raw in batch {
            if *samples_written >= max_samples {
                hit_cap = true;
                break;
            }
            if let Err(e) = w.write_sample(sanitize_sample(raw)) {
                failed = Some(e);
                break;
            }
            *samples_written += 1;
        }
    }
    if hit_cap {
        tracing::error!("WAV capture reached the 4 GiB RIFF WAV sample limit; finalizing cleanly");
        if let Some(w) = writer.take()
            && let Err(e) = w.finalize()
        {
            tracing::error!("WAV finalize error at 4 GiB cap: {e}");
        }
        health.note_write_error("audio file reached the 4 GiB WAV size limit".to_string());
        *write_failed = true;
    } else if let Some(e) = failed {
        tracing::error!("WAV write error: {e}");
        health.note_write_error(format!("audio file write failed: {e}"));
        *write_failed = true;
        *writer = None;
    }
}

/// Downsample `samples` to `target_len` points by taking the peak absolute
/// value within each chunk. Non-finite samples are sanitized to `0.0`.
///
/// If `samples.len() <= target_len` a sanitized copy is returned.
pub fn downsample_waveform(samples: &[f32], target_len: usize) -> Vec<f32> {
    if samples.is_empty() || target_len == 0 {
        return Vec::new();
    }
    if samples.len() <= target_len {
        return samples.iter().map(|&s| sanitize_sample(s)).collect();
    }
    let n = samples.len();
    (0..target_len)
        .map(|i| {
            // Map output index i to an input window [start, end).
            let start = i * n / target_len;
            let end = ((i + 1) * n / target_len).min(n);
            samples[start..end]
                .iter()
                .map(|&s| sanitize_sample(s).abs())
                .fold(0.0f32, f32::max)
        })
        .collect()
}

// ──────────────────────────────────────────────────────────────────────────────
// Tests
// ──────────────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_capture_config() {
        let c = CaptureConfig::default();
        assert_eq!(c.sample_rate, 16_000);
        assert_eq!(c.channels, 1);
        assert_eq!(c.buffer_size, 4_096);
    }

    #[test]
    fn chunk_sound_classification() {
        // Digital silence never qualifies.
        assert!(!chunk_qualifies_as_sound(&[0.0; 800]));
        // Faint room noise (rms 0.0005) stays below the RMS threshold…
        let noise = vec![0.0005f32; 800];
        assert!(!chunk_qualifies_as_sound(&noise));
        // …but a single transient peak qualifies (device clicks, pops).
        let mut transient = vec![0.0f32; 800];
        transient[10] = 0.05;
        assert!(chunk_qualifies_as_sound(&transient));
        // Conversational-level audio (rms ≈ 0.05) qualifies.
        let speech: Vec<f32> = (0..800).map(|i| 0.05 * (i as f32 * 0.1).sin()).collect();
        assert!(chunk_qualifies_as_sound(&speech));
        assert!(!chunk_qualifies_as_sound(&[]));

        // Quiet-but-real signal that qualifies ONLY via the RMS path: its
        // constant 0.005 level is above SOUND_CHUNK_RMS (0.002, a true RMS
        // — sqrt of the mean square) yet below SOUND_CHUNK_PEAK (0.02).
        // This pins the sqrt: without it the comparison sees a mean square
        // of 0.000025 and the chunk would be misclassified as silence.
        assert!(chunk_qualifies_as_sound(&[0.005f32; 800]));
        // And a level below both thresholds stays silent.
        assert!(!chunk_qualifies_as_sound(&[0.001f32; 800]));
    }

    #[test]
    fn capture_health_tracks_signal_span_and_levels() {
        let health = CaptureHealth::new(16_000, 1, Arc::new(AtomicBool::new(false)));
        let t0 = Instant::now();

        // 3 s of silence with data flowing (the "device alive but muted"
        // case): data arrives, but nothing qualifies as sound.
        health.note_data(t0);
        health.note_chunk(&[0.0; 800], t0 + Duration::from_millis(50));
        health.note_chunk(&[0.0; 800], t0 + Duration::from_millis(100));

        // Speech at t0+2s..t0+5s.
        let speech: Vec<f32> = (0..800).map(|i| 0.1 * (i as f32 * 0.05).sin()).collect();
        health.note_data(t0 + Duration::from_secs(2));
        health.note_chunk(&speech, t0 + Duration::from_secs(2));
        health.note_data(t0 + Duration::from_secs(5));
        health.note_chunk(&speech, t0 + Duration::from_secs(5));

        let snap = health.snapshot(t0 + Duration::from_secs(12));
        assert!(snap.has_signal);
        assert_eq!(snap.signal_secs, Some(3.0));
        // 3200 samples (1600 silence + 1600 speech) at 16 kHz mono = 0.2 s.
        assert!((snap.duration_secs - 0.2).abs() < 0.001);
        assert!((snap.peak - 0.1).abs() < 0.01);
        // True RMS, not mean square: 1600 silence + 1600 samples of
        // mean-square 0.005 (0.1·sin) → overall mean square 0.0025 →
        // rms √0.0025 = 0.05. A missing sqrt would report 0.0025.
        assert!(
            (snap.rms - 0.05).abs() < 0.001,
            "snapshot rms should be root-mean-square, got {}",
            snap.rms
        );
        assert_eq!(snap.total_samples, 3200);
        // Data last arrived at t0+5 → 7 s stale at snapshot time.
        assert!((snap.secs_since_last_data.unwrap() - 7.0).abs() < 0.1);
        assert!((snap.secs_since_last_sound.unwrap() - 7.0).abs() < 0.1);
        assert!(!snap.paused);
        assert_eq!(snap.stream_error, None);
    }

    #[test]
    fn capture_health_silent_start_reports_no_signal() {
        let health = CaptureHealth::new(16_000, 1, Arc::new(AtomicBool::new(false)));
        let t0 = Instant::now();
        health.note_data(t0);
        for i in 1..=4 {
            health.note_chunk(&[0.0; 800], t0 + Duration::from_millis(50 * i));
        }
        let snap = health.snapshot(t0 + Duration::from_secs(10));
        assert!(!snap.has_signal);
        assert_eq!(snap.signal_secs, None);
        assert_eq!(snap.secs_since_last_sound, None);
        assert!(snap.secs_since_last_data.is_some());
        assert_eq!(snap.rms, 0.0);
    }

    /// Quiet-but-real speech (true RMS 0.01, below SOUND_CHUNK_PEAK) must
    /// qualify as signal via the RMS path, and the snapshot must report the
    /// true RMS. Before the sqrt fix both the mean-square comparison and the
    /// snapshot value silently divided every level by its own scale — quiet
    /// consults were misread as silence by the stop-time verdict.
    #[test]
    fn capture_health_reports_true_rms_for_quiet_speech() {
        let health = CaptureHealth::new(16_000, 1, Arc::new(AtomicBool::new(false)));
        let t0 = Instant::now();
        let quiet_speech = vec![0.01f32; 800];
        health.note_data(t0);
        health.note_chunk(&quiet_speech, t0);
        let snap = health.snapshot(t0 + Duration::from_secs(1));
        assert!(snap.has_signal, "constant 0.01 exceeds SOUND_CHUNK_RMS");
        assert!((snap.rms - 0.01).abs() < 0.0005, "got {}", snap.rms);
        assert!((snap.peak - 0.01).abs() < 1e-6);
    }

    #[test]
    fn capture_health_records_first_stream_error_only_and_pause_flag() {
        let paused = Arc::new(AtomicBool::new(false));
        let health = CaptureHealth::new(48_000, 2, Arc::clone(&paused));
        let t0 = Instant::now();
        health.note_stream_error("device disconnected".to_string());
        health.note_stream_error("later error".to_string());

        paused.store(true, Ordering::Relaxed);
        let snap = health.snapshot(t0 + Duration::from_secs(1));
        assert_eq!(snap.stream_error.as_deref(), Some("device disconnected"));
        assert!(snap.paused);
        // No samples: duration 0, rms 0.
        assert_eq!(snap.duration_secs, 0.0);
        assert_eq!(snap.rms, 0.0);
    }

    #[test]
    fn capture_health_records_first_write_error_only() {
        let health = CaptureHealth::new(16_000, 1, Arc::new(AtomicBool::new(false)));
        let t0 = Instant::now();
        health.note_write_error("audio file write failed: disk full".to_string());
        health.note_write_error("later failure".to_string());
        let snap = health.snapshot(t0 + Duration::from_secs(1));
        assert_eq!(
            snap.write_error.as_deref(),
            Some("audio file write failed: disk full")
        );
        // Independent of stream errors.
        assert_eq!(snap.stream_error, None);
    }

    #[test]
    fn downsample_reduces_length() {
        let samples: Vec<f32> = (0..1000).map(|i| i as f32 / 1000.0).collect();
        let result = downsample_waveform(&samples, 128);
        assert_eq!(result.len(), 128);
    }

    #[test]
    fn downsample_preserves_short() {
        let samples = vec![0.1f32, 0.5, 0.3];
        let result = downsample_waveform(&samples, 128);
        assert_eq!(result, samples);
    }

    #[test]
    fn downsample_takes_peak() {
        // One chunk: [-0.9, 0.5, 0.3] → peak abs = 0.9
        let samples = vec![-0.9f32, 0.5, 0.3, 0.1, 0.2, 0.4];
        // target_len = 2 → chunk_size = 3
        let result = downsample_waveform(&samples, 2);
        assert_eq!(result.len(), 2);
        assert!(
            (result[0] - 0.9).abs() < 1e-6,
            "first peak should be 0.9, got {}",
            result[0]
        );
        assert!(
            (result[1] - 0.4).abs() < 1e-6,
            "second peak should be 0.4, got {}",
            result[1]
        );
    }

    fn range(
        channels: u16,
        min_hz: u32,
        max_hz: u32,
        fmt: cpal::SampleFormat,
    ) -> cpal::SupportedStreamConfigRange {
        cpal::SupportedStreamConfigRange::new(
            channels,
            cpal::SampleRate(min_hz),
            cpal::SampleRate(max_hz),
            cpal::SupportedBufferSize::Unknown,
            fmt,
        )
    }

    #[test]
    fn select_stream_config_preserves_i16_and_u16_sample_formats_when_f32_absent() {
        let desired = CaptureConfig::default();

        // I16-only USB mic / Bluetooth HFP headset: must return SampleFormat::I16.
        let i16_only = vec![range(1, 16_000, 48_000, cpal::SampleFormat::I16)];
        let (cfg, fmt) = select_stream_config(&i16_only, &desired).expect("select i16");
        assert_eq!(fmt, cpal::SampleFormat::I16);
        assert_eq!(cfg.sample_rate.0, 16_000);
        assert_eq!(cfg.channels, 1);

        // U16-only device: must return SampleFormat::U16.
        let u16_only = vec![range(2, 44_100, 48_000, cpal::SampleFormat::U16)];
        let (cfg, fmt) = select_stream_config(&u16_only, &desired).expect("select u16");
        assert_eq!(fmt, cpal::SampleFormat::U16);
        assert_eq!(cfg.sample_rate.0, 48_000);
        assert_eq!(cfg.channels, 2);

        // When both F32 and I16 exist, prefer F32.
        let mixed = vec![
            range(1, 16_000, 48_000, cpal::SampleFormat::I16),
            range(2, 48_000, 48_000, cpal::SampleFormat::F32),
        ];
        let (cfg, fmt) = select_stream_config(&mixed, &desired).expect("prefer f32");
        assert_eq!(fmt, cpal::SampleFormat::F32);
        assert_eq!(cfg.channels, 2);
    }

    #[test]
    fn push_converted_samples_normalizes_i16_and_u16_to_f32() {
        let rb = HeapRb::<f32>::new(16);
        let (mut prod, mut cons) = rb.split();

        push_converted_samples(&mut prod, &[0i16, i16::MAX, i16::MIN]);
        let i16_out: Vec<f32> = cons.pop_iter().collect();
        assert_eq!(i16_out.len(), 3);
        assert!((i16_out[0] - 0.0).abs() < 1e-6);
        assert!((i16_out[1] - 1.0).abs() < 1e-4);
        assert!((i16_out[2] - (-1.0)).abs() < 1e-6);

        // U16 midpoint (0x8000 = 32768) is 0.0, 0 is -1.0, u16::MAX is ~1.0.
        push_converted_samples(&mut prod, &[0u16, 32_768u16, u16::MAX]);
        let u16_out: Vec<f32> = cons.pop_iter().collect();
        assert_eq!(u16_out.len(), 3);
        assert!((u16_out[0] - (-1.0)).abs() < 1e-6);
        assert!((u16_out[1] - 0.0).abs() < 1e-4);
        assert!((u16_out[2] - 1.0).abs() < 1e-4);
    }

    #[test]
    fn audio_tap_forwards_chunks_and_drops_silently_when_full_or_disconnected() {
        let (tx, rx) = mpsc::sync_channel::<Vec<f32>>(1);
        let tap_attached = AtomicBool::new(true);
        let tap_slot = Mutex::new(Some(tx));
        let dropped = AtomicUsize::new(0);

        // First chunk lands in the bounded channel.
        forward_audio_tap(&tap_attached, &tap_slot, &dropped, &[0.25, -0.5]);
        assert_eq!(dropped.load(Ordering::Relaxed), 0);

        // Second chunk while full must NOT block and must increment dropped count.
        forward_audio_tap(&tap_attached, &tap_slot, &dropped, &[0.75, 0.1]);
        assert_eq!(dropped.load(Ordering::Relaxed), 1);

        // First chunk is intact.
        let received = rx.try_recv().expect("first chunk delivered");
        assert_eq!(received, vec![0.25, -0.5]);
        assert!(
            rx.try_recv().is_err(),
            "second chunk was dropped, not queued"
        );

        // Disconnected receiver auto-detaches the tap without stalling or counting drops.
        drop(rx);
        forward_audio_tap(&tap_attached, &tap_slot, &dropped, &[0.5]);
        assert_eq!(dropped.load(Ordering::Relaxed), 1);
        assert!(!tap_attached.load(Ordering::Acquire));
        assert!(
            tap_slot.lock().unwrap().is_none(),
            "disconnected tap should be cleared automatically"
        );

        // Contended lock while tap_attached is false must NOT increment dropped count.
        let _held_guard = tap_slot.lock().unwrap();
        forward_audio_tap(&tap_attached, &tap_slot, &dropped, &[0.5]);
        assert_eq!(dropped.load(Ordering::Relaxed), 1);
        drop(_held_guard);
    }

    #[test]
    fn create_private_wav_writer_enforces_0600_and_refuses_existing_or_symlinks() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let wav_path = tmp.path().join("utterance.wav");
        let spec = hound::WavSpec {
            channels: 1,
            sample_rate: 16_000,
            bits_per_sample: 32,
            sample_format: hound::SampleFormat::Float,
        };

        let mut writer = create_wav_writer(&wav_path, spec, true).expect("private wav created");
        writer.write_sample(0.25f32).expect("write sample");
        writer.finalize().expect("finalize");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::symlink_metadata(&wav_path)
                .expect("metadata")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600, "private utterance WAV must be owner-only 0600");
        }

        // Exclusive creation: overwriting an existing path must fail.
        let err = create_private_wav_file(&wav_path).expect_err("existing path must be rejected");
        assert_eq!(err.kind(), std::io::ErrorKind::AlreadyExists);

        // Live and dangling symlinks must be rejected without following them.
        #[cfg(unix)]
        {
            let target = tmp.path().join("target.wav");
            std::fs::write(&target, b"untouched").expect("seed target");
            let live_link = tmp.path().join("live-link.wav");
            std::os::unix::fs::symlink(&target, &live_link).expect("live symlink");
            assert!(
                create_private_wav_file(&live_link).is_err(),
                "live symlink must be rejected"
            );
            assert_eq!(std::fs::read(&target).unwrap(), b"untouched");

            let dangling_link = tmp.path().join("dangling-link.wav");
            let missing_target = tmp.path().join("never-created.wav");
            std::os::unix::fs::symlink(&missing_target, &dangling_link).expect("dangling symlink");
            assert!(
                create_private_wav_file(&dangling_link).is_err(),
                "dangling symlink must be rejected"
            );
            assert!(!missing_target.exists());
        }
    }

    #[test]
    fn note_stream_error_never_blocks_when_inner_mutex_is_contended() {
        let health = CaptureHealth::new(16_000, 1, Arc::new(AtomicBool::new(false)));
        let t0 = Instant::now();

        // Hold `health.inner` across `note_stream_error`: if it used blocking
        // `Mutex::lock()`, this single-threaded test would deadlock.
        {
            let _guard = health.inner.lock().unwrap();
            health.note_stream_error("device unplugged".to_string());
        }

        // Snapshot immediately sees the atomic fallback error.
        let snap = health.snapshot(t0 + Duration::from_secs(1));
        assert!(
            snap.stream_error.is_some(),
            "contended stream error must still surface via atomic fallback"
        );

        // Drain-thread flush records the fallback into `inner` and clears the
        // unlogged flag so it logs once.
        health.flush_stream_error_log();
        assert!(!health.stream_error_unlogged.load(Ordering::Acquire));
        assert!(health.stream_error_recorded.load(Ordering::Acquire));
    }

    #[test]
    fn capture_health_excludes_pause_intervals_and_resets_staleness_on_resume() {
        let paused = Arc::new(AtomicBool::new(false));
        let health = CaptureHealth::new(16_000, 1, Arc::clone(&paused));
        let t0 = Instant::now();
        let speech: Vec<f32> = (0..800).map(|i| 0.1 * (i as f32 * 0.05).sin()).collect();

        // 1. Capture speech at t0+2s, then pause for 120s (t0+5s .. t0+125s).
        health.note_data(t0 + Duration::from_secs(2));
        health.note_chunk(&speech, t0 + Duration::from_secs(2));
        paused.store(true, Ordering::SeqCst);
        health.note_pause(t0 + Duration::from_secs(5));
        // Double pause is idempotent.
        health.note_pause(t0 + Duration::from_secs(20));

        // Mid-pause snapshot: elapsed stays frozen at ~5s, not 65s.
        let mid_pause = health.snapshot(t0 + Duration::from_secs(65));
        assert!(mid_pause.paused);
        assert!(
            (mid_pause.elapsed_secs - 5.0).abs() < 0.1,
            "elapsed during pause must exclude paused time, got {}",
            mid_pause.elapsed_secs
        );

        // Resume at t0+125s (after 120s pause).
        health.note_resume(t0 + Duration::from_secs(125));
        // Double resume is idempotent.
        health.note_resume(t0 + Duration::from_secs(125));
        paused.store(false, Ordering::SeqCst);

        // Immediately after resume (t0+126s, before next audio buffer arrives):
        // - elapsed_secs ≈ 6s (not 126s)
        // - secs_since_last_data ≈ 1s (not 124s -> no false dead-mic alert!)
        // - secs_since_last_sound ≈ 1s (not 124s -> no false silence alert!)
        let after_resume = health.snapshot(t0 + Duration::from_secs(126));
        assert!(!after_resume.paused);
        assert!(
            (after_resume.elapsed_secs - 6.0).abs() < 0.1,
            "elapsed after resume must exclude 120s pause, got {}",
            after_resume.elapsed_secs
        );
        assert!(
            after_resume.secs_since_last_data.unwrap() < 2.0,
            "secs_since_last_data after resume must reset grace, got {:?}",
            after_resume.secs_since_last_data
        );
        assert!(
            after_resume.secs_since_last_sound.unwrap() < 2.0,
            "secs_since_last_sound after resume must reset grace, got {:?}",
            after_resume.secs_since_last_sound
        );

        // If data flows after resume (t0+136s) without new speech for 11s,
        // silence staleness reflects the 11s since resume (not 134s).
        health.note_data(t0 + Duration::from_secs(136));
        let quiet_after_resume = health.snapshot(t0 + Duration::from_secs(136));
        assert!(
            quiet_after_resume.secs_since_last_data.unwrap() < 0.1,
            "fresh data after resume must reset secs_since_last_data"
        );
        assert!(
            (quiet_after_resume.secs_since_last_sound.unwrap() - 11.0).abs() < 0.1,
            "silence staleness after resume should be ~11s, got {:?}",
            quiet_after_resume.secs_since_last_sound
        );

        // Speech arrives again at t0+137s (active time = 17s, first sound at 2s):
        // signal_secs MUST be 15s (active span), NOT 135s (inflated by 120s pause)!
        health.note_chunk(&speech, t0 + Duration::from_secs(137));
        let final_snap = health.snapshot(t0 + Duration::from_secs(138));
        assert!(
            (final_snap.signal_secs.unwrap() - 15.0).abs() < 0.1,
            "signal_secs must exclude the 120s pause, got {:?}",
            final_snap.signal_secs
        );
        assert!(
            (final_snap.elapsed_secs - 18.0).abs() < 0.1,
            "final elapsed_secs must exclude the 120s pause, got {}",
            final_snap.elapsed_secs
        );
    }

    #[test]
    fn capture_health_pause_before_first_speech_does_not_trip_first_signal_grace() {
        let paused = Arc::new(AtomicBool::new(false));
        let health = CaptureHealth::new(16_000, 1, Arc::clone(&paused));
        let t0 = Instant::now();

        // Data arrives for 3s of silence, then pause for 60s before any speech.
        health.note_data(t0 + Duration::from_secs(3));
        paused.store(true, Ordering::SeqCst);
        health.note_pause(t0 + Duration::from_secs(3));
        health.note_resume(t0 + Duration::from_secs(63));
        paused.store(false, Ordering::SeqCst);

        // 1s after resume: active elapsed is ~4s (< 15s FIRST_SIGNAL_GRACE_SECS).
        let snap = health.snapshot(t0 + Duration::from_secs(64));
        assert!(!snap.has_signal);
        assert!(
            snap.elapsed_secs < 5.0,
            "elapsed_secs before first speech must exclude pause, got {}",
            snap.elapsed_secs
        );
    }

    #[test]
    fn start_capture_with_tap_factory_uses_private_file_in_source() {
        let src = include_str!("capture.rs");
        let body = src
            .split("pub fn start_capture_with_tap_factory<F>(")
            .nth(1)
            .and_then(|s| s.split("fn start_capture_inner<F>(").next())
            .expect("start_capture_with_tap_factory present");
        assert!(
            body.contains("start_capture_inner(device, config, output_path, true, tap_factory)"),
            "start_capture_with_tap_factory must enable private_file = true"
        );
    }

    #[test]
    fn do_stop_drops_stream_before_signalling_stop_flag_in_source() {
        // Pin the teardown ordering invariant (#7): `self.stream.take()` + drop
        // must precede `self.stop_flag.store(true, Ordering::Release)` and
        // `self.drain_thread.take()`, preventing permanent livelock and
        // trailing-audio loss.
        let src = include_str!("capture.rs");
        let body = src
            .split("fn do_stop(&mut self)")
            .nth(1)
            .expect("do_stop definition");
        let stream_take_pos = body
            .find("self.stream.take()")
            .expect("do_stop must take stream");
        let stop_flag_pos = body
            .find("self.stop_flag.store(true, Ordering::Release)")
            .expect("do_stop must store stop_flag with Release");
        let join_pos = body
            .find("self.drain_thread.take()")
            .expect("do_stop must join drain_thread");
        assert!(
            stream_take_pos < stop_flag_pos && stop_flag_pos < join_pos,
            "do_stop must drop stream before setting stop_flag and joining drain_thread"
        );
    }

    #[test]
    fn select_stream_config_prefers_desired_channels_then_smallest() {
        let mono_desired = CaptureConfig::default(); // 16kHz, 1ch
        // Multi-channel ranges listed BEFORE mono (typical USB audio interface).
        let ranges = vec![
            range(8, 16_000, 48_000, cpal::SampleFormat::F32),
            range(2, 16_000, 48_000, cpal::SampleFormat::F32),
            range(1, 16_000, 48_000, cpal::SampleFormat::F32),
        ];
        let (cfg, _) = select_stream_config(&ranges, &mono_desired).expect("select mono");
        assert_eq!(cfg.channels, 1, "must prefer desired.channels == 1");
        assert_eq!(cfg.sample_rate.0, 16_000);

        // When exact desired channel count is absent, choose smallest available.
        let no_mono = vec![
            range(8, 16_000, 48_000, cpal::SampleFormat::F32),
            range(2, 16_000, 48_000, cpal::SampleFormat::F32),
        ];
        let (cfg, _) = select_stream_config(&no_mono, &mono_desired).expect("select smallest");
        assert_eq!(cfg.channels, 2, "must fall back to smallest channel count");

        // When stereo is desired, pick stereo over mono/8ch.
        let stereo_desired = CaptureConfig {
            channels: 2,
            ..CaptureConfig::default()
        };
        let (cfg, _) = select_stream_config(&ranges, &stereo_desired).expect("select stereo");
        assert_eq!(cfg.channels, 2);
    }

    #[test]
    fn write_wav_batch_capped_finalizes_cleanly_at_cap_and_sanitizes_samples() {
        let dir = tempfile::tempdir().expect("tempdir");
        let wav_path = dir.path().join("capped.wav");
        let spec = hound::WavSpec {
            channels: 1,
            sample_rate: 16_000,
            bits_per_sample: 32,
            sample_format: hound::SampleFormat::Float,
        };
        let mut writer = Some(create_wav_writer(&wav_path, spec, true).expect("writer"));
        let mut samples_written = 0u64;
        let mut write_failed = false;
        let health = CaptureHealth::new(16_000, 1, Arc::new(AtomicBool::new(false)));

        // Write 3 samples (including NaN and +Inf) under a cap of 4.
        write_wav_batch_capped(
            &mut writer,
            &[0.25, f32::NAN, f32::INFINITY],
            &mut samples_written,
            4,
            &mut write_failed,
            &health,
        );
        assert!(!write_failed);
        assert_eq!(samples_written, 3);
        assert!(writer.is_some());

        // Next batch crosses the cap of 4: writes the 4th sample, finalizes cleanly,
        // sets write_failed, and records write_error.
        write_wav_batch_capped(
            &mut writer,
            &[-0.5, 0.75, 0.9],
            &mut samples_written,
            4,
            &mut write_failed,
            &health,
        );
        assert!(write_failed);
        assert_eq!(samples_written, 4);
        assert!(writer.is_none(), "writer must be finalized and consumed");
        let snap = health.snapshot(Instant::now());
        assert!(
            snap.write_error
                .as_deref()
                .is_some_and(|m| m.contains("4 GiB")),
            "expected 4 GiB write_error, got {:?}",
            snap.write_error
        );

        // WAV on disk must be cleanly finalized with exactly 4 sanitized samples.
        let mut reader = hound::WavReader::open(&wav_path).expect("valid finalized WAV");
        let decoded: Vec<f32> = reader.samples::<f32>().map(|s| s.unwrap()).collect();
        assert_eq!(decoded, vec![0.25, 0.0, 0.0, -0.5]);
    }

    #[test]
    fn sample_stats_health_and_downsample_sanitize_non_finite_samples() {
        let bad = [f32::NAN, f32::INFINITY, f32::NEG_INFINITY, 0.2, -0.2];
        let (peak, sum_sq) = sample_stats(&bad);
        assert!(peak.is_finite() && (peak - 0.2).abs() < 1e-6);
        assert!(sum_sq.is_finite() && (sum_sq - 0.08).abs() < 1e-6);

        let health = CaptureHealth::new(16_000, 1, Arc::new(AtomicBool::new(false)));
        health.note_chunk(&[f32::NAN, 0.0, f32::INFINITY, 0.0], Instant::now());
        let snap = health.snapshot(Instant::now());
        assert!(snap.rms.is_finite() && snap.rms == 0.0);
        assert!(snap.peak.is_finite() && snap.peak == 0.0);
        assert!(!snap.has_signal);

        // Both short and long downsample paths sanitize non-finite values.
        let short_ds = downsample_waveform(&bad, 128);
        assert_eq!(short_ds, vec![0.0, 0.0, 0.0, 0.2, -0.2]);
        let long_ds = downsample_waveform(&bad, 2);
        assert!(long_ds.iter().all(|v| v.is_finite()));
        assert!((long_ds[1] - 0.2).abs() < 1e-6);
    }

    #[test]
    fn capture_health_tracks_rt_overrun_samples_and_push_converted_reports_drops() {
        let health = CaptureHealth::new(16_000, 1, Arc::new(AtomicBool::new(false)));
        assert_eq!(health.snapshot(Instant::now()).overrun_samples, 0);

        let rb = HeapRb::<f32>::new(4);
        let (mut prod, _cons) = rb.split();
        let dropped = push_converted_samples(&mut prod, &[100i16; 7]);
        assert_eq!(dropped, 3, "7 samples into 4-slot ring must drop 3");
        health.note_overrun(dropped);
        health.note_overrun(2);
        assert_eq!(health.snapshot(Instant::now()).overrun_samples, 5);
    }
}
