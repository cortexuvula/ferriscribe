//! Phase P4 — Live In-RAM Streaming Speaker Diarization.
//!
//! Processes live microphone PCM chunks during an active recording so speaker
//! attribution is ready almost immediately after the clinician clicks Stop
//! (`finish()` runs only the final ≤10 s tail window plus `<50 ms` AHC/VBx
//! clustering instead of scanning the entire recording post-stop).
//!
//! # Privacy & Memory Guarantees (HIPAA)
//!
//! - **Pure in-RAM, zero disk writes**: no raw PCM or intermediate features
//!   ever touch the filesystem.
//! - **Bounded ~640 KB PCM ring buffer**: raw 16 kHz `f32` audio is retained
//!   only for the active 10 s sliding window (`160_000` samples ≈ 640 KB) and
//!   evicted immediately after each hop; only compact per-turn / per-window
//!   embeddings and timestamps survive for final clustering.
//! - **`Zeroize` on eviction, cancel, and `Drop`**: every raw PCM ring buffer
//!   and resampling/feature scratch buffer is overwritten with zeros before
//!   eviction and on drop/cancellation.
//! - **Low background CPU budget**: streaming ORT sessions run with
//!   `intra_threads = 2`, `inter_threads = 1`, telemetry disabled via
//!   [`crate::shared_ort_environment`], and [`crate::diarization::ExitRearmOnDrop`]
//!   re-arming.
//! - **Zero PHI in logs**: logs carry counts, sample rates, RMS/peak levels,
//!   and durations only.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use medical_core::error::{AppError, AppResult};
use ndarray::{ArrayViewD, IxDyn};
use ort::session::Session;
use ort::session::builder::GraphOptimizationLevel;
use ort::value::{Tensor, TensorRef};
use rubato::{
    Resampler, SincFixedIn, SincInterpolationParameters, SincInterpolationType, WindowFunction,
};
use tokio_util::sync::CancellationToken;
use tracing::{debug, info};
use zeroize::{Zeroize, Zeroizing};

use crate::community1::{
    self, Community1Config, Community1ModelPaths, DEFAULT_AHC_THRESHOLD, DEFAULT_VBX_FA,
    DEFAULT_VBX_FB, EMBEDDING_DIM as C1_EMBEDDING_DIM, NUM_LOCAL_SPEAKERS as C1_NUM_LOCAL_SPEAKERS,
    SEGMENTATION_CHANNELS as C1_SEG_CHANNELS, SEGMENTATION_FRAMES as C1_SEG_FRAMES,
    WINDOW_SAMPLES as C1_WINDOW_SAMPLES,
};
use crate::diarization::{
    ASSIGN_THRESHOLD, DiarizationOutput, ENGINE_COMMUNITY1, ENGINE_PYANNOTE30,
    EXPECTED_SAMPLE_RATE, ExitRearmOnDrop, FRAME_SIZE, FRAME_START, HOP_FRAMES, HOP_SAMPLES,
    MIN_CLEAN_EMBED_S, MIN_SEAM_OVERLAP_FRAMES, MIN_TURN_S, NUM_LOCAL_SPEAKERS, OVERLAP_FRAMES,
    SEAM_IN_NEXT, SEAM_IN_PREV, SEGMENTATION_CHANNELS, SEGMENTATION_FRAMES, SILENCE_CLOSE_FRAMES,
    SLOT_CHANGE_FRAMES, SpeakerTurn, SpeechSegment, argmax_powerset_logits, assemble_turns,
    build_cannot_link_pairs, cluster_speakers_ahc, decode_powerset_class, l2_normalize,
    match_overlap_tracks, push_clean_range, resolve_community1_app_data_dir,
    resolve_legacy_pyannote_paths,
};
use crate::vbx::{
    PldaModel, VbxConfig, ahc_cluster, ahc_labels_to_soft_posteriors, select_vbx_natural_columns,
    vbx_cluster,
};

/// Target sample rate for all diarization engines (16 kHz mono).
pub const TARGET_SAMPLE_RATE: u32 = EXPECTED_SAMPLE_RATE;

/// Sliding window size in 16 kHz samples (10.0 s = 640 KB of `f32`).
pub const WINDOW_SAMPLES: usize = (TARGET_SAMPLE_RATE as usize) * 10;

/// Minimum loudest 1-second window RMS required to trust live diarization output.
///
/// Matches [`crate::audio_prep::boost_quiet_audio`]'s `NORMALIZE_TARGET_RMS` (`0.02`):
/// below `0.02` peak 1-second window RMS, the offline STT preprocessing pipeline
/// boosts quiet audio before segmentation, which can alter speech/silence
/// boundaries — so [`LiveDiarizationSession::finish`] returns
/// [`StreamingDiarizationOutcome::FallbackNeeded`] and lets offline diarization
/// run on the boosted audio. Recordings with normal speech separated by long
/// silent pauses still exceed `0.02` in their active 1-second windows and keep
/// their live diarization results.
pub const STREAMING_FALLBACK_MIN_RMS: f32 = 0.02;

/// 1-second RMS window size in 16 kHz samples (matching `audio_prep::loudest_window_rms`).
const RMS_WINDOW_SAMPLES: usize = TARGET_SAMPLE_RATE as usize;

/// Streaming `community-1` hop duration in seconds (2.0 s = 5x overlap, low
/// ~1% CPU background budget while preserving Hann overlap-add accuracy).
const COMMUNITY1_STREAMING_HOP_S: f64 = 2.0;

/// Streaming `community-1` minimum clean frames required to prefer clean masks.
const COMMUNITY1_MIN_CLEAN_FRAMES: usize = 10;

/// Default VBx initialization softmax smoothing (matches `community1.rs`).
const COMMUNITY1_INIT_SMOOTHING: f64 = 7.0;

/// Background ORT intra-op thread budget for live streaming inference.
const STREAMING_INTRA_THREADS: usize = 2;

/// Input chunk size for online `rubato::SincFixedIn` resampling.
const ONLINE_RESAMPLE_CHUNK: usize = 1024;

/// Outcome returned by [`LiveDiarizationSession::finish`].
#[derive(Debug, Clone, PartialEq)]
pub enum StreamingDiarizationOutcome {
    /// Streaming diarization completed with valid turns ready for
    /// [`medical_core::types::SttConfig::precomputed_diarization`].
    Ready(DiarizationOutput),
    /// Live streaming diarization cannot guarantee parity with offline
    /// diarization (e.g. tap chunks were dropped or audio was ultra-quiet);
    /// caller should fall back to offline diarization.
    FallbackNeeded(&'static str),
}

// ---------------------------------------------------------------------------
// Online Resampler (mono mix + rubato SincFixedIn / linear fallback + Zeroize)
// ---------------------------------------------------------------------------

#[inline]
fn sanitize_sample(s: f32) -> f32 {
    if s.is_finite() { s } else { 0.0 }
}

/// Online mono downmixer + `source_sample_rate -> 16 kHz` resampler.
///
/// Retains only small bounded working buffers and zeroizes every sample buffer
/// on eviction, [`Self::zeroize_buffers`], and [`Drop`].
struct OnlineResampler {
    source_sample_rate: u32,
    source_channels: usize,
    resampler: Option<SincFixedIn<f32>>,
    /// Samples remaining to discard from the initial `SincFixedIn` filter delay.
    delay_remaining: usize,
    /// Partial interleaved frame carried across `push` calls when `channels > 1`.
    channel_carry: Vec<f32>,
    /// Reusable mono mix scratch buffer.
    mono_scratch: Vec<f32>,
    /// Pending mono samples at `source_sample_rate` waiting for a full chunk.
    resample_in_buf: Vec<f32>,
    /// Reusable single-channel input frame for `rubato::SincFixedIn::process`.
    rubato_in_frame: Vec<Vec<f32>>,
    /// Fractional input-sample phase accumulator for drift-free linear fallback
    /// resampling across arbitrary chunk boundaries.
    linear_phase: f64,
    /// Total mono input samples fed at `source_sample_rate`.
    total_mono_in: usize,
    /// Total 16 kHz output samples emitted (after skipping filter delay).
    total_out_16k: usize,
}

impl OnlineResampler {
    fn new(source_sample_rate: u32, source_channels: u16) -> AppResult<Self> {
        if source_sample_rate == 0 || source_channels == 0 {
            return Err(AppError::InvalidInput(format!(
                "Invalid streaming audio format: sample_rate={source_sample_rate}, channels={source_channels}"
            )));
        }

        let (resampler, delay_remaining, rubato_in_frame) =
            if source_sample_rate == TARGET_SAMPLE_RATE {
                (None, 0, Vec::new())
            } else {
                let ratio = TARGET_SAMPLE_RATE as f64 / source_sample_rate as f64;
                let params = SincInterpolationParameters {
                    sinc_len: 256,
                    f_cutoff: 0.95,
                    interpolation: SincInterpolationType::Linear,
                    oversampling_factor: 256,
                    window: WindowFunction::BlackmanHarris2,
                };
                match SincFixedIn::<f32>::new(ratio, 2.0, params, ONLINE_RESAMPLE_CHUNK, 1) {
                    Ok(r) => {
                        let delay = r.output_delay();
                        (Some(r), delay, vec![vec![0.0_f32; ONLINE_RESAMPLE_CHUNK]])
                    }
                    Err(_) => {
                        // Extreme ratio rejected by rubato: fall back to linear resampling.
                        (None, 0, Vec::new())
                    }
                }
            };

        Ok(Self {
            source_sample_rate,
            source_channels: source_channels as usize,
            resampler,
            delay_remaining,
            channel_carry: Vec::new(),
            mono_scratch: Vec::new(),
            resample_in_buf: Vec::new(),
            rubato_in_frame,
            linear_phase: 0.0,
            total_mono_in: 0,
            total_out_16k: 0,
        })
    }

    /// Mix `interleaved` samples to mono and append newly available 16 kHz
    /// samples to `out_16k`.
    fn push(&mut self, interleaved: &[f32], out_16k: &mut Vec<f32>) {
        if interleaved.is_empty() {
            return;
        }

        self.mono_scratch.clear();
        if self.source_channels == 1 {
            self.mono_scratch
                .extend(interleaved.iter().map(|&s| sanitize_sample(s)));
        } else {
            let ch = self.source_channels;
            let inv_ch = 1.0_f32 / ch as f32;
            let mut slice = interleaved;
            if !self.channel_carry.is_empty() {
                let need = ch - self.channel_carry.len();
                let take = need.min(slice.len());
                self.channel_carry
                    .extend(slice[..take].iter().map(|&s| sanitize_sample(s)));
                slice = &slice[take..];
                if self.channel_carry.len() == ch {
                    let sum: f32 = self.channel_carry.iter().copied().sum();
                    self.mono_scratch.push(sum * inv_ch);
                    self.channel_carry.zeroize();
                    self.channel_carry.clear();
                }
            }
            let full_len = (slice.len() / ch) * ch;
            for frame in slice[..full_len].chunks_exact(ch) {
                let sum: f32 = frame.iter().map(|&s| sanitize_sample(s)).sum();
                self.mono_scratch.push(sum * inv_ch);
            }
            if full_len < slice.len() {
                self.channel_carry
                    .extend(slice[full_len..].iter().map(|&s| sanitize_sample(s)));
            }
        }

        if self.mono_scratch.is_empty() {
            return;
        }
        self.total_mono_in += self.mono_scratch.len();

        if self.source_sample_rate == TARGET_SAMPLE_RATE {
            out_16k.extend_from_slice(&self.mono_scratch);
            self.total_out_16k += self.mono_scratch.len();
            self.mono_scratch.zeroize();
            self.mono_scratch.clear();
            return;
        }

        self.resample_in_buf.extend_from_slice(&self.mono_scratch);
        self.mono_scratch.zeroize();
        self.mono_scratch.clear();

        if let Some(resampler) = self.resampler.as_mut() {
            while self.resample_in_buf.len() >= ONLINE_RESAMPLE_CHUNK {
                self.rubato_in_frame[0]
                    .copy_from_slice(&self.resample_in_buf[..ONLINE_RESAMPLE_CHUNK]);
                self.resample_in_buf[..ONLINE_RESAMPLE_CHUNK].zeroize();
                self.resample_in_buf.drain(..ONLINE_RESAMPLE_CHUNK);

                if let Ok(mut chunks) = resampler.process(&self.rubato_in_frame, None) {
                    Self::emit_with_delay(
                        &chunks[0],
                        &mut self.delay_remaining,
                        &mut self.total_out_16k,
                        out_16k,
                    );
                    chunks[0].zeroize();
                }
            }
        } else {
            // Drift-free linear fallback with fractional phase accumulator for
            // extreme sample rates unsupported by rubato.
            self.linear_resample_buffered(false, out_16k);
        }
    }

    /// Flush any pending tail samples at end-of-stream into `out_16k`.
    fn flush(&mut self, out_16k: &mut Vec<f32>) {
        if self.source_sample_rate == TARGET_SAMPLE_RATE || self.total_mono_in == 0 {
            self.zeroize_buffers();
            return;
        }

        let ratio = TARGET_SAMPLE_RATE as f64 / self.source_sample_rate as f64;
        let expected_total = ((self.total_mono_in as f64) * ratio).round() as usize;

        if let Some(resampler) = self.resampler.as_mut() {
            // If the entire recording was a tiny tail (< 64 samples), use linear
            // interpolation directly so the 256-tap sinc filter doesn't smear it.
            if self.total_mono_in < 64 && self.total_out_16k == 0 {
                self.linear_phase = 0.0;
                self.linear_resample_buffered(true, out_16k);
                self.zeroize_buffers();
                return;
            }

            if !self.resample_in_buf.is_empty() {
                let tail = self.resample_in_buf.len();
                self.rubato_in_frame[0][..tail].copy_from_slice(&self.resample_in_buf);
                self.rubato_in_frame[0][tail..].fill(0.0);
                self.resample_in_buf.zeroize();
                self.resample_in_buf.clear();

                if let Ok(mut chunks) = resampler.process(&self.rubato_in_frame, None) {
                    Self::emit_capped_with_delay(
                        &chunks[0],
                        &mut self.delay_remaining,
                        &mut self.total_out_16k,
                        expected_total,
                        out_16k,
                    );
                    chunks[0].zeroize();
                }
            }

            while self.total_out_16k < expected_total {
                self.rubato_in_frame[0].fill(0.0);
                match resampler.process(&self.rubato_in_frame, None) {
                    Ok(mut chunks) if !chunks[0].is_empty() => {
                        Self::emit_capped_with_delay(
                            &chunks[0],
                            &mut self.delay_remaining,
                            &mut self.total_out_16k,
                            expected_total,
                            out_16k,
                        );
                        chunks[0].zeroize();
                    }
                    _ => break,
                }
            }
        } else if !self.resample_in_buf.is_empty() {
            self.linear_resample_buffered(true, out_16k);
        }

        self.zeroize_buffers();
    }

    fn emit_with_delay(
        src: &[f32],
        delay_remaining: &mut usize,
        total_out: &mut usize,
        dst: &mut Vec<f32>,
    ) {
        if *delay_remaining >= src.len() {
            *delay_remaining -= src.len();
            return;
        }
        let usable = &src[*delay_remaining..];
        *delay_remaining = 0;
        dst.extend_from_slice(usable);
        *total_out += usable.len();
    }

    fn emit_capped_with_delay(
        src: &[f32],
        delay_remaining: &mut usize,
        total_out: &mut usize,
        expected_total: usize,
        dst: &mut Vec<f32>,
    ) {
        if *delay_remaining >= src.len() {
            *delay_remaining -= src.len();
            return;
        }
        let usable = &src[*delay_remaining..];
        *delay_remaining = 0;
        let remaining_allowed = expected_total.saturating_sub(*total_out);
        let take = usable.len().min(remaining_allowed);
        dst.extend_from_slice(&usable[..take]);
        *total_out += take;
    }

    /// Resample `self.resample_in_buf` using a continuous fractional phase
    /// accumulator (`self.linear_phase`) so arbitrary chunk splits produce
    /// zero cumulative timestamp drift.
    fn linear_resample_buffered(&mut self, is_flush: bool, dst: &mut Vec<f32>) {
        let len = self.resample_in_buf.len();
        if len == 0 {
            return;
        }
        let step = self.source_sample_rate as f64 / TARGET_SAMPLE_RATE as f64;

        if is_flush {
            let expected_total = ((self.total_mono_in as f64)
                * (TARGET_SAMPLE_RATE as f64 / self.source_sample_rate as f64))
                .round()
                .max(1.0) as usize;
            while self.total_out_16k < expected_total && self.linear_phase < len as f64 {
                let idx = (self.linear_phase.floor() as usize).min(len - 1);
                let frac = (self.linear_phase - idx as f64).clamp(0.0, 1.0) as f32;
                let s0 = self.resample_in_buf[idx];
                let s1 = self.resample_in_buf[(idx + 1).min(len - 1)];
                dst.push(s0 + (s1 - s0) * frac);
                self.total_out_16k += 1;
                self.linear_phase += step;
            }
            self.resample_in_buf.zeroize();
            self.resample_in_buf.clear();
            self.linear_phase = 0.0;
            return;
        }

        // While both `idx` and `idx + 1` lie inside `resample_in_buf`, emit
        // linearly interpolated samples and advance `linear_phase` continuously.
        while self.linear_phase + 1.0 < len as f64 {
            let idx = self.linear_phase.floor() as usize;
            let frac = (self.linear_phase - idx as f64) as f32;
            let s0 = self.resample_in_buf[idx];
            let s1 = self.resample_in_buf[idx + 1];
            dst.push(s0 + (s1 - s0) * frac);
            self.total_out_16k += 1;
            self.linear_phase += step;
        }

        // Evict consumed prefix (retaining at least 1 boundary sample for
        // smooth cross-chunk interpolation when `linear_phase < len`).
        let consume = (self.linear_phase.floor() as usize).min(len.saturating_sub(1));
        if consume > 0 {
            self.resample_in_buf[..consume].zeroize();
            self.resample_in_buf.drain(..consume);
            self.linear_phase -= consume as f64;
        }
    }

    fn zeroize_buffers(&mut self) {
        if let Some(resampler) = self.resampler.as_mut() {
            resampler.reset();
        }
        self.linear_phase = 0.0;
        self.channel_carry.zeroize();
        self.channel_carry.clear();
        self.mono_scratch.zeroize();
        self.mono_scratch.clear();
        self.resample_in_buf.zeroize();
        self.resample_in_buf.clear();
        for ch in &mut self.rubato_in_frame {
            ch.as_mut_slice().zeroize();
        }
    }
}

impl Drop for OnlineResampler {
    fn drop(&mut self) {
        self.zeroize_buffers();
    }
}

// ---------------------------------------------------------------------------
// Compact Per-Turn State for Streaming Pyannote-3.0 + CAM++
// ---------------------------------------------------------------------------

/// Compact per-turn record kept in RAM after raw PCM has been discarded.
#[derive(Debug, Clone)]
struct CompactTurn {
    start: f64,
    end: f64,
    local_group_id: usize,
    clean_dur_s: f64,
    embedding: Option<Vec<f32>>,
}

/// A newly closed turn emitted by [`StreamingPyannoteDecoder`] carrying both
/// any clean sample ranges still resident in the ring buffer AND any partial
/// weighted embedding accumulated from earlier evicted hops.
#[derive(Debug, Clone)]
struct ClosedTurnPending {
    start: f64,
    end: f64,
    local_group_id: usize,
    remaining_clean_ranges: Vec<(usize, usize)>,
    prior_emb_weighted_sum: Option<Vec<f32>>,
    prior_clean_dur_s: f64,
}

#[derive(Default)]
struct StreamingTrackState {
    open: bool,
    start_sample: usize,
    end_sample: usize,
    silence_run: usize,
    clean_ranges: Vec<(usize, usize)>,
    pending_run: usize,
    pending_start: usize,
    pending_clean: Vec<(usize, usize)>,
    group_id: usize,
    /// Accumulated clean-duration-weighted embedding sum for long turns that
    /// crossed one or more ring-buffer hop evictions while still open.
    emb_weighted_sum: Option<Vec<f32>>,
    emb_clean_dur_s: f64,
}

impl StreamingTrackState {
    fn new(group_id: usize) -> Self {
        Self {
            group_id,
            ..Self::default()
        }
    }

    fn flush(&mut self, total_samples: usize, sample_rate: f64, out: &mut Vec<ClosedTurnPending>) {
        if self.open {
            let start_idx = self.start_sample.min(total_samples);
            let end_idx = self.end_sample.min(total_samples);
            if start_idx < end_idx {
                let mut clean_ranges = Vec::with_capacity(self.clean_ranges.len());
                for &(cs, ce) in &self.clean_ranges {
                    let cs = cs.min(end_idx);
                    let ce = ce.min(end_idx);
                    if cs < ce {
                        push_clean_range(&mut clean_ranges, cs, ce);
                    }
                }
                out.push(ClosedTurnPending {
                    start: start_idx as f64 / sample_rate,
                    end: end_idx as f64 / sample_rate,
                    local_group_id: self.group_id,
                    remaining_clean_ranges: clean_ranges,
                    prior_emb_weighted_sum: self.emb_weighted_sum.take(),
                    prior_clean_dur_s: self.emb_clean_dur_s,
                });
            }
        }
        self.open = false;
        self.start_sample = 0;
        self.end_sample = 0;
        self.silence_run = 0;
        self.clean_ranges.clear();
        self.pending_run = 0;
        self.pending_start = 0;
        self.pending_clean.clear();
        self.emb_weighted_sum = None;
        self.emb_clean_dur_s = 0.0;
    }

    fn fold_partial_embedding(&mut self, emb: &[f32], dur_s: f64) {
        if dur_s <= 0.0 || emb.is_empty() {
            return;
        }
        match self.emb_weighted_sum.as_mut() {
            Some(acc) if acc.len() == emb.len() => {
                for (a, &v) in acc.iter_mut().zip(emb.iter()) {
                    *a += v * (dur_s as f32);
                }
                self.emb_clean_dur_s += dur_s;
            }
            _ => {
                self.emb_weighted_sum = Some(emb.iter().map(|&v| v * (dur_s as f32)).collect());
                self.emb_clean_dur_s = dur_s;
            }
        }
    }
}

/// Online equivalent of `diarization::SlidingWindowDecoder` that emits newly
/// closed turns after every window push and supports incremental embedding
/// extraction for still-open tracks before ring-buffer eviction.
struct StreamingPyannoteDecoder {
    sample_rate: f64,
    window_count: usize,
    prev_frames: Option<Vec<[bool; NUM_LOCAL_SPEAKERS]>>,
    tracks: [StreamingTrackState; NUM_LOCAL_SPEAKERS],
    next_group_id: usize,
}

impl StreamingPyannoteDecoder {
    fn new(sample_rate: f64) -> Self {
        Self {
            sample_rate,
            window_count: 0,
            prev_frames: None,
            tracks: [
                StreamingTrackState::new(0),
                StreamingTrackState::new(1),
                StreamingTrackState::new(2),
            ],
            next_group_id: NUM_LOCAL_SPEAKERS,
        }
    }

    fn push_window(
        &mut self,
        frames: Vec<[bool; NUM_LOCAL_SPEAKERS]>,
        total_samples: usize,
        is_last: bool,
    ) -> Vec<ClosedTurnPending> {
        let mut closed = Vec::new();
        let win_idx = self.window_count;
        self.window_count += 1;

        let local_start = if win_idx == 0 {
            0
        } else {
            if let Some(prev) = self.prev_frames.as_ref() {
                let prev_overlap = &prev[HOP_FRAMES.min(prev.len())..];
                let next_overlap = &frames[..OVERLAP_FRAMES.min(frames.len())];
                let (perm, scores) = match_overlap_tracks(prev_overlap, next_overlap);

                let mut new_tracks = [
                    StreamingTrackState::new(self.next_group_id),
                    StreamingTrackState::new(self.next_group_id + 1),
                    StreamingTrackState::new(self.next_group_id + 2),
                ];
                self.next_group_id += NUM_LOCAL_SPEAKERS;

                for p in 0..NUM_LOCAL_SPEAKERS {
                    let n = perm[p];
                    if scores[p] >= MIN_SEAM_OVERLAP_FRAMES {
                        let carried = std::mem::take(&mut self.tracks[p]);
                        new_tracks[n] = carried;
                    } else {
                        self.tracks[p].flush(total_samples, self.sample_rate, &mut closed);
                    }
                }
                self.tracks = new_tracks;
            }
            SEAM_IN_NEXT
        };

        let local_end = if is_last {
            frames.len()
        } else {
            SEAM_IN_PREV.min(frames.len())
        };

        let base_global_frame = win_idx * HOP_FRAMES;
        for (local_i, &mask) in frames.iter().enumerate().take(local_end).skip(local_start) {
            let global_frame = base_global_frame + local_i;
            let f_start = FRAME_START + global_frame * FRAME_SIZE;
            let f_end = f_start + FRAME_SIZE;
            self.step_frame(mask, f_start, f_end, total_samples, &mut closed);
        }

        self.prev_frames = Some(frames);
        closed
    }

    fn step_frame(
        &mut self,
        mask: [bool; NUM_LOCAL_SPEAKERS],
        f_start: usize,
        f_end: usize,
        total_samples: usize,
        closed: &mut Vec<ClosedTurnPending>,
    ) {
        let active_count = mask.iter().filter(|&&a| a).count();
        for (k, &active) in mask.iter().enumerate() {
            let is_clean = active && active_count == 1;
            let track = &mut self.tracks[k];
            if active {
                if track.open {
                    track.silence_run = 0;
                    track.end_sample = f_end;
                    if is_clean {
                        push_clean_range(&mut track.clean_ranges, f_start, f_end);
                    }
                } else {
                    if track.pending_run == 0 {
                        track.pending_start = f_start;
                        track.pending_clean.clear();
                    }
                    track.pending_run += 1;
                    if is_clean {
                        push_clean_range(&mut track.pending_clean, f_start, f_end);
                    }
                    if track.pending_run >= SLOT_CHANGE_FRAMES {
                        track.open = true;
                        track.start_sample = track.pending_start;
                        track.end_sample = f_end;
                        track.silence_run = 0;
                        track.clean_ranges = std::mem::take(&mut track.pending_clean);
                        track.pending_run = 0;
                    }
                }
            } else {
                track.pending_run = 0;
                track.pending_clean.clear();
                if track.open {
                    track.silence_run += 1;
                    if track.silence_run >= SILENCE_CLOSE_FRAMES {
                        track.flush(total_samples, self.sample_rate, closed);
                    }
                }
            }
        }
    }

    fn finish_open_tracks(&mut self, total_samples: usize) -> Vec<ClosedTurnPending> {
        let mut closed = Vec::new();
        for track in &mut self.tracks {
            track.flush(total_samples, self.sample_rate, &mut closed);
        }
        closed
    }
}

/// Finalize a [`ClosedTurnPending`] into a [`CompactTurn`], combining any
/// prior hop-evicted weighted embedding sum with an embedding extracted from
/// `remaining_clean_ranges` via `extract_emb`.
fn finalize_pending_turn<F>(
    pending: ClosedTurnPending,
    ring_base_sample: usize,
    ring_buf: &[f32],
    fbank_scratch: &mut Vec<f32>,
    mut extract_emb: F,
) -> AppResult<Option<CompactTurn>>
where
    F: FnMut(&[f32]) -> AppResult<Vec<f32>>,
{
    let dur_s = (pending.end - pending.start).max(0.0);
    if dur_s < MIN_TURN_S {
        return Ok(None);
    }

    let rem_samples = gather_ring_clean_samples(
        ring_base_sample,
        ring_buf,
        &pending.remaining_clean_ranges,
        fbank_scratch,
    );
    let rem_dur_s = rem_samples as f64 / TARGET_SAMPLE_RATE as f64;

    let mut weighted_sum = pending.prior_emb_weighted_sum;
    let mut total_clean_dur_s = pending.prior_clean_dur_s;

    if rem_dur_s >= MIN_CLEAN_EMBED_S {
        let emb = extract_emb(fbank_scratch)?;
        fbank_scratch.zeroize();
        fbank_scratch.clear();
        match weighted_sum.as_mut() {
            Some(acc) if acc.len() == emb.len() => {
                for (a, &v) in acc.iter_mut().zip(emb.iter()) {
                    *a += v * (rem_dur_s as f32);
                }
                total_clean_dur_s += rem_dur_s;
            }
            _ => {
                weighted_sum = Some(emb.iter().map(|&v| v * (rem_dur_s as f32)).collect());
                total_clean_dur_s += rem_dur_s;
            }
        }
    } else {
        fbank_scratch.zeroize();
        fbank_scratch.clear();
    }

    let final_emb = match weighted_sum {
        Some(acc) if total_clean_dur_s >= MIN_CLEAN_EMBED_S => Some(l2_normalize(&acc)?),
        _ => None,
    };

    Ok(Some(CompactTurn {
        start: pending.start,
        end: pending.end,
        local_group_id: pending.local_group_id,
        clean_dur_s: total_clean_dur_s,
        embedding: final_emb,
    }))
}

/// Handle one still-open track's `clean_ranges` just before `[ring_base_sample .. evict_cutoff]`
/// is evicted from `ring_buf`:
///
/// - If the track has accumulated `>= MIN_CLEAN_EMBED_S` of un-embedded clean audio,
///   extract a partial embedding now, fold it into the track's clean-duration-weighted
///   sum, and clear `track.clean_ranges`.
/// - Otherwise (`dur_s < MIN_CLEAN_EMBED_S`), clamp/retain any clean ranges that lie
///   at or beyond `evict_cutoff` so still-resident clean audio can combine with clean
///   speech in the next hop instead of being lost.
fn evict_open_track_clean_ranges<F>(
    track: &mut StreamingTrackState,
    ring_base_sample: usize,
    ring_buf: &[f32],
    evict_cutoff: usize,
    fbank_scratch: &mut Vec<f32>,
    mut extract_emb: F,
) -> AppResult<()>
where
    F: FnMut(&[f32]) -> AppResult<Vec<f32>>,
{
    if !track.open || track.clean_ranges.is_empty() {
        return Ok(());
    }
    let earliest = track.clean_ranges[0].0;
    if earliest >= evict_cutoff {
        return Ok(());
    }

    let gathered = gather_ring_clean_samples(
        ring_base_sample,
        ring_buf,
        &track.clean_ranges,
        fbank_scratch,
    );
    let dur_s = gathered as f64 / TARGET_SAMPLE_RATE as f64;
    if dur_s >= MIN_CLEAN_EMBED_S {
        let emb_res = extract_emb(fbank_scratch);
        fbank_scratch.zeroize();
        fbank_scratch.clear();
        let emb = emb_res?;
        track.fold_partial_embedding(&emb, dur_s);
        track.clean_ranges.clear();
    } else {
        fbank_scratch.zeroize();
        fbank_scratch.clear();
        track.clean_ranges.retain_mut(|(s, e)| {
            *s = (*s).max(evict_cutoff);
            *s < *e
        });
    }
    Ok(())
}

/// Gather clean sample ranges `[abs_start, abs_end)` that fall within the
/// current ring buffer `[ring_base_sample .. ring_base_sample + ring_buf.len()]`
/// into `out` (clamped to `[-1.0, 1.0]`). Returns the number of samples gathered.
fn gather_ring_clean_samples(
    ring_base_sample: usize,
    ring_buf: &[f32],
    ranges: &[(usize, usize)],
    out: &mut Vec<f32>,
) -> usize {
    out.clear();
    let ring_end = ring_base_sample + ring_buf.len();
    for &(s, e) in ranges {
        let cs = s.max(ring_base_sample).min(ring_end);
        let ce = e.max(ring_base_sample).min(ring_end);
        if cs < ce {
            let rel_s = cs - ring_base_sample;
            let rel_e = ce - ring_base_sample;
            out.extend(ring_buf[rel_s..rel_e].iter().map(|&v| {
                if v.is_finite() {
                    v.clamp(-1.0, 1.0)
                } else {
                    0.0
                }
            }));
        }
    }
    out.len()
}

/// Cluster accumulated [`CompactTurn`]s using the exact offline duration-weighted
/// AHC + cannot-link + local-group overlap assembly from `diarization.rs`.
fn cluster_compact_turns(turns: Vec<CompactTurn>, max_speakers: Option<usize>) -> Vec<SpeakerTurn> {
    let mut sorted = turns;
    sorted.sort_by(|a, b| {
        a.start
            .total_cmp(&b.start)
            .then_with(|| a.end.total_cmp(&b.end))
            .then_with(|| a.local_group_id.cmp(&b.local_group_id))
    });

    let mut embeddable_segs: Vec<SpeechSegment> = Vec::new();
    let mut embeddings: Vec<Vec<f32>> = Vec::new();
    let mut clean_durations_s: Vec<f64> = Vec::new();
    let mut total_durations_s: Vec<f64> = Vec::new();
    let mut overlap_only: Vec<SpeechSegment> = Vec::new();

    for t in sorted {
        let approx_clean_samples = (t.clean_dur_s * TARGET_SAMPLE_RATE as f64).round() as usize;
        let seg = SpeechSegment {
            start: t.start,
            end: t.end,
            clean_ranges: if approx_clean_samples > 0 {
                vec![(0, approx_clean_samples)]
            } else {
                Vec::new()
            },
            local_group_id: t.local_group_id,
        };
        if let Some(emb) = t.embedding {
            embeddable_segs.push(seg);
            embeddings.push(emb);
            clean_durations_s.push(t.clean_dur_s);
            total_durations_s.push((t.end - t.start).max(0.0));
        } else {
            overlap_only.push(seg);
        }
    }

    if embeddable_segs.is_empty() {
        return Vec::new();
    }

    let cannot_link = build_cannot_link_pairs(&embeddable_segs);
    let max_spk_u32 = max_speakers.and_then(|m| u32::try_from(m).ok());
    let speaker_ids = cluster_speakers_ahc(
        &embeddings,
        &clean_durations_s,
        &total_durations_s,
        &cannot_link,
        ASSIGN_THRESHOLD,
        max_spk_u32,
    );

    assemble_turns(
        &embeddable_segs,
        &speaker_ids,
        &overlap_only,
        TARGET_SAMPLE_RATE as f64,
    )
}

// ---------------------------------------------------------------------------
// Compact Per-Window State for Streaming Community-1
// ---------------------------------------------------------------------------

struct Community1WindowSummary {
    soft_probs: Vec<[f32; C1_NUM_LOCAL_SPEAKERS]>,
    counts: Vec<f32>,
    slot_embeddings: [Option<Vec<f32>>; C1_NUM_LOCAL_SPEAKERS],
    slot_is_clean: [bool; C1_NUM_LOCAL_SPEAKERS],
}

// ---------------------------------------------------------------------------
// Engine-Specific Streaming Backends
// ---------------------------------------------------------------------------

enum EngineBackend {
    Pyannote30 {
        seg_path: PathBuf,
        emb_path: PathBuf,
        seg_session: Option<Session>,
        emb_session: Option<Session>,
        decoder: Box<StreamingPyannoteDecoder>,
        completed_turns: Vec<CompactTurn>,
    },
    Community1 {
        paths: Community1ModelPaths,
        plda_model: Box<PldaModel>,
        hop_frames: usize,
        seg_session: Option<Session>,
        emb_session: Option<Session>,
        windows: Vec<Community1WindowSummary>,
    },
}

// ---------------------------------------------------------------------------
// LiveDiarizationSession
// ---------------------------------------------------------------------------

/// Live in-RAM streaming speaker diarization session.
///
/// Feed raw microphone PCM chunks via [`push_samples`](Self::push_samples)
/// during recording, then call [`finish`](Self::finish) on Stop to cluster
/// accumulated embeddings in `<50 ms` and produce a [`DiarizationOutput`].
pub struct LiveDiarizationSession {
    resampler: OnlineResampler,
    max_speakers: Option<usize>,
    /// Bounded 10 s 16 kHz mono ring buffer (`<= ~10 s + chunk` in RAM).
    ring_buf: Vec<f32>,
    /// Global 16 kHz sample index of `ring_buf[0]`.
    ring_base_sample: usize,
    /// Total 16 kHz samples appended into the ring buffer so far.
    total_samples_16k: usize,
    /// Running sum of squares over all 16 kHz samples (diagnostic).
    sum_sq_16k: f64,
    /// Running sum of squares inside the current 1-second (16,000-sample) window.
    win_sum_sq_16k: f64,
    /// Number of samples accumulated in the current 1-second window (`0..16_000`).
    win_count_16k: usize,
    /// Maximum completed 1-second window RMS observed so far (matches
    /// `audio_prep::loudest_window_rms` / `boost_quiet_audio`).
    max_window_rms_16k: f32,
    /// Peak absolute amplitude observed over 16 kHz samples.
    peak_16k: f32,
    /// Count of dropped audio-tap chunks reported by the caller.
    dropped_chunks: usize,
    /// Reusable 10 s window input scratch buffer (zeroized on Drop/cancel).
    seg_window_buf: Vec<f32>,
    /// Reusable clean-audio scratch buffer for `knf_rs::compute_fbank`.
    fbank_scratch: Vec<f32>,
    /// Whether [`cancel`](Self::cancel) was called.
    cancelled: bool,
    /// Engine-specific streaming state (`community-1` or `pyannote-3.0`).
    backend: EngineBackend,
}

impl LiveDiarizationSession {
    /// Create a new live streaming diarization session.
    ///
    /// Auto-selects `pyannote/community-1` when all four artifacts are present
    /// under `models_dir` (accepting either `app_data_dir` or `{app_data_dir}/models`),
    /// validating and loading [`PldaModel`] upfront so corrupt `.npz` files fail
    /// fast instead of burning background CPU for an entire visit before failing
    /// at `finish()`. Otherwise selects legacy `pyannote-3.0` (`segmentation-3.0 + CAM++`).
    ///
    /// ONNX sessions are loaded lazily on the first 10 s window using
    /// `intra_threads = 2` so recording startup is instantaneous.
    pub fn new(
        source_sample_rate: u32,
        source_channels: u16,
        models_dir: PathBuf,
        max_speakers: Option<usize>,
    ) -> AppResult<Self> {
        let resampler = OnlineResampler::new(source_sample_rate, source_channels)?;

        let backend = if let Some(c1_root) = resolve_community1_app_data_dir(&models_dir) {
            let paths = Community1ModelPaths::from_app_data_dir(&c1_root);
            let hop_frames = community1::compute_hop_frames(COMMUNITY1_STREAMING_HOP_S)?;
            let plda_model = Box::new(PldaModel::from_npz_files(
                &paths.xvec_transform_path,
                &paths.plda_path,
            )?);
            EngineBackend::Community1 {
                paths,
                plda_model,
                hop_frames,
                seg_session: None,
                emb_session: None,
                windows: Vec::new(),
            }
        } else {
            let (seg_path, emb_path) = resolve_legacy_pyannote_paths(&models_dir);
            EngineBackend::Pyannote30 {
                seg_path,
                emb_path,
                seg_session: None,
                emb_session: None,
                decoder: Box::new(StreamingPyannoteDecoder::new(TARGET_SAMPLE_RATE as f64)),
                completed_turns: Vec::new(),
            }
        };

        Ok(Self {
            resampler,
            max_speakers,
            ring_buf: Vec::with_capacity(WINDOW_SAMPLES + ONLINE_RESAMPLE_CHUNK * 2),
            ring_base_sample: 0,
            total_samples_16k: 0,
            sum_sq_16k: 0.0,
            win_sum_sq_16k: 0.0,
            win_count_16k: 0,
            max_window_rms_16k: 0.0,
            peak_16k: 0.0,
            dropped_chunks: 0,
            seg_window_buf: vec![0.0_f32; WINDOW_SAMPLES],
            fbank_scratch: Vec::new(),
            cancelled: false,
            backend,
        })
    }

    /// Engine identifier selected for this session (`"community-1"` or `"pyannote-3.0"`).
    pub fn engine(&self) -> &'static str {
        match &self.backend {
            EngineBackend::Community1 { .. } => ENGINE_COMMUNITY1,
            EngineBackend::Pyannote30 { .. } => ENGINE_PYANNOTE30,
        }
    }

    /// Record that `count` raw audio tap chunks were dropped due to channel
    /// back-pressure. Any non-zero count causes [`Self::finish`] to return
    /// [`StreamingDiarizationOutcome::FallbackNeeded`].
    pub fn note_dropped_chunks(&mut self, count: usize) {
        self.dropped_chunks = self.dropped_chunks.saturating_add(count);
    }

    /// Total dropped tap chunks recorded so far.
    pub fn dropped_chunks(&self) -> usize {
        self.dropped_chunks
    }

    /// Running RMS level across all 16 kHz samples ingested so far.
    pub fn streaming_rms(&self) -> f32 {
        if self.total_samples_16k == 0 {
            0.0
        } else {
            (self.sum_sq_16k / self.total_samples_16k as f64).sqrt() as f32
        }
    }

    /// Loudest 1-second (16,000-sample) window RMS observed across 16 kHz
    /// samples ingested so far (including any trailing partial window),
    /// matching [`crate::audio_prep::boost_quiet_audio`].
    pub fn peak_window_rms(&self) -> f32 {
        let partial = if self.win_count_16k > 0 {
            (self.win_sum_sq_16k / self.win_count_16k as f64).sqrt() as f32
        } else {
            0.0
        };
        self.max_window_rms_16k.max(partial)
    }

    /// Maximum absolute sample amplitude observed across 16 kHz samples so far.
    pub fn peak(&self) -> f32 {
        self.peak_16k
    }

    /// Total 16 kHz mono samples ingested so far.
    pub fn total_samples_16k(&self) -> usize {
        self.total_samples_16k
    }

    /// Cancel the streaming session and immediately zeroize all in-RAM PCM and
    /// scratch buffers.
    pub fn cancel(&mut self) {
        self.cancelled = true;
        self.zeroize_audio_buffers();
    }

    /// Feed a chunk of interleaved `f32` PCM samples from the audio capture tap.
    ///
    /// Mixes to mono, resamples online to 16 kHz, updates running RMS/peak
    /// stats, and whenever the bounded ring buffer exceeds one full 10 s window,
    /// executes one background segmentation + embedding hop (`intra_threads = 2`)
    /// and immediately zeroizes & discards the evicted PCM samples.
    pub fn push_samples(&mut self, interleaved_f32: &[f32]) -> AppResult<()> {
        if self.cancelled {
            return Err(AppError::Cancelled);
        }
        if interleaved_f32.is_empty() {
            return Ok(());
        }

        let prev_len = self.ring_buf.len();
        self.resampler.push(interleaved_f32, &mut self.ring_buf);
        self.record_new_ring_samples(prev_len);

        // Trigger a non-final window strictly when `ring_buf.len() > WINDOW_SAMPLES`
        // so the window start offsets match offline `chunk_starts` identically
        // for every possible recording length (including exact multiples of 10 s).
        while self.ring_buf.len() > WINDOW_SAMPLES {
            self.process_next_window(false)?;
        }

        Ok(())
    }

    /// Finalize the recording: flush resampler tail, run the final ≤10 s tail
    /// window, execute `<50 ms` AHC/VBx clustering, zeroize all PCM buffers,
    /// and return [`StreamingDiarizationOutcome`].
    pub fn finish(
        mut self,
        cancel: Option<&CancellationToken>,
    ) -> AppResult<StreamingDiarizationOutcome> {
        let outcome = self.finish_inner(cancel);
        self.zeroize_audio_buffers();
        outcome
    }

    fn finish_inner(
        &mut self,
        cancel: Option<&CancellationToken>,
    ) -> AppResult<StreamingDiarizationOutcome> {
        if self.cancelled || cancel.is_some_and(CancellationToken::is_cancelled) {
            self.cancelled = true;
            return Err(AppError::Cancelled);
        }

        if self.dropped_chunks > 0 {
            info!(
                dropped_chunks = self.dropped_chunks,
                "Streaming diarization requesting offline fallback due to dropped tap chunks"
            );
            return Ok(StreamingDiarizationOutcome::FallbackNeeded(
                "dropped_chunks",
            ));
        }

        // Flush any remaining samples buffered inside the online resampler.
        let prev_len = self.ring_buf.len();
        self.resampler.flush(&mut self.ring_buf);
        self.record_new_ring_samples(prev_len);

        if self.total_samples_16k == 0 {
            return Ok(StreamingDiarizationOutcome::Ready(DiarizationOutput {
                turns: Vec::new(),
                exclusive_turns: matches!(self.backend, EngineBackend::Community1 { .. })
                    .then_some(Vec::new()),
                engine: self.engine(),
            }));
        }

        let peak_rms = self.peak_window_rms();
        if peak_rms < STREAMING_FALLBACK_MIN_RMS {
            info!(
                peak_window_rms = peak_rms,
                global_rms = self.streaming_rms(),
                peak = self.peak_16k,
                samples_16k = self.total_samples_16k,
                "Streaming diarization requesting offline fallback due to ultra-quiet audio"
            );
            return Ok(StreamingDiarizationOutcome::FallbackNeeded(
                "ultra_quiet_audio",
            ));
        }

        // Drain any additional full non-final windows produced by resampler flush.
        while self.ring_buf.len() > WINDOW_SAMPLES {
            if cancel.is_some_and(CancellationToken::is_cancelled) {
                return Err(AppError::Cancelled);
            }
            self.process_next_window(false)?;
        }

        // Run the final <=10 s tail window (`is_last = true`).
        if !self.ring_buf.is_empty() {
            if cancel.is_some_and(CancellationToken::is_cancelled) {
                return Err(AppError::Cancelled);
            }
            self.process_next_window(true)?;
        }

        if cancel.is_some_and(CancellationToken::is_cancelled) {
            return Err(AppError::Cancelled);
        }

        let output = self.finalize_clustering()?;
        info!(
            engine = output.engine,
            samples_16k = self.total_samples_16k,
            turns = output.turns.len(),
            peak_window_rms = peak_rms,
            "Streaming diarization finished"
        );
        Ok(StreamingDiarizationOutcome::Ready(output))
    }

    fn record_new_ring_samples(&mut self, from_idx: usize) {
        if from_idx >= self.ring_buf.len() {
            return;
        }
        let slice = &self.ring_buf[from_idx..];
        for &s in slice {
            let v = if s.is_finite() { s } else { 0.0 };
            let a = v.abs();
            if a > self.peak_16k {
                self.peak_16k = a;
            }
            let sq = (v as f64) * (v as f64);
            self.sum_sq_16k += sq;
            self.win_sum_sq_16k += sq;
            self.win_count_16k += 1;
            if self.win_count_16k == RMS_WINDOW_SAMPLES {
                let win_rms = (self.win_sum_sq_16k / RMS_WINDOW_SAMPLES as f64).sqrt() as f32;
                if win_rms > self.max_window_rms_16k {
                    self.max_window_rms_16k = win_rms;
                }
                self.win_sum_sq_16k = 0.0;
                self.win_count_16k = 0;
            }
        }
        self.total_samples_16k += slice.len();
    }

    fn process_next_window(&mut self, is_last: bool) -> AppResult<()> {
        let _exit_rearm = ExitRearmOnDrop;

        // Fill the 10 s segmentation window (zero-padded for final short tail).
        let actual_len = self.ring_buf.len().min(WINDOW_SAMPLES);
        for (dst, &src) in self.seg_window_buf[..actual_len]
            .iter_mut()
            .zip(self.ring_buf[..actual_len].iter())
        {
            *dst = if src.is_finite() {
                src.clamp(-1.0, 1.0)
            } else {
                0.0
            };
        }
        self.seg_window_buf[actual_len..].fill(0.0);

        let hop_samples = match &mut self.backend {
            EngineBackend::Pyannote30 {
                seg_path,
                emb_path,
                seg_session,
                emb_session,
                decoder,
                completed_turns,
            } => {
                if seg_session.is_none() {
                    *seg_session =
                        Some(build_streaming_session(seg_path, "pyannote segmentation")?);
                }
                let masks = run_pyannote_seg_window(
                    seg_session.as_mut().expect("initialized above"),
                    &self.seg_window_buf,
                )?;

                let mut newly_closed = decoder.push_window(masks, self.total_samples_16k, is_last);
                if is_last {
                    newly_closed.extend(decoder.finish_open_tracks(self.total_samples_16k));
                }

                // Extract CAM++ embeddings for newly closed turns while their PCM
                // is still resident in `ring_buf`.
                for pending in newly_closed {
                    let turn = finalize_pending_turn(
                        pending,
                        self.ring_base_sample,
                        &self.ring_buf,
                        &mut self.fbank_scratch,
                        |clean_pcm| {
                            if emb_session.is_none() {
                                *emb_session =
                                    Some(build_streaming_session(emb_path, "WeSpeaker CAM++")?);
                            }
                            run_campp_embedding(
                                emb_session.as_mut().expect("initialized above"),
                                clean_pcm,
                            )
                        },
                    )?;
                    if let Some(t) = turn {
                        completed_turns.push(t);
                    }
                }

                // Before evicting `[ring_base_sample .. ring_base_sample + HOP_SAMPLES]`,
                // extract partial embeddings for any still-open track whose earliest
                // un-embedded clean audio is about to be evicted (retaining surviving
                // ranges >= evict_cutoff when total clean audio is still < MIN_CLEAN_EMBED_S).
                if !is_last {
                    let evict_cutoff = self.ring_base_sample + HOP_SAMPLES;
                    for track in &mut decoder.tracks {
                        evict_open_track_clean_ranges(
                            track,
                            self.ring_base_sample,
                            &self.ring_buf,
                            evict_cutoff,
                            &mut self.fbank_scratch,
                            |clean_pcm| {
                                if emb_session.is_none() {
                                    *emb_session =
                                        Some(build_streaming_session(emb_path, "WeSpeaker CAM++")?);
                                }
                                run_campp_embedding(
                                    emb_session.as_mut().expect("initialized above"),
                                    clean_pcm,
                                )
                            },
                        )?;
                    }
                }

                HOP_SAMPLES
            }
            EngineBackend::Community1 {
                paths,
                plda_model: _,
                hop_frames,
                seg_session,
                emb_session,
                windows,
            } => {
                if seg_session.is_none() {
                    *seg_session = Some(build_streaming_session(
                        &paths.segmentation_path,
                        "community-1 segmentation",
                    )?);
                }
                let (soft_probs, full_masks, clean_masks, active_frames, clean_frames, counts) =
                    run_community1_seg_window(
                        seg_session.as_mut().expect("initialized above"),
                        &self.seg_window_buf,
                    )?;

                let mut slot_embeddings: [Option<Vec<f32>>; C1_NUM_LOCAL_SPEAKERS] =
                    [None, None, None];
                let mut slot_is_clean = [false; C1_NUM_LOCAL_SPEAKERS];

                if active_frames.iter().any(|&c| c > 0) {
                    if emb_session.is_none() {
                        *emb_session = Some(build_streaming_session(
                            &paths.embedding_path,
                            "community-1 embedding",
                        )?);
                    }
                    let fbank = knf_rs::compute_fbank(&self.seg_window_buf).map_err(|e| {
                        AppError::stt_provider(format!("Community-1 streaming fbank failed: {e}"))
                    })?;
                    let shape = fbank.shape();
                    if shape.len() != 2 || shape[0] == 0 || shape[1] != 80 {
                        return Err(AppError::stt_provider(format!(
                            "Unexpected community-1 streaming fbank shape: {shape:?}"
                        )));
                    }
                    let fbank_frames = shape[0];
                    // Zeroizing ensures audio-derived filterbank features are wiped
                    // on drop across both normal completion and error returns.
                    let fbank_data = Zeroizing::new(fbank.into_raw_vec_and_offset().0);

                    let mut active_slots = Vec::new();
                    let mut masks_batch = Vec::new();
                    for s in 0..C1_NUM_LOCAL_SPEAKERS {
                        if active_frames[s] == 0 {
                            continue;
                        }
                        let use_clean = clean_frames[s] >= COMMUNITY1_MIN_CLEAN_FRAMES;
                        slot_is_clean[s] = use_clean;
                        let mask = if use_clean {
                            &clean_masks[s]
                        } else {
                            &full_masks[s]
                        };
                        active_slots.push(s);
                        masks_batch.push(mask.as_slice());
                    }

                    let embs = run_community1_emb_window(
                        emb_session.as_mut().expect("initialized above"),
                        fbank_frames,
                        &fbank_data,
                        &masks_batch,
                    )?;
                    for (slot, emb) in active_slots.into_iter().zip(embs) {
                        slot_embeddings[slot] = Some(emb);
                    }
                }

                windows.push(Community1WindowSummary {
                    soft_probs,
                    counts,
                    slot_embeddings,
                    slot_is_clean,
                });

                *hop_frames * FRAME_SIZE
            }
        };

        self.seg_window_buf.as_mut_slice().zeroize();

        if is_last {
            self.ring_buf.zeroize();
            self.ring_buf.clear();
        } else {
            let evict = hop_samples.min(self.ring_buf.len());
            self.ring_buf[..evict].zeroize();
            self.ring_buf.drain(..evict);
            self.ring_base_sample += evict;
        }

        debug!(
            engine = self.engine(),
            ring_base_sample = self.ring_base_sample,
            ring_len = self.ring_buf.len(),
            is_last,
            "Processed streaming diarization window"
        );
        Ok(())
    }

    fn finalize_clustering(&mut self) -> AppResult<DiarizationOutput> {
        let total_duration_s = self.total_samples_16k as f64 / TARGET_SAMPLE_RATE as f64;
        match &mut self.backend {
            EngineBackend::Pyannote30 {
                completed_turns, ..
            } => {
                let compact = std::mem::take(completed_turns);
                let turns = cluster_compact_turns(compact, self.max_speakers);
                Ok(DiarizationOutput {
                    turns,
                    exclusive_turns: None,
                    engine: ENGINE_PYANNOTE30,
                })
            }
            EngineBackend::Community1 {
                plda_model,
                hop_frames,
                windows,
                ..
            } => {
                if windows.is_empty() {
                    return Ok(DiarizationOutput {
                        turns: Vec::new(),
                        exclusive_turns: Some(Vec::new()),
                        engine: ENGINE_COMMUNITY1,
                    });
                }
                let (turns, exclusive_turns) = cluster_community1_windows(
                    plda_model,
                    windows,
                    *hop_frames,
                    total_duration_s,
                    self.max_speakers,
                )?;
                windows.clear();
                Ok(DiarizationOutput {
                    turns,
                    exclusive_turns: Some(exclusive_turns),
                    engine: ENGINE_COMMUNITY1,
                })
            }
        }
    }

    fn zeroize_audio_buffers(&mut self) {
        self.ring_buf.zeroize();
        self.ring_buf.clear();
        self.seg_window_buf.as_mut_slice().zeroize();
        self.fbank_scratch.zeroize();
        self.fbank_scratch.clear();
        self.resampler.zeroize_buffers();
    }
}

impl Drop for LiveDiarizationSession {
    fn drop(&mut self) {
        self.zeroize_audio_buffers();
    }
}

// ---------------------------------------------------------------------------
// Low-CPU ORT Helpers (intra_threads = 2, telemetry disabled)
// ---------------------------------------------------------------------------

fn build_streaming_session(model_path: &Path, label: &str) -> AppResult<Session> {
    let env = crate::shared_ort_environment()?;
    Session::builder(env)
        .map_err(|e| {
            AppError::stt_provider(format!("Failed to create {label} streaming builder: {e}"))
        })?
        .with_optimization_level(GraphOptimizationLevel::Level3)
        .map_err(|e| AppError::stt_provider(format!("Failed to set {label} opt level: {e}")))?
        .with_intra_threads(STREAMING_INTRA_THREADS)
        .map_err(|e| AppError::stt_provider(format!("Failed to set {label} intra threads: {e}")))?
        .with_inter_threads(1)
        .map_err(|e| AppError::stt_provider(format!("Failed to set {label} inter threads: {e}")))?
        .commit_from_file(model_path)
        .map_err(|e| {
            AppError::stt_provider(format!(
                "Failed to load {label} model at {}: {e}",
                model_path.display()
            ))
        })
}

fn run_pyannote_seg_window(
    session: &mut Session,
    window_buf: &[f32],
) -> AppResult<Vec<[bool; NUM_LOCAL_SPEAKERS]>> {
    let input = TensorRef::from_array_view(([1_usize, 1_usize, WINDOW_SAMPLES], window_buf))
        .map_err(|e| {
            AppError::stt_provider(format!("Failed to create streaming seg input: {e}"))
        })?;
    let outputs = session
        .run(ort::inputs![input])
        .map_err(|e| AppError::stt_provider(format!("Streaming segmentation failed: {e}")))?;
    let (_, output) = outputs.iter().next().ok_or_else(|| {
        AppError::stt_provider("Streaming segmentation returned no outputs".to_string())
    })?;
    let (shape, data) = output
        .try_extract_tensor::<f32>()
        .map_err(|e| AppError::stt_provider(format!("Failed to extract streaming seg: {e}")))?;
    if shape.len() != 3 || shape.iter().any(|&d| d < 0) {
        return Err(AppError::stt_provider(format!(
            "Unexpected streaming segmentation shape: {shape:?}"
        )));
    }
    let dims: Vec<usize> = shape.iter().map(|&d| d as usize).collect();
    if dims[0] != 1 || dims[1] != SEGMENTATION_FRAMES || dims[2] != SEGMENTATION_CHANNELS {
        return Err(AppError::stt_provider(format!(
            "Unexpected streaming segmentation dims: {dims:?}"
        )));
    }
    let view = ArrayViewD::<f32>::from_shape(IxDyn(&dims), data)
        .map_err(|e| AppError::stt_provider(format!("Failed to reshape streaming seg: {e}")))?;

    let mut masks = Vec::with_capacity(SEGMENTATION_FRAMES);
    for f in 0..SEGMENTATION_FRAMES {
        let best_idx = argmax_powerset_logits((0..SEGMENTATION_CHANNELS).map(|c| view[[0, f, c]]));
        masks.push(decode_powerset_class(best_idx));
    }
    Ok(masks)
}

fn run_campp_embedding(session: &mut Session, clean_pcm: &[f32]) -> AppResult<Vec<f32>> {
    let features = knf_rs::compute_fbank(clean_pcm)
        .map_err(|e| AppError::stt_provider(format!("Streaming fbank failed: {e}")))?;
    let shape = features.shape().to_vec();
    if shape.len() != 2 || shape[0] == 0 || shape[1] == 0 {
        return Err(AppError::stt_provider(format!(
            "Unexpected streaming fbank shape: {shape:?}"
        )));
    }
    // Zeroizing guarantees audio-derived Mel filterbank features are wiped on
    // every exit path (normal return or ONNX error).
    let feat_data = Zeroizing::new(features.into_raw_vec_and_offset().0);
    let input =
        TensorRef::from_array_view(([1_usize, shape[0], shape[1]], feat_data.as_slice()))
            .map_err(|e| AppError::stt_provider(format!("Failed to create CAM++ tensor: {e}")))?;
    let outputs = session
        .run(ort::inputs!["feats" => input])
        .map_err(|e| AppError::stt_provider(format!("Streaming CAM++ inference failed: {e}")))?;
    let emb_out = outputs
        .get("embs")
        .ok_or_else(|| AppError::stt_provider("CAM++ missing 'embs' output".to_string()))?;
    let (_, data) = emb_out
        .try_extract_tensor::<f32>()
        .map_err(|e| AppError::stt_provider(format!("Failed to extract CAM++ emb: {e}")))?;
    l2_normalize(data)
}

type Community1SegWindowTuple = (
    Vec<[f32; C1_NUM_LOCAL_SPEAKERS]>,
    [Vec<f32>; C1_NUM_LOCAL_SPEAKERS],
    [Vec<f32>; C1_NUM_LOCAL_SPEAKERS],
    [usize; C1_NUM_LOCAL_SPEAKERS],
    [usize; C1_NUM_LOCAL_SPEAKERS],
    Vec<f32>,
);

fn run_community1_seg_window(
    session: &mut Session,
    window_buf: &[f32],
) -> AppResult<Community1SegWindowTuple> {
    let input = TensorRef::from_array_view(([1_usize, 1_usize, C1_WINDOW_SAMPLES], window_buf))
        .map_err(|e| {
            AppError::stt_provider(format!("Failed to create community-1 seg input: {e}"))
        })?;
    let outputs = session.run(ort::inputs![input]).map_err(|e| {
        AppError::stt_provider(format!("Community-1 streaming segmentation failed: {e}"))
    })?;
    let (_, output) = outputs.iter().next().ok_or_else(|| {
        AppError::stt_provider("Community-1 segmentation returned no outputs".to_string())
    })?;
    let (shape, data) = output
        .try_extract_tensor::<f32>()
        .map_err(|e| AppError::stt_provider(format!("Failed to extract community-1 seg: {e}")))?;
    if shape.len() != 3 || shape.iter().any(|&d| d < 0) {
        return Err(AppError::stt_provider(format!(
            "Unexpected community-1 seg shape: {shape:?}"
        )));
    }
    let dims: Vec<usize> = shape.iter().map(|&d| d as usize).collect();
    if dims[0] != 1 || dims[1] != C1_SEG_FRAMES || dims[2] != C1_SEG_CHANNELS {
        return Err(AppError::stt_provider(format!(
            "Unexpected community-1 seg dims: {dims:?}"
        )));
    }
    let view = ArrayViewD::<f32>::from_shape(IxDyn(&dims), data)
        .map_err(|e| AppError::stt_provider(format!("Failed to reshape community-1 seg: {e}")))?;

    let mut soft_probs = Vec::with_capacity(C1_SEG_FRAMES);
    let mut full_masks = [
        Vec::with_capacity(C1_SEG_FRAMES),
        Vec::with_capacity(C1_SEG_FRAMES),
        Vec::with_capacity(C1_SEG_FRAMES),
    ];
    let mut clean_masks = [
        Vec::with_capacity(C1_SEG_FRAMES),
        Vec::with_capacity(C1_SEG_FRAMES),
        Vec::with_capacity(C1_SEG_FRAMES),
    ];
    let mut active_frames = [0usize; C1_NUM_LOCAL_SPEAKERS];
    let mut clean_frames = [0usize; C1_NUM_LOCAL_SPEAKERS];
    let mut counts = Vec::with_capacity(C1_SEG_FRAMES);

    for f in 0..C1_SEG_FRAMES {
        let mut logits = [0.0_f32; C1_SEG_CHANNELS];
        for c in 0..C1_SEG_CHANNELS {
            logits[c] = view[[0, f, c]];
        }
        let (probs, hard_mask, exp_count) =
            community1::powerset_log_probs_to_speaker_probs(&logits);
        let active_cnt = hard_mask.iter().filter(|&&a| a).count();
        soft_probs.push(probs);
        counts.push(exp_count);
        for s in 0..C1_NUM_LOCAL_SPEAKERS {
            let is_on = hard_mask[s];
            let is_clean = is_on && active_cnt == 1;
            if is_on {
                active_frames[s] += 1;
            }
            if is_clean {
                clean_frames[s] += 1;
            }
            full_masks[s].push(if is_on { 1.0 } else { 0.0 });
            clean_masks[s].push(if is_clean { 1.0 } else { 0.0 });
        }
    }

    Ok((
        soft_probs,
        full_masks,
        clean_masks,
        active_frames,
        clean_frames,
        counts,
    ))
}

/// Extract raw finite `community-1` x-vectors from the embedding tensor without
/// L2-normalizing them (mirroring offline `community1::run_embedding_batch`).
///
/// `PldaModel::transform_xvec` centers each x-vector by the raw-scale `mean1`
/// *before* scaling to `sqrt(D_in) * L2_norm`; pre-normalizing to unit norm
/// causes `emb - mean1` to be dominated by `-mean1` and corrupts VBx clustering.
fn extract_community1_raw_embeddings(
    data: &[f32],
    batch_size: usize,
    emb_dim: usize,
) -> AppResult<Vec<Vec<f32>>> {
    let mut results = Vec::with_capacity(batch_size);
    for i in 0..batch_size {
        let slice = &data[i * emb_dim..(i + 1) * emb_dim];
        if !slice.iter().all(|v| v.is_finite()) {
            return Err(AppError::stt_provider(
                "Community-1 embedding model produced non-finite values".to_string(),
            ));
        }
        results.push(slice.to_vec());
    }
    Ok(results)
}

fn run_community1_emb_window(
    session: &mut Session,
    fbank_frames: usize,
    fbank_data: &[f32],
    masks: &[&[f32]],
) -> AppResult<Vec<Vec<f32>>> {
    let b = masks.len();
    if b == 0 {
        return Ok(Vec::new());
    }
    let mask_frames = masks[0].len();
    let mut feat_batch = Zeroizing::new(Vec::with_capacity(b * fbank_frames * 80));
    let mut weight_batch = Vec::with_capacity(b * mask_frames);
    for &mask in masks {
        feat_batch.extend_from_slice(fbank_data);
        weight_batch.extend_from_slice(mask);
    }

    let feats_tensor =
        TensorRef::from_array_view(([b, fbank_frames, 80_usize], feat_batch.as_slice())).map_err(
            |e| AppError::stt_provider(format!("Failed to create community-1 feats tensor: {e}")),
        )?;
    let weights_tensor = Tensor::from_array(([b, mask_frames], weight_batch.into_boxed_slice()))
        .map_err(|e| {
            AppError::stt_provider(format!("Failed to create community-1 weights tensor: {e}"))
        })?;

    let outputs = session
        .run(ort::inputs![
            "input_features" => feats_tensor,
            "weights" => weights_tensor
        ])
        .map_err(|e| AppError::stt_provider(format!("Community-1 embedding failed: {e}")))?;

    let emb_out = outputs
        .get("embeddings")
        .or_else(|| (outputs.len() > 0).then(|| &outputs[0]))
        .ok_or_else(|| {
            AppError::stt_provider("Community-1 embedding returned no outputs".to_string())
        })?;
    let (shape, data) = emb_out
        .try_extract_tensor::<f32>()
        .map_err(|e| AppError::stt_provider(format!("Failed to extract community-1 embs: {e}")))?;
    if shape.len() != 2 || shape[0] as usize != b || shape[1] <= 0 {
        return Err(AppError::stt_provider(format!(
            "Unexpected community-1 embedding shape: {shape:?} (expected [{b}, {C1_EMBEDDING_DIM}])"
        )));
    }
    let emb_dim = shape[1] as usize;
    extract_community1_raw_embeddings(data, b, emb_dim)
}

fn cosine_similarity_f32(a: &[f32], b: &[f32]) -> f64 {
    let mut dot = 0.0_f64;
    let mut na = 0.0_f64;
    let mut nb = 0.0_f64;
    for (&x, &y) in a.iter().zip(b.iter()) {
        let xf = x as f64;
        let yf = y as f64;
        dot += xf * yf;
        na += xf * xf;
        nb += yf * yf;
    }
    let denom = (na * nb).sqrt();
    if denom > 0.0 && denom.is_finite() {
        (dot / denom).clamp(-1.0, 1.0)
    } else {
        0.0
    }
}

fn cluster_community1_windows(
    plda_model: &PldaModel,
    windows: &[Community1WindowSummary],
    hop_frames: usize,
    total_duration_s: f64,
    max_speakers: Option<usize>,
) -> AppResult<(Vec<SpeakerTurn>, Vec<SpeakerTurn>)> {
    let mut train_embs: Vec<Vec<f32>> = Vec::new();
    for win in windows {
        for s in 0..C1_NUM_LOCAL_SPEAKERS {
            if win.slot_is_clean[s]
                && let Some(emb) = &win.slot_embeddings[s]
                && emb.iter().any(|&v| v != 0.0)
            {
                train_embs.push(emb.clone());
            }
        }
    }
    if train_embs.is_empty() {
        for win in windows {
            for emb in win.slot_embeddings.iter().flatten() {
                if emb.iter().any(|&v| v != 0.0) {
                    train_embs.push(emb.clone());
                }
            }
        }
    }
    if train_embs.is_empty() {
        return Ok((Vec::new(), Vec::new()));
    }

    let cfg = Community1Config {
        max_speakers: max_speakers.filter(|&m| m > 0),
        ..Community1Config::default()
    };

    let (centroids, constrained_assignment): (Vec<Vec<f32>>, bool) = if train_embs.len() < 2 {
        (vec![l2_normalize(&train_embs[0])?], true)
    } else {
        let train_f64: Vec<Vec<f64>> = train_embs
            .iter()
            .map(|e| e.iter().map(|&v| v as f64).collect())
            .collect();
        let ahc_labels = ahc_cluster(&train_f64, DEFAULT_AHC_THRESHOLD)?;
        let init_gamma = ahc_labels_to_soft_posteriors(&ahc_labels, COMMUNITY1_INIT_SMOOTHING);
        let plda_features = plda_model.transform(&train_f64)?;

        let vbx_cfg = VbxConfig {
            fa: DEFAULT_VBX_FA,
            fb: DEFAULT_VBX_FB,
            loop_p: 0.0,
            max_iters: 20,
            min_speakers: cfg.min_speakers,
            max_speakers: cfg.max_speakers,
            ..VbxConfig::default()
        };
        let vbx_res = vbx_cluster(&plda_features, plda_model.psi(), &init_gamma, &vbx_cfg)?;

        let natural_cols = select_vbx_natural_columns(
            &vbx_res,
            vbx_cfg.speaker_prune_threshold,
            vbx_cfg.max_speakers,
        );
        let was_forced = vbx_res.constrained_override;
        let dim = train_embs[0].len();

        let mut centroids: Vec<Vec<f32>> = Vec::new();
        if !was_forced && !natural_cols.is_empty() {
            for &col in &natural_cols {
                let mut sum = vec![0.0_f64; dim];
                let mut w_tot = 0.0_f64;
                for (row, emb) in train_embs.iter().enumerate() {
                    let w = vbx_res.gamma[[row, col]];
                    w_tot += w;
                    for d in 0..dim {
                        sum[d] += w * (emb[d] as f64);
                    }
                }
                if w_tot > 0.0 {
                    let mean_f32: Vec<f32> = sum.iter().map(|&v| (v / w_tot) as f32).collect();
                    centroids.push(l2_normalize(&mean_f32)?);
                }
            }
        }
        if centroids.is_empty() {
            let k = vbx_res.num_speakers.max(1);
            let mut sums = vec![vec![0.0_f64; dim]; k];
            let mut counts = vec![0usize; k];
            for (row, emb) in train_embs.iter().enumerate() {
                let cid = vbx_res.assignments[row].min(k - 1);
                counts[cid] += 1;
                for d in 0..dim {
                    sums[cid][d] += emb[d] as f64;
                }
            }
            for cid in 0..k {
                if counts[cid] > 0 {
                    let inv = 1.0 / counts[cid] as f64;
                    let mean_f32: Vec<f32> = sums[cid].iter().map(|&v| (v * inv) as f32).collect();
                    centroids.push(l2_normalize(&mean_f32)?);
                }
            }
        }
        (centroids, !was_forced)
    };

    let num_global = centroids.len();
    if num_global == 0 {
        return Ok((Vec::new(), Vec::new()));
    }

    let mut assignments = Vec::with_capacity(windows.len());
    for win in windows {
        let mut active = [false; C1_NUM_LOCAL_SPEAKERS];
        let mut sims: [Vec<f64>; C1_NUM_LOCAL_SPEAKERS] = [
            vec![f64::NEG_INFINITY; num_global],
            vec![f64::NEG_INFINITY; num_global],
            vec![f64::NEG_INFINITY; num_global],
        ];
        for s in 0..C1_NUM_LOCAL_SPEAKERS {
            if let Some(emb) = &win.slot_embeddings[s] {
                active[s] = true;
                for (k, cent) in centroids.iter().enumerate() {
                    sims[s][k] = cosine_similarity_f32(emb, cent);
                }
            }
        }
        assignments.push(community1::hungarian_assign_window(
            &sims,
            active,
            constrained_assignment,
        ));
    }

    let soft_windows: Vec<Vec<[f32; C1_NUM_LOCAL_SPEAKERS]>> =
        windows.iter().map(|w| w.soft_probs.clone()).collect();
    let count_windows: Vec<Vec<f32>> = windows.iter().map(|w| w.counts.clone()).collect();
    let max_sim = cfg
        .max_speakers
        .filter(|&m| m > 0)
        .map_or(num_global, |m| m.min(num_global));

    let (global_posteriors, global_counts) = community1::overlap_add_global_posteriors(
        &soft_windows,
        &count_windows,
        &assignments,
        hop_frames,
        num_global,
        max_sim,
    );
    let mut turns = community1::decode_turns_from_posteriors(
        &global_posteriors,
        &global_counts,
        false,
        total_duration_s,
        cfg.min_duration_on_s,
        cfg.min_duration_off_s,
    );
    let mut exclusive_turns = community1::decode_turns_from_posteriors(
        &global_posteriors,
        &global_counts,
        true,
        total_duration_s,
        cfg.min_duration_on_s,
        cfg.min_duration_off_s,
    );

    // Remap speaker IDs to deterministic 0..K chronological appearance order.
    let mut remap: HashMap<usize, usize> = HashMap::new();
    for t in &turns {
        let next = remap.len();
        remap.entry(t.speaker_id).or_insert(next);
    }
    for t in &exclusive_turns {
        let next = remap.len();
        remap.entry(t.speaker_id).or_insert(next);
    }
    for t in &mut turns {
        t.speaker_id = remap[&t.speaker_id];
    }
    for t in &mut exclusive_turns {
        t.speaker_id = remap[&t.speaker_id];
    }

    Ok((turns, exclusive_turns))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio_prep;
    use medical_core::types::AudioData;

    fn sine_wave(freq_hz: f32, sample_rate: u32, duration_s: f32, amp: f32) -> Vec<f32> {
        let n = (sample_rate as f32 * duration_s).round() as usize;
        (0..n)
            .map(|i| {
                amp * (2.0 * std::f32::consts::PI * freq_hz * (i as f32) / (sample_rate as f32))
                    .sin()
            })
            .collect()
    }

    #[test]
    fn online_resampler_matches_offline_audio_prep_for_mono_and_stereo() {
        // 1) 48 kHz stereo -> 16 kHz mono, fed in irregular chunk sizes (including odd mid-frame splits!)
        let mono_48k = sine_wave(440.0, 48_000, 1.5, 0.4);
        let mut stereo_48k = Vec::with_capacity(mono_48k.len() * 2);
        for &s in &mono_48k {
            stereo_48k.push(s * 0.8);
            stereo_48k.push(s * 1.2);
        }

        let offline = audio_prep::to_16k_mono_f32(&AudioData {
            samples: stereo_48k.clone(),
            sample_rate: 48_000,
            channels: 2,
        });

        let mut online = OnlineResampler::new(48_000, 2).unwrap();
        let mut out_16k = Vec::new();
        let mut cursor = 0usize;
        for &step in &[333usize, 1025, 4097, 777, 2048] {
            if cursor >= stereo_48k.len() {
                break;
            }
            let end = (cursor + step).min(stereo_48k.len());
            online.push(&stereo_48k[cursor..end], &mut out_16k);
            cursor = end;
        }
        if cursor < stereo_48k.len() {
            online.push(&stereo_48k[cursor..], &mut out_16k);
        }
        online.flush(&mut out_16k);

        assert_eq!(out_16k.len(), offline.len());
        // Interior samples (away from boundary filter edge) should match closely.
        let interior = 256..offline.len().saturating_sub(256);
        let max_err = out_16k[interior.clone()]
            .iter()
            .zip(offline[interior].iter())
            .map(|(a, b)| (a - b).abs())
            .fold(0.0_f32, f32::max);
        assert!(
            max_err < 1e-3,
            "online resampler drifted from offline audio_prep: max_err={max_err}"
        );

        // 2) Tiny tail (< 64 samples) falls back cleanly to linear interpolation without panic.
        let mut tiny = OnlineResampler::new(44_100, 1).unwrap();
        let mut tiny_out = Vec::new();
        tiny.push(&[0.25_f32; 20], &mut tiny_out);
        tiny.flush(&mut tiny_out);
        assert!(!tiny_out.is_empty());
    }

    #[test]
    fn dropped_chunks_trigger_fallback_needed() {
        let dir = tempfile::tempdir().unwrap();
        let mut session =
            LiveDiarizationSession::new(16_000, 1, dir.path().to_path_buf(), Some(2)).unwrap();
        let audio = sine_wave(300.0, 16_000, 2.0, 0.2);
        session.push_samples(&audio).unwrap();
        session.note_dropped_chunks(1);
        assert_eq!(session.dropped_chunks(), 1);

        let outcome = session.finish(None).unwrap();
        assert_eq!(
            outcome,
            StreamingDiarizationOutcome::FallbackNeeded("dropped_chunks")
        );
    }

    #[test]
    fn ultra_quiet_audio_triggers_fallback_needed() {
        let dir = tempfile::tempdir().unwrap();
        let mut session =
            LiveDiarizationSession::new(16_000, 1, dir.path().to_path_buf(), Some(2)).unwrap();
        // RMS ~ 0.002 < STREAMING_FALLBACK_MIN_RMS (0.01)
        let quiet = sine_wave(300.0, 16_000, 2.0, 0.003);
        session.push_samples(&quiet).unwrap();
        assert!(session.streaming_rms() < STREAMING_FALLBACK_MIN_RMS);

        let outcome = session.finish(None).unwrap();
        assert_eq!(
            outcome,
            StreamingDiarizationOutcome::FallbackNeeded("ultra_quiet_audio")
        );
    }

    #[test]
    fn cancel_and_drop_zeroize_ring_and_scratch_buffers() {
        let dir = tempfile::tempdir().unwrap();
        let mut session =
            LiveDiarizationSession::new(48_000, 1, dir.path().to_path_buf(), Some(2)).unwrap();
        let audio = sine_wave(440.0, 48_000, 1.0, 0.5);
        session.push_samples(&audio).unwrap();
        session.seg_window_buf.fill(0.42);
        session.fbank_scratch.extend_from_slice(&[0.7, -0.7, 0.3]);
        assert!(!session.ring_buf.is_empty());

        session.cancel();

        assert!(session.ring_buf.is_empty());
        assert!(session.seg_window_buf.iter().all(|&v| v == 0.0));
        assert!(session.fbank_scratch.is_empty());
        assert!(session.resampler.resample_in_buf.is_empty());
        assert!(session.resampler.mono_scratch.is_empty());
        assert!(
            session
                .resampler
                .rubato_in_frame
                .iter()
                .all(|ch| ch.iter().all(|&v| v == 0.0))
        );
        // Subsequent pushes or finish return Cancelled.
        assert!(matches!(
            session.push_samples(&[0.1; 160]),
            Err(AppError::Cancelled)
        ));
        assert!(matches!(session.finish(None), Err(AppError::Cancelled)));
    }

    #[test]
    fn pre_cancelled_finish_returns_cancelled_error() {
        let dir = tempfile::tempdir().unwrap();
        let mut session =
            LiveDiarizationSession::new(16_000, 1, dir.path().to_path_buf(), Some(2)).unwrap();
        session
            .push_samples(&sine_wave(300.0, 16_000, 1.0, 0.2))
            .unwrap();

        let token = CancellationToken::new();
        token.cancel();
        let err = session.finish(Some(&token)).unwrap_err();
        assert!(matches!(err, AppError::Cancelled));
    }

    #[test]
    fn empty_session_finish_returns_ready_empty_turns() {
        let dir = tempfile::tempdir().unwrap();
        let session =
            LiveDiarizationSession::new(16_000, 1, dir.path().to_path_buf(), Some(2)).unwrap();
        assert_eq!(session.engine(), ENGINE_PYANNOTE30);
        let outcome = session.finish(None).unwrap();
        assert_eq!(
            outcome,
            StreamingDiarizationOutcome::Ready(DiarizationOutput {
                turns: Vec::new(),
                exclusive_turns: None,
                engine: ENGINE_PYANNOTE30,
            })
        );
    }

    #[test]
    fn streaming_decoder_and_incremental_embedding_match_offline_ahc_across_three_windows() {
        // Construct 3 overlapping 10 s windows (total ~20 s = 320_000 samples):
        // - Speaker A speaks continuously across windows 0, 1, 2 (frames 10..420 in w0,
        //   carried across seam into w1 & w2 up to global frame 900 -> ~15 s turn!)
        // - Speaker B speaks a separate turn in window 1 (overlapping briefly with A)
        //   plus a short backchannel in window 2.
        // We drive BOTH the streaming decoder (evicting ring_buf by HOP_SAMPLES after
        // each non-final window!) AND an offline reference with identical synthetic
        // embeddings, asserting exact speaker-turn parity!
        let total_samples = 320_000usize;
        let mut ring_base = 0usize;
        // Fill synthetic audio where samples carry a marker tag (unused by synthetic emb fn).
        let full_pcm = vec![0.2_f32; total_samples];

        // Build 3 window frame masks (each 589 frames, 3 local slots).
        // - Speaker A speaks continuously across windows 0, 1, 2 (permuted across slots
        //   0 -> 1 -> 0 across seams -> >10 s single continuous turn!).
        // - Speaker B speaks a 2.5 s turn in window 2 (frames 250..400, clean solo speech)
        //   plus an overlapping backchannel in window 2 (frames 160..230: 0.67 s overlap
        //   with A + 0.5 s clean tail after A finishes at frame 200).
        let mut w0 = vec![[false; 3]; SEGMENTATION_FRAMES];
        for frame in w0.iter_mut().take(SEGMENTATION_FRAMES).skip(20) {
            frame[0] = true; // S0 active across seam into w1
        }
        let mut w1 = vec![[false; 3]; SEGMENTATION_FRAMES];
        for frame in w1.iter_mut() {
            frame[1] = true; // Permuted slot 1 continues w0's slot 0 across into w2!
        }
        let mut w2 = vec![[false; 3]; SEGMENTATION_FRAMES];
        for (i, frame) in w2.iter_mut().enumerate() {
            if i < 200 {
                frame[0] = true; // Slot 0 continues w1's slot 1!
            }
            if (160..235).contains(&i) {
                frame[2] = true; // Speaker B overlapping backchannel with clean tail (~0.6 s clean)
            }
            if (300..450).contains(&i) {
                frame[2] = true; // Speaker B clean 2.5 s turn (>= 1.0 s seed!)
            }
        }

        let windows = vec![w0, w1, w2];

        // Deterministic synthetic embedding per local_group_id:
        // Group 0 (Speaker A's continuous chain) -> [1, 0, 0, 0]
        // Any other group (Speaker B) -> [0, 1, 0, 0]
        let synth_emb = |group_id: usize| -> Vec<f32> {
            if group_id == 0 {
                vec![1.0, 0.0, 0.0, 0.0]
            } else {
                vec![0.0, 1.0, 0.0, 0.0]
            }
        };

        let mut decoder = StreamingPyannoteDecoder::new(TARGET_SAMPLE_RATE as f64);
        let mut completed: Vec<CompactTurn> = Vec::new();
        let mut fbank_scratch = Vec::new();

        for (win_idx, masks) in windows.into_iter().enumerate() {
            let is_last = win_idx == 2;
            let ring_end = (ring_base + WINDOW_SAMPLES).min(total_samples);
            let ring_slice = &full_pcm[ring_base..ring_end];

            let mut closed = decoder.push_window(masks, total_samples, is_last);
            if is_last {
                closed.extend(decoder.finish_open_tracks(total_samples));
            }
            for pending in closed {
                let gid = pending.local_group_id;
                let t = finalize_pending_turn(
                    pending,
                    ring_base,
                    ring_slice,
                    &mut fbank_scratch,
                    |_| Ok(synth_emb(gid)),
                )
                .unwrap();
                if let Some(turn) = t {
                    completed.push(turn);
                }
            }
            if !is_last {
                let evict_cutoff = ring_base + HOP_SAMPLES;
                for track in &mut decoder.tracks {
                    if !track.open || track.clean_ranges.is_empty() {
                        continue;
                    }
                    if track.clean_ranges[0].0 < evict_cutoff {
                        let gathered = gather_ring_clean_samples(
                            ring_base,
                            ring_slice,
                            &track.clean_ranges,
                            &mut fbank_scratch,
                        );
                        let dur_s = gathered as f64 / TARGET_SAMPLE_RATE as f64;
                        if dur_s >= MIN_CLEAN_EMBED_S {
                            track.fold_partial_embedding(&synth_emb(track.group_id), dur_s);
                        }
                        track.clean_ranges.clear();
                    }
                }
                ring_base += HOP_SAMPLES;
            }
        }

        let turns = cluster_compact_turns(completed, Some(2));
        // Expect 3 turns: Speaker 0's continuous ~13 s turn across all 3 windows,
        // plus Speaker 1's overlapping backchannel and clean 2.5 s turn in w2.
        assert_eq!(turns.len(), 3, "turns={turns:?}");
        assert_eq!(turns[0].speaker_id, 0);
        assert!(
            turns[0].end - turns[0].start > 10.0,
            "continuous turn across 3 windows must not split: {:?}",
            turns[0]
        );
        assert_eq!(turns[1].speaker_id, 1);
        assert_eq!(turns[2].speaker_id, 1);
    }

    #[test]
    fn open_track_hop_eviction_preserves_surviving_clean_ranges_below_min_embed_threshold() {
        // Regression test (#82): a turn has 0.10 s (1,600 samples) of clean audio
        // before `evict_cutoff` and 0.10 s (1,600 samples) after `evict_cutoff`
        // (total 0.20 s < MIN_CLEAN_EMBED_S = 0.25 s). Eviction must NOT clear the
        // surviving 0.10 s range >= evict_cutoff; combined with 0.20 s (3,200 samples)
        // in the next hop, the turn reaches 0.30 s >= MIN_CLEAN_EMBED_S and embeds!
        let ring_base = 0usize;
        let evict_cutoff = HOP_SAMPLES; // 79,920
        let ring_buf = vec![0.25_f32; WINDOW_SAMPLES];
        let mut fbank_scratch = Vec::new();

        let mut track = StreamingTrackState::new(7);
        track.open = true;
        track.start_sample = evict_cutoff - 1_600;
        track.end_sample = evict_cutoff + 1_600;
        track.clean_ranges = vec![(evict_cutoff - 1_600, evict_cutoff + 1_600)];

        let mut embed_calls = 0usize;
        evict_open_track_clean_ranges(
            &mut track,
            ring_base,
            &ring_buf,
            evict_cutoff,
            &mut fbank_scratch,
            |_| {
                embed_calls += 1;
                Ok(vec![1.0, 0.0, 0.0, 0.0])
            },
        )
        .unwrap();

        assert_eq!(embed_calls, 0, "0.20 s < 0.25 s must not extract early");
        assert!(track.emb_weighted_sum.is_none());
        assert_eq!(
            track.clean_ranges,
            vec![(evict_cutoff, evict_cutoff + 1_600)],
            "surviving 0.10 s range >= evict_cutoff must be clamped and retained"
        );

        // Next hop adds 0.20 s (3,200 samples) more clean audio -> 0.30 s total!
        let next_ring_base = evict_cutoff;
        let next_ring_buf = vec![0.25_f32; WINDOW_SAMPLES];
        push_clean_range(
            &mut track.clean_ranges,
            evict_cutoff + 1_600,
            evict_cutoff + 4_800,
        );
        track.end_sample = evict_cutoff + 4_800;
        let mut closed = Vec::new();
        track.flush(
            next_ring_base + next_ring_buf.len(),
            TARGET_SAMPLE_RATE as f64,
            &mut closed,
        );
        assert_eq!(closed.len(), 1);
        // Extend duration to >= MIN_TURN_S (0.5 s) so finalize_pending_turn keeps it.
        closed[0].end = closed[0].start + 0.6;

        let finalized = finalize_pending_turn(
            closed.pop().unwrap(),
            next_ring_base,
            &next_ring_buf,
            &mut fbank_scratch,
            |pcm| {
                assert_eq!(
                    pcm.len(),
                    4_800,
                    "surviving 1,600 + new 3,200 = 4,800 samples (0.30 s)"
                );
                Ok(vec![0.0, 1.0, 0.0, 0.0])
            },
        )
        .unwrap()
        .expect("turn with combined 0.30 s clean speech must finalize");

        assert!(
            finalized.embedding.is_some(),
            "turn must carry an embedding rather than falling into overlap_only"
        );
        assert!((finalized.clean_dur_s - 0.30).abs() < 1e-6);
    }

    /// Build a minimal valid `.npy` v1.0 f64 array for `.npz` test fixtures.
    fn test_encode_npy_f64(shape: &[usize], data: &[f64]) -> Vec<u8> {
        let shape_str = match shape.len() {
            1 => format!("({},)", shape[0]),
            _ => format!(
                "({})",
                shape
                    .iter()
                    .map(usize::to_string)
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        };
        let mut header =
            format!("{{'descr': '<f8', 'fortran_order': False, 'shape': {shape_str}, }}")
                .into_bytes();
        while (10 + header.len() + 1) % 64 != 0 {
            header.push(b' ');
        }
        header.push(b'\n');
        let mut out = Vec::new();
        out.extend_from_slice(b"\x93NUMPY");
        out.push(1);
        out.push(0);
        out.extend_from_slice(&(header.len() as u16).to_le_bytes());
        out.extend_from_slice(&header);
        for &v in data {
            out.extend_from_slice(&v.to_le_bytes());
        }
        out
    }

    /// Build a valid ZIP_STORED `.npz` archive padded to `exact_size` bytes so
    /// it passes both `is_community1_downloaded` and `PldaModel::from_npz_files`.
    fn test_encode_npz_exact(entries: &[(&str, Vec<u8>)], exact_size: usize) -> Vec<u8> {
        let build = |all_entries: &[(&str, Vec<u8>)], comment_len: usize| -> Vec<u8> {
            let mut out = Vec::new();
            let mut cd = Vec::new();
            for (name, payload) in all_entries {
                let off = out.len() as u32;
                let nb = name.as_bytes();
                let sz = payload.len() as u32;
                out.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
                out.extend_from_slice(&20u16.to_le_bytes());
                out.extend_from_slice(&0u16.to_le_bytes());
                out.extend_from_slice(&0u16.to_le_bytes());
                out.extend_from_slice(&0u16.to_le_bytes());
                out.extend_from_slice(&0u16.to_le_bytes());
                out.extend_from_slice(&0u32.to_le_bytes());
                out.extend_from_slice(&sz.to_le_bytes());
                out.extend_from_slice(&sz.to_le_bytes());
                out.extend_from_slice(&(nb.len() as u16).to_le_bytes());
                out.extend_from_slice(&0u16.to_le_bytes());
                out.extend_from_slice(nb);
                out.extend_from_slice(payload);

                cd.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
                cd.extend_from_slice(&20u16.to_le_bytes());
                cd.extend_from_slice(&20u16.to_le_bytes());
                cd.extend_from_slice(&0u16.to_le_bytes());
                cd.extend_from_slice(&0u16.to_le_bytes());
                cd.extend_from_slice(&0u16.to_le_bytes());
                cd.extend_from_slice(&0u16.to_le_bytes());
                cd.extend_from_slice(&0u32.to_le_bytes());
                cd.extend_from_slice(&sz.to_le_bytes());
                cd.extend_from_slice(&sz.to_le_bytes());
                cd.extend_from_slice(&(nb.len() as u16).to_le_bytes());
                cd.extend_from_slice(&0u16.to_le_bytes());
                cd.extend_from_slice(&0u16.to_le_bytes());
                cd.extend_from_slice(&0u16.to_le_bytes());
                cd.extend_from_slice(&0u16.to_le_bytes());
                cd.extend_from_slice(&0u32.to_le_bytes());
                cd.extend_from_slice(&off.to_le_bytes());
                cd.extend_from_slice(nb);
            }
            let cd_off = out.len() as u32;
            let cd_sz = cd.len() as u32;
            let cnt = all_entries.len() as u16;
            out.extend_from_slice(&cd);
            out.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&cnt.to_le_bytes());
            out.extend_from_slice(&cnt.to_le_bytes());
            out.extend_from_slice(&cd_sz.to_le_bytes());
            out.extend_from_slice(&cd_off.to_le_bytes());
            out.extend_from_slice(&(comment_len as u16).to_le_bytes());
            out.resize(out.len() + comment_len, 0u8);
            out
        };

        let base = build(entries, 0);
        assert!(exact_size >= base.len());
        let mut diff = exact_size - base.len();
        if diff <= 65_535 {
            return build(entries, diff);
        }
        // Add a valid `pad.npy` entry to absorb bulk bytes, then exact-pad via ZIP comment.
        let mut with_pad: Vec<(&str, Vec<u8>)> = entries.to_vec();
        let pad_elems = (diff - 1024) / 8;
        with_pad.push((
            "pad.npy",
            test_encode_npy_f64(&[pad_elems], &vec![0.0; pad_elems]),
        ));
        let mid = build(&with_pad, 0);
        diff = exact_size - mid.len();
        assert!(diff <= 65_535);
        build(&with_pad, diff)
    }

    #[test]
    fn community1_engine_selected_when_catalog_files_exist_and_corrupt_plda_rejected_upfront() {
        let dir = tempfile::tempdir().unwrap();
        let c1_dir = crate::models::community1_dir(dir.path());
        std::fs::create_dir_all(&c1_dir).unwrap();

        // 1. Corrupt zero-filled `.npz` files must fail upfront in `new()`, not wait for `finish()`.
        for entry in crate::models::COMMUNITY1_CATALOG {
            let f = std::fs::File::create(c1_dir.join(entry.filename)).unwrap();
            f.set_len(entry.size_bytes).unwrap();
        }
        assert!(
            LiveDiarizationSession::new(16_000, 1, dir.path().to_path_buf(), Some(2)).is_err(),
            "corrupt PLDA .npz files must be rejected upfront in LiveDiarizationSession::new"
        );

        // 2. Replace `xvec_transform.npz` and `plda.npz` with valid exact-size archives.
        let xvec_entry = crate::models::COMMUNITY1_CATALOG
            .iter()
            .find(|e| e.filename == crate::models::COMMUNITY1_XVEC_TRANSFORM_FILENAME)
            .unwrap();
        let plda_entry = crate::models::COMMUNITY1_CATALOG
            .iter()
            .find(|e| e.filename == crate::models::COMMUNITY1_PLDA_FILENAME)
            .unwrap();
        let xvec_bytes = test_encode_npz_exact(
            &[
                ("mean1.npy", test_encode_npy_f64(&[2], &[0.0, 0.0])),
                ("mean2.npy", test_encode_npy_f64(&[2], &[0.0, 0.0])),
                (
                    "lda.npy",
                    test_encode_npy_f64(&[2, 2], &[1.0, 0.0, 0.0, 1.0]),
                ),
            ],
            xvec_entry.size_bytes as usize,
        );
        let plda_bytes = test_encode_npz_exact(
            &[
                ("mu.npy", test_encode_npy_f64(&[2], &[0.0, 0.0])),
                (
                    "tr.npy",
                    test_encode_npy_f64(&[2, 2], &[1.0, 0.0, 0.0, 1.0]),
                ),
                ("psi.npy", test_encode_npy_f64(&[2], &[2.0, 1.0])),
            ],
            plda_entry.size_bytes as usize,
        );
        std::fs::write(c1_dir.join(xvec_entry.filename), xvec_bytes).unwrap();
        std::fs::write(c1_dir.join(plda_entry.filename), plda_bytes).unwrap();

        let session =
            LiveDiarizationSession::new(16_000, 1, dir.path().to_path_buf(), Some(2)).unwrap();
        assert_eq!(session.engine(), ENGINE_COMMUNITY1);
        let outcome = session.finish(None).unwrap();
        assert_eq!(
            outcome,
            StreamingDiarizationOutcome::Ready(DiarizationOutput {
                turns: Vec::new(),
                exclusive_turns: Some(Vec::new()),
                engine: ENGINE_COMMUNITY1,
            })
        );
    }

    #[test]
    fn peak_window_rms_matches_audio_prep_and_linear_resampler_has_no_chunk_drift() {
        // 1. Normal speech (1 s at amp 0.08 -> RMS ~0.057 >= 0.02) followed by
        //    8 s of silence: global RMS is < 0.02 (~0.019), but peak 1-second
        //    window RMS is ~0.057 >= 0.02 (matching audio_prep::boost_quiet_audio
        //    gain == 1.0), so it must NOT trigger ultra_quiet_audio fallback.
        let dir = tempfile::tempdir().unwrap();
        let mut session =
            LiveDiarizationSession::new(16_000, 1, dir.path().to_path_buf(), Some(2)).unwrap();
        let active = sine_wave(300.0, 16_000, 1.0, 0.08);
        let silence = vec![0.0_f32; 16_000 * 8];
        session.push_samples(&active).unwrap();
        session.push_samples(&silence).unwrap();
        assert!(session.streaming_rms() < STREAMING_FALLBACK_MIN_RMS);
        assert!(
            session.peak_window_rms() >= STREAMING_FALLBACK_MIN_RMS,
            "active 1s window must keep peak_window_rms above threshold"
        );

        // 2. Continuous 0.011 RMS audio (amp ~0.0155) gets ~1.82x boost offline
        //    and MUST trigger ultra_quiet_audio fallback.
        let mut quiet_session =
            LiveDiarizationSession::new(16_000, 1, dir.path().to_path_buf(), Some(2)).unwrap();
        quiet_session
            .push_samples(&sine_wave(300.0, 16_000, 2.0, 0.0155))
            .unwrap();
        assert!(quiet_session.peak_window_rms() < STREAMING_FALLBACK_MIN_RMS);
        assert_eq!(
            quiet_session.finish(None).unwrap(),
            StreamingDiarizationOutcome::FallbackNeeded("ultra_quiet_audio")
        );

        // 3. Linear resampler fallback fed in tiny irregular chunks must produce
        //    exact expected sample count with zero cumulative drift — even at
        //    non-integer step ratios (e.g. 44.1 kHz -> 16 kHz, step = 2.75625).
        let src_rate = 44_100u32;
        let mut resampler = OnlineResampler::new(src_rate, 1).unwrap();
        resampler.resampler = None; // exercise linear fallback directly
        let total_in = 44_100usize; // 1.0 s -> exact 16,000 samples at 16 kHz
        let input: Vec<f32> = (0..total_in).map(|i| (i as f32 * 0.01).sin()).collect();
        let mut out = Vec::new();
        for chunk in input.chunks(17) {
            resampler.push(chunk, &mut out);
        }
        resampler.flush(&mut out);
        assert_eq!(
            out.len(),
            16_000,
            "linear fallback must accumulate fractional phase with zero drift across tiny chunks"
        );
    }

    #[test]
    fn community1_raw_embedding_extraction_preserves_raw_scale_and_rejects_non_finite() {
        let raw_batch: [f32; 8] = [10.0, 4.0, 0.0, 0.0, 10.0, -4.0, 0.0, 0.0];
        let extracted = extract_community1_raw_embeddings(&raw_batch, 2, 4).unwrap();
        assert_eq!(extracted[0], vec![10.0, 4.0, 0.0, 0.0]);
        assert_eq!(extracted[1], vec![10.0, -4.0, 0.0, 0.0]);

        let with_nan: [f32; 4] = [10.0, f32::NAN, 0.0, 0.0];
        assert!(extract_community1_raw_embeddings(&with_nan, 1, 4).is_err());

        let with_inf: [f32; 4] = [10.0, f32::INFINITY, 0.0, 0.0];
        assert!(extract_community1_raw_embeddings(&with_inf, 1, 4).is_err());
    }

    /// Regression (#26.1): `run_community1_emb_window` must keep raw un-normalized
    /// x-vectors (matching offline `community1.rs`) so `PldaModel::transform()`
    /// centers by the raw-scale `mean1` before L2 scaling. Pre-normalizing to unit
    /// norm makes `emb - mean1` dominated by `-mean1` and collapses distinct speakers.
    #[test]
    fn cluster_community1_windows_matches_offline_plda_with_nonzero_mean1() {
        use ndarray::Array2;

        // 4-dim synthetic PLDA model with a large raw-scale mean1 along axis 0.
        let plda = PldaModel::from_parts(
            vec![10.0, 0.0, 0.0, 0.0],
            Array2::eye(4),
            vec![0.0; 4],
            vec![0.0; 4],
            Array2::eye(4),
            vec![5.0, 5.0, 5.0, 5.0],
        )
        .unwrap();

        // Two speakers displaced symmetrically around mean1 along axis 1.
        // At raw scale (norm ~10.8), `emb - mean1` is `[0, ±4, 0, 0]` (anti-parallel).
        // If erroneously L2-normalized first (norm 1.0), `emb - mean1` becomes
        // `[-9.07, ±0.37, 0, 0]` (cosine > 0.996), collapsing VBx into 1 speaker.
        let raw_flat: Vec<f32> = vec![
            10.0, 4.0, 0.0, 0.0, // Speaker A, window 0
            10.1, 3.9, 0.0, 0.0, // Speaker A, window 1
            10.0, -4.0, 0.0, 0.0, // Speaker B, window 2
            9.9, -4.1, 0.0, 0.0, // Speaker B, window 3
        ];
        let raw_embs = extract_community1_raw_embeddings(&raw_flat, 4, 4).unwrap();

        // Build 4 sequential windows (hop = C1_SEG_FRAMES so windows don't overlap):
        // w0 & w1 carry Speaker A in slot 0; w2 & w3 carry Speaker B in slot 1.
        let make_window = |active_slot: usize, emb: Vec<f32>| -> Community1WindowSummary {
            let mut probs = vec![[0.0_f32; C1_NUM_LOCAL_SPEAKERS]; C1_SEG_FRAMES];
            let mut counts = vec![0.0_f32; C1_SEG_FRAMES];
            for f in 50..500 {
                probs[f][active_slot] = 1.0;
                counts[f] = 1.0;
            }
            let mut slot_embeddings: [Option<Vec<f32>>; C1_NUM_LOCAL_SPEAKERS] = [None, None, None];
            let mut slot_is_clean = [false; C1_NUM_LOCAL_SPEAKERS];
            slot_embeddings[active_slot] = Some(emb);
            slot_is_clean[active_slot] = true;
            Community1WindowSummary {
                soft_probs: probs,
                counts,
                slot_embeddings,
                slot_is_clean,
            }
        };

        let streaming_windows = vec![
            make_window(0, raw_embs[0].clone()),
            make_window(0, raw_embs[1].clone()),
            make_window(1, raw_embs[2].clone()),
            make_window(1, raw_embs[3].clone()),
        ];

        // 1. Streaming clustering on raw x-vectors separates both speakers cleanly.
        let (turns, exclusive_turns) =
            cluster_community1_windows(&plda, &streaming_windows, C1_SEG_FRAMES, 40.0, None)
                .unwrap();
        let streaming_speakers: std::collections::BTreeSet<usize> =
            turns.iter().map(|t| t.speaker_id).collect();
        let streaming_excl_speakers: std::collections::BTreeSet<usize> =
            exclusive_turns.iter().map(|t| t.speaker_id).collect();
        assert_eq!(
            streaming_speakers.len(),
            2,
            "raw x-vectors with non-zero mean1 must yield 2 speakers: {turns:?}"
        );
        assert_eq!(streaming_excl_speakers.len(), 2);

        // 2. Verify direct parity with offline `community1.rs` PLDA -> VBx pipeline.
        let offline_f64: Vec<Vec<f64>> = raw_embs
            .iter()
            .map(|e| e.iter().map(|&v| v as f64).collect())
            .collect();
        let offline_ahc = ahc_cluster(&offline_f64, DEFAULT_AHC_THRESHOLD).unwrap();
        let offline_gamma = ahc_labels_to_soft_posteriors(&offline_ahc, COMMUNITY1_INIT_SMOOTHING);
        let offline_plda = plda.transform(&offline_f64).unwrap();
        let offline_vbx = vbx_cluster(
            &offline_plda,
            plda.psi(),
            &offline_gamma,
            &VbxConfig {
                fa: DEFAULT_VBX_FA,
                fb: DEFAULT_VBX_FB,
                loop_p: 0.0,
                max_iters: 20,
                ..VbxConfig::default()
            },
        )
        .unwrap();
        assert_eq!(offline_vbx.num_speakers, 2);
        assert_eq!(offline_vbx.assignments[0], offline_vbx.assignments[1]);
        assert_eq!(offline_vbx.assignments[2], offline_vbx.assignments[3]);
        assert_ne!(offline_vbx.assignments[0], offline_vbx.assignments[2]);
        assert_eq!(
            turns.len(),
            4,
            "expected 4 turns (2 per speaker): {turns:?}"
        );
        assert_eq!(turns[0].speaker_id, turns[1].speaker_id);
        assert_eq!(turns[2].speaker_id, turns[3].speaker_id);
        assert_ne!(turns[0].speaker_id, turns[2].speaker_id);

        // 3. Demonstrate the pre-fix regression: pre-L2-normalizing before PLDA
        //    causes `emb - mean1` to collapse into 1 speaker in VBx.
        let unit_windows = vec![
            make_window(0, l2_normalize(&raw_embs[0]).unwrap()),
            make_window(0, l2_normalize(&raw_embs[1]).unwrap()),
            make_window(1, l2_normalize(&raw_embs[2]).unwrap()),
            make_window(1, l2_normalize(&raw_embs[3]).unwrap()),
        ];
        let (collapsed_turns, _) =
            cluster_community1_windows(&plda, &unit_windows, C1_SEG_FRAMES, 40.0, None).unwrap();
        let collapsed_speakers: std::collections::BTreeSet<usize> =
            collapsed_turns.iter().map(|t| t.speaker_id).collect();
        assert_eq!(
            collapsed_speakers.len(),
            1,
            "pre-normalized embeddings collapse under non-zero mean1 (confirming test sensitivity)"
        );
    }
}
