//! `pyannote/speaker-diarization-community-1` ONNX inference pipeline in Rust.
//!
//! # Attribution & License (Commercial-Safe)
//!
//! Implements the `pyannote/speaker-diarization-community-1` pipeline
//! (Hervé Bredin et al., pyannoteAI, **CC-BY-4.0**) with WeSpeaker
//! `ResNet34-LM` weighted-pooling speaker embeddings (**CC-BY-4.0** /
//! Apache-2.0) and pure-Rust PLDA + Variational Bayes HMM clustering
//! ([`crate::vbx`]). ONNX weights are sourced from ungated CC-BY-4.0 exports
//! (`Younicorn/pyannote-speaker-diarization-community-1-ONNX`, see
//! [`crate::models::COMMUNITY1_CATALOG`]).
//!
//! # Architecture
//!
//! 1. **Stage 1 — Sliding-window powerset segmentation + soft-posterior
//!    Hann-weighted overlap-add**: 10 s windows (160,000 samples at 16 kHz,
//!    normalized to `[-1.0, 1.0]`) with configurable hop (default 1.0 s,
//!    snapped to exact `FRAME_SIZE = 270` sample multiples) run in batches
//!    (`B = 4`) across a [`ort::session::builder::PrepackedWeights`] worker
//!    pool. The 7 powerset log-probabilities per frame are decoded into
//!    continuous 3-speaker marginal probabilities and instantaneous speaker
//!    counts.
//! 2. **Stage 2 — Multi-mask `WeSpeaker ResNet34-LM` embeddings**: 80-dim
//!    mean-centered Kaldi Mel filterbanks (`knf-rs`) are computed once per
//!    10 s window and paired with per-speaker clean (non-overlap) activity
//!    masks (`weights`) in batched inference across the `PrepackedWeights`
//!    embedding pool.
//! 3. **Stage 3 — AHC → PLDA → VBx → Hungarian cannot-link assignment →
//!    Hann overlap-add → Dual Output**:
//!    - `turns`: standard overlapping speaker diarization turns.
//!    - `exclusive_turns`: **Exclusive Speaker Mode** (single dominant active
//!      speaker per frame) specifically designed for clean ASR word alignment
//!      without overlap drops.
//!
//! # Privacy & Runtime Hardening
//!
//! - **Zero PHI in logs**: only counts, durations, and numeric IDs are logged.
//! - **Zero network calls at inference time**: strictly local ONNX & `.npz` files.
//! - **Telemetry disabled**: uses [`crate::shared_ort_environment`] with
//!   `.with_telemetry(false)`.
//! - **Exit-guard re-arming**: fires [`ExitRearmOnDrop`] on every exit path.
//! - **Idle session eviction**: cached `PrepackedWeights` worker pools are
//!   evicted automatically after `session_idle_ttl` (default 5 min).

use std::collections::HashMap;
use std::f64::consts::PI;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime};

use medical_core::error::{AppError, AppResult};
use ndarray::{ArrayViewD, IxDyn};
use ort::session::Session;
use ort::session::builder::{GraphOptimizationLevel, PrepackedWeights};
use ort::value::{Tensor, TensorRef};
use tokio_util::sync::CancellationToken;
use tracing::{debug, info};
use zeroize::{Zeroize, Zeroizing};

use crate::diarization::SpeakerTurn;
use crate::models::{
    COMMUNITY1_EMBEDDING_FILENAME, COMMUNITY1_PLDA_FILENAME, COMMUNITY1_SEGMENTATION_FILENAME,
    COMMUNITY1_XVEC_TRANSFORM_FILENAME, community1_dir,
};
use crate::vbx::{
    PldaModel, VbxConfig, ahc_cluster, ahc_labels_to_soft_posteriors, select_vbx_natural_columns,
    vbx_cluster,
};

// ---------------------------------------------------------------------------
// Constants (pyannote/speaker-diarization-community-1 exact framing geometry)
// ---------------------------------------------------------------------------

/// Required input sample rate (16 kHz mono).
pub const EXPECTED_SAMPLE_RATE: u32 = 16_000;

/// Sliding window duration in samples (10.0 s at 16 kHz).
pub const WINDOW_SAMPLES: usize = 160_000;

/// Output frame count produced by `segmentation_model.onnx` for one 10 s window.
pub const SEGMENTATION_FRAMES: usize = 589;

/// Number of powerset output classes:
/// `0 = {}`, `1 = {S0}`, `2 = {S1}`, `3 = {S2}`,
/// `4 = {S0,S1}`, `5 = {S0,S2}`, `6 = {S1,S2}`.
pub const SEGMENTATION_CHANNELS: usize = 7;

/// Local speaker slots per 10 s segmentation window.
pub const NUM_LOCAL_SPEAKERS: usize = 3;

/// Sample offset of frame 0 within a 10 s segmentation window.
pub const FRAME_START: usize = 721;

/// Samples per segmentation output frame (`270 / 16000 = 16.875 ms`).
pub const FRAME_SIZE: usize = 270;

/// Expected WeSpeaker `ResNet34-LM` embedding vector dimension.
pub const EMBEDDING_DIM: usize = 256;

/// Default AHC centroid-linkage Euclidean threshold (`community-1` `config.yaml`).
pub const DEFAULT_AHC_THRESHOLD: f64 = 0.6;

/// Default VBx acoustic scale `Fa` (`community-1` `config.yaml`).
pub const DEFAULT_VBX_FA: f64 = 0.07;

/// Default VBx speaker regularization `Fb` (`community-1` `config.yaml`).
pub const DEFAULT_VBX_FB: f64 = 0.8;

/// Default VBx softmax smoothing applied to AHC initial labels.
const DEFAULT_INIT_SMOOTHING: f64 = 7.0;

// ---------------------------------------------------------------------------
// Exit-guard re-arm hook (mirrors diarization.rs for quit-time ORT SIGABRT)
// ---------------------------------------------------------------------------

static EXIT_REARM_HOOK: Mutex<Option<fn()>> = Mutex::new(None);

/// Register the app's exit-guard re-arm callback for `community-1` ORT runs.
///
/// Mirrors [`crate::diarization::set_exit_rearm_hook`]: called once early in
/// app startup so every exit path from [`Community1Diarizer::diarize_cancellable`]
/// re-arms the process exit guard after lazy ORT/knf C++ static registration.
pub fn set_exit_rearm_hook(hook: fn()) {
    let mut slot = EXIT_REARM_HOOK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    *slot = Some(hook);
}

fn run_exit_rearm_hook() {
    let slot = EXIT_REARM_HOOK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(hook) = *slot {
        hook();
    }
}

/// Drop guard that fires the exit-guard re-arm hook on every exit path
/// (success, error, cancellation, or panic unwind).
struct ExitRearmOnDrop;

impl Drop for ExitRearmOnDrop {
    fn drop(&mut self) {
        run_exit_rearm_hook();
    }
}

// ---------------------------------------------------------------------------
// Public configuration & output types
// ---------------------------------------------------------------------------

/// Local filesystem paths to the four `pyannote/community-1` artifacts.
#[derive(Debug, Clone)]
pub struct Community1ModelPaths {
    /// Path to `segmentation_model.onnx`.
    pub segmentation_path: PathBuf,
    /// Path to `embedding_model.onnx` (WeSpeaker ResNet34-LM with weighted pooling).
    pub embedding_path: PathBuf,
    /// Path to `xvec_transform.npz` (`mean1`, `mean2`, `lda`).
    pub xvec_transform_path: PathBuf,
    /// Path to `plda.npz` (`mu`, `tr`, `psi`).
    pub plda_path: PathBuf,
}

impl Community1ModelPaths {
    /// Resolve the standard artifact paths under `{app_data_dir}/models/community-1/`.
    pub fn from_app_data_dir(app_data_dir: &Path) -> Self {
        let dir = community1_dir(app_data_dir);
        Self {
            segmentation_path: dir.join(COMMUNITY1_SEGMENTATION_FILENAME),
            embedding_path: dir.join(COMMUNITY1_EMBEDDING_FILENAME),
            xvec_transform_path: dir.join(COMMUNITY1_XVEC_TRANSFORM_FILENAME),
            plda_path: dir.join(COMMUNITY1_PLDA_FILENAME),
        }
    }
}

/// Runtime tuning & clustering hyperparameters for [`Community1Diarizer`].
#[derive(Debug, Clone)]
pub struct Community1Config {
    /// Sliding window hop in seconds (default `1.0` s = 90% overlap, snapped to
    /// an exact multiple of `FRAME_SIZE = 270` samples). Setting `2.0` s trades
    /// ~2x segmentation speed for slightly coarser boundary smoothing.
    pub hop_duration_s: f64,
    /// Batch size for Stage 1 segmentation inference (default `4`).
    pub seg_batch_size: usize,
    /// Batch size for Stage 2 embedding inference (default `4`).
    pub emb_batch_size: usize,
    /// Number of parallel `Session` workers sharing one [`PrepackedWeights`]
    /// buffer per model (clamped to `1..=4`).
    pub num_workers: usize,
    /// Minimum clean (non-overlap) active frames required to prefer the clean
    /// mask over the full speaker mask in Stage 2 (default `10`, ~169 ms).
    pub min_clean_frames: usize,
    /// AHC centroid-linkage Euclidean distance threshold (default `0.6`).
    pub ahc_threshold: f64,
    /// VBx acoustic scale `Fa` (default `0.07`).
    pub vbx_fa: f64,
    /// VBx speaker regularization `Fb` (default `0.8`).
    pub vbx_fb: f64,
    /// VBx HMM self-transition probability (default `0.0` for unordered window
    /// embeddings, matching `pyannote/community-1`).
    pub vbx_loop_p: f64,
    /// Maximum VBx iterations (default `20`).
    pub vbx_max_iters: usize,
    /// Minimum turn duration in seconds to retain after reconstruction (default `0.0`).
    pub min_duration_on_s: f64,
    /// Minimum gap duration in seconds between same-speaker turns to bridge (default `0.0`).
    pub min_duration_off_s: f64,
    /// Optional lower bound on detected speakers.
    pub min_speakers: Option<usize>,
    /// Optional upper bound on detected speakers.
    pub max_speakers: Option<usize>,
    /// Idle TTL after which cached `PrepackedWeights` session pools are evicted
    /// to reclaim RAM (default 5 minutes).
    pub session_idle_ttl: Duration,
}

impl Default for Community1Config {
    fn default() -> Self {
        let auto_workers = std::thread::available_parallelism()
            .map(|n| (n.get() / 2).clamp(1, 4))
            .unwrap_or(2);
        Self {
            hop_duration_s: 1.0,
            seg_batch_size: 4,
            emb_batch_size: 4,
            num_workers: auto_workers,
            min_clean_frames: 10,
            ahc_threshold: DEFAULT_AHC_THRESHOLD,
            vbx_fa: DEFAULT_VBX_FA,
            vbx_fb: DEFAULT_VBX_FB,
            vbx_loop_p: 0.0,
            vbx_max_iters: 20,
            min_duration_on_s: 0.0,
            min_duration_off_s: 0.0,
            min_speakers: None,
            max_speakers: None,
            session_idle_ttl: Duration::from_secs(300),
        }
    }
}

/// Dual-mode output of [`Community1Diarizer`].
#[derive(Debug, Clone)]
pub struct Community1Output {
    /// Standard overlapping diarization turns (preserves simultaneous speech).
    pub turns: Vec<SpeakerTurn>,
    /// **Exclusive Speaker Mode**: single dominant active speaker per frame,
    /// guaranteed non-overlapping (`exclusive_turns[i].end <= exclusive_turns[i+1].start`),
    /// designed for clean ASR word alignment.
    pub exclusive_turns: Vec<SpeakerTurn>,
    /// Number of unique speakers in `turns` (IDs are contiguous `0..num_speakers`).
    pub num_speakers: usize,
    /// Per-speaker L2-normalized centroid embeddings (indexed by `speaker_id`).
    pub speaker_embeddings: Vec<Vec<f32>>,
}

// ---------------------------------------------------------------------------
// PrepackedWeights Session Pool with Idle Eviction
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct PoolKey {
    path: PathBuf,
    num_workers: usize,
    opt_level: u8,
    file_len: u64,
    file_mtime_nanos: u128,
}

struct SessionPool {
    /// Kept alive alongside sessions; `ort` also holds an `Arc` inside each
    /// session, and keeping the handle here documents ownership explicitly.
    _prepacked: PrepackedWeights,
    workers: Vec<Mutex<Session>>,
}

struct CachedPool<P> {
    pool: Arc<P>,
    last_used: Instant,
}

type PoolCacheClock = Arc<dyn Fn() -> Instant + Send + Sync>;

struct InFlightLoad<P> {
    result: Mutex<Option<Result<Arc<P>, String>>>,
    condvar: Condvar,
}

impl<P> InFlightLoad<P> {
    fn new() -> Self {
        Self {
            result: Mutex::new(None),
            condvar: Condvar::new(),
        }
    }

    fn complete(&self, outcome: Result<Arc<P>, String>) {
        let mut guard = self
            .result
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *guard = Some(outcome);
        self.condvar.notify_all();
    }

    fn wait(&self) -> Result<Arc<P>, String> {
        let mut guard = self
            .result
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        loop {
            if let Some(res) = guard.as_ref() {
                return res.clone();
            }
            guard = self
                .condvar
                .wait(guard)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
        }
    }
}

struct PoolCacheState<P> {
    entries: HashMap<PoolKey, CachedPool<P>>,
    in_flight: HashMap<PoolKey, Arc<InFlightLoad<P>>>,
    generation: u64,
}

/// Multi-key ONNX session pool cache with:
/// - `Arc::strong_count > 1` protection against evicting in-flight pools
///   (mirroring [`crate::whisper::WhisperContextCache::evict_if_idle`]),
/// - Per-`PoolKey` single-flight coalescing so concurrent cold loads share one
///   multi-hundred-MB build instead of duplicating weights in RAM.
struct Community1PoolCache<P> {
    clock: PoolCacheClock,
    state: Mutex<PoolCacheState<P>>,
}

struct InFlightPanicGuard<'a, P> {
    cache: &'a Community1PoolCache<P>,
    key: PoolKey,
    flight: Arc<InFlightLoad<P>>,
    armed: bool,
}

impl<P> Drop for InFlightPanicGuard<'_, P> {
    fn drop(&mut self) {
        if self.armed {
            let mut state = self
                .cache
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state.in_flight.remove(&self.key);
            drop(state);
            self.flight
                .complete(Err("community-1 session pool loader panicked".to_string()));
        }
    }
}

impl<P> Community1PoolCache<P> {
    fn new() -> Self {
        Self::with_clock(Arc::new(Instant::now))
    }

    fn with_clock(clock: PoolCacheClock) -> Self {
        Self {
            clock,
            state: Mutex::new(PoolCacheState {
                entries: HashMap::new(),
                in_flight: HashMap::new(),
                generation: 0,
            }),
        }
    }

    fn get_or_load<F>(&self, key: PoolKey, idle_ttl: Duration, loader: F) -> AppResult<Arc<P>>
    where
        F: FnOnce() -> AppResult<Arc<P>>,
    {
        let (waiter, leader) = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let now = (self.clock)();
            // Evict stale sibling entries, but never evict a sibling that is
            // still checked out (`Arc::strong_count > 1`) — refresh its
            // `last_used` timestamp instead.
            state.entries.retain(|k, entry| {
                if k == &key {
                    return true;
                }
                if Arc::strong_count(&entry.pool) > 1 {
                    entry.last_used = now;
                    true
                } else {
                    now.duration_since(entry.last_used) < idle_ttl
                }
            });
            if let Some(entry) = state.entries.get_mut(&key) {
                entry.last_used = now;
                return Ok(Arc::clone(&entry.pool));
            }
            if let Some(existing) = state.in_flight.get(&key) {
                (Some(Arc::clone(existing)), None)
            } else {
                let flight = Arc::new(InFlightLoad::new());
                state.in_flight.insert(key.clone(), Arc::clone(&flight));
                (None, Some((flight, state.generation)))
            }
        };

        if let Some(flight) = waiter {
            return flight.wait().map_err(AppError::stt_provider);
        }

        let (flight, start_generation) = leader.expect("either waiter or leader is set");
        let mut panic_guard = InFlightPanicGuard {
            cache: self,
            key: key.clone(),
            flight: Arc::clone(&flight),
            armed: true,
        };

        // Run the expensive ONNX session build outside the cache lock so
        // distinct `PoolKey`s and cache queries never block on I/O.
        let result = loader();
        panic_guard.armed = false;

        {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state.in_flight.remove(&key);
            if let Ok(ref pool) = result
                && state.generation == start_generation
            {
                state.entries.insert(
                    key,
                    CachedPool {
                        pool: Arc::clone(pool),
                        last_used: (self.clock)(),
                    },
                );
            }
        }

        match &result {
            Ok(pool) => flight.complete(Ok(Arc::clone(pool))),
            Err(err) => flight.complete(Err(err.to_string())),
        }

        result
    }

    fn evict_idle(&self, idle_ttl: Duration) -> usize {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let now = (self.clock)();
        let before = state.entries.len();
        state.entries.retain(|_, entry| {
            if Arc::strong_count(&entry.pool) > 1 {
                entry.last_used = now;
                true
            } else {
                now.duration_since(entry.last_used) < idle_ttl
            }
        });
        before.saturating_sub(state.entries.len())
    }

    fn clear(&self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.generation = state.generation.wrapping_add(1);
        state.entries.clear();
    }
}

fn session_cache() -> &'static Community1PoolCache<SessionPool> {
    static CACHE: OnceLock<Community1PoolCache<SessionPool>> = OnceLock::new();
    CACHE.get_or_init(Community1PoolCache::new)
}

/// Evict any cached `community-1` ONNX session pools that have been idle for
/// at least `idle_ttl` and have no in-flight holders (`Arc::strong_count == 1`).
/// Returns the number of pools evicted.
pub fn evict_idle_sessions(idle_ttl: Duration) -> usize {
    session_cache().evict_idle(idle_ttl)
}

/// Immediately drop all cached `community-1` ONNX session pools to release RAM.
pub fn clear_session_cache() {
    session_cache().clear();
}

fn file_fingerprint(path: &Path) -> AppResult<(u64, u128)> {
    let meta = std::fs::metadata(path).map_err(|e| {
        AppError::stt_provider(format!(
            "Failed to read community-1 model metadata {}: {e}",
            path.display()
        ))
    })?;
    if !meta.is_file() || meta.len() == 0 {
        return Err(AppError::stt_provider(format!(
            "Community-1 model file is missing or empty: {}",
            path.display()
        )));
    }
    let mtime_nanos = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_nanos());
    Ok((meta.len(), mtime_nanos))
}

fn opt_level_code(level: GraphOptimizationLevel) -> u8 {
    match level {
        GraphOptimizationLevel::Disable => 0,
        GraphOptimizationLevel::Level1 => 1,
        GraphOptimizationLevel::Level2 => 2,
        GraphOptimizationLevel::Level3 => 3,
        _ => 255,
    }
}

/// Checkout or build a [`SessionPool`] sharing one [`PrepackedWeights`] buffer
/// across `num_workers` sessions (`intra_threads = 1` per worker).
fn get_or_build_session_pool(
    model_path: &Path,
    num_workers: usize,
    opt_level: GraphOptimizationLevel,
    idle_ttl: Duration,
) -> AppResult<Arc<SessionPool>> {
    let num_workers = num_workers.clamp(1, 4);
    let (file_len, file_mtime_nanos) = file_fingerprint(model_path)?;
    let key = PoolKey {
        path: model_path.to_path_buf(),
        num_workers,
        opt_level: opt_level_code(opt_level),
        file_len,
        file_mtime_nanos,
    };

    session_cache().get_or_load(key, idle_ttl, || {
        // Build shared PrepackedWeights container and `num_workers` sessions outside lock.
        let env = crate::shared_ort_environment()?;
        let prepacked = PrepackedWeights::new();
        let mut workers = Vec::with_capacity(num_workers);
        for _ in 0..num_workers {
            let session = Session::builder(env)
                .map_err(|e| {
                    AppError::stt_provider(format!(
                        "Failed to create community-1 session builder: {e}"
                    ))
                })?
                .with_optimization_level(opt_level)
                .map_err(|e| {
                    AppError::stt_provider(format!(
                        "Failed to set community-1 graph optimization level: {e}"
                    ))
                })?
                .with_intra_threads(1)
                .map_err(|e| {
                    AppError::stt_provider(format!("Failed to set community-1 intra threads: {e}"))
                })?
                .with_prepacked_weights(&prepacked)
                .map_err(|e| {
                    AppError::stt_provider(format!(
                        "Failed to attach PrepackedWeights container: {e}"
                    ))
                })?
                .commit_from_file(model_path)
                .map_err(|e| {
                    AppError::stt_provider(format!(
                        "Failed to load community-1 ONNX model {}: {e}",
                        model_path.display()
                    ))
                })?;
            workers.push(Mutex::new(session));
        }

        Ok(Arc::new(SessionPool {
            _prepacked: prepacked,
            workers,
        }))
    })
}

// ---------------------------------------------------------------------------
// Pure Mathematical & Signal-Processing Primitives (Unit-Tested Directly)
// ---------------------------------------------------------------------------

/// Compute a strictly positive symmetric Hann window of length `n` for
/// overlap-add aggregation. Uses the midpoint-shifted formula
/// `0.5 * (1 - cos(2*pi*(i + 0.5) / n))` floored at `1e-4` so boundary frames
/// of the first and last windows always retain positive weight.
pub fn hann_weights(n: usize) -> Vec<f64> {
    if n == 0 {
        return Vec::new();
    }
    if n == 1 {
        return vec![1.0];
    }
    let nf = n as f64;
    (0..n)
        .map(|i| {
            let w = 0.5 * (1.0 - (2.0 * PI * (i as f64 + 0.5) / nf).cos());
            w.max(1e-4)
        })
        .collect()
}

/// Convert a single frame's 7 powerset log-probabilities into:
/// - `probs`: continuous marginal probability `[P(S0), P(S1), P(S2)]` in `[0, 1]`,
/// - `hard_mask`: binary activity `[s0, s1, s2]` from the MAP powerset class,
/// - `expected_count`: continuous expected number of simultaneous speakers
///   `P(1 spk) + 2 * P(2 spk)` in `[0.0, 2.0]`.
///
/// Uses numerically stable softmax so both log-softmax outputs (standard
/// `segmentation_model.onnx`) and unnormalized logits decode identically.
pub fn powerset_log_probs_to_speaker_probs(
    logits: &[f32; SEGMENTATION_CHANNELS],
) -> ([f32; NUM_LOCAL_SPEAKERS], [bool; NUM_LOCAL_SPEAKERS], f32) {
    let mut max_v = f32::NEG_INFINITY;
    let mut argmax = 0usize;
    for (c, &v) in logits.iter().enumerate() {
        if v.is_finite() && v > max_v {
            max_v = v;
            argmax = c;
        }
    }
    if !max_v.is_finite() {
        return ([0.0; NUM_LOCAL_SPEAKERS], [false; NUM_LOCAL_SPEAKERS], 0.0);
    }

    let mut probs7 = [0.0_f32; SEGMENTATION_CHANNELS];
    let mut sum = 0.0_f32;
    for c in 0..SEGMENTATION_CHANNELS {
        let p = if logits[c].is_finite() {
            (logits[c] - max_v).exp()
        } else {
            0.0
        };
        probs7[c] = p;
        sum += p;
    }
    if sum > 0.0 {
        for p in &mut probs7 {
            *p /= sum;
        }
    }

    // Powerset mapping:
    // 0: {}  1: {S0}  2: {S1}  3: {S2}  4: {S0,S1}  5: {S0,S2}  6: {S1,S2}
    let s0 = (probs7[1] + probs7[4] + probs7[5]).clamp(0.0, 1.0);
    let s1 = (probs7[2] + probs7[4] + probs7[6]).clamp(0.0, 1.0);
    let s2 = (probs7[3] + probs7[5] + probs7[6]).clamp(0.0, 1.0);

    let hard_mask = match argmax {
        1 => [true, false, false],
        2 => [false, true, false],
        3 => [false, false, true],
        4 => [true, true, false],
        5 => [true, false, true],
        6 => [false, true, true],
        _ => [false, false, false],
    };

    let expected_count =
        (probs7[1] + probs7[2] + probs7[3]) + 2.0 * (probs7[4] + probs7[5] + probs7[6]);

    ([s0, s1, s2], hard_mask, expected_count)
}

/// Compute sliding window hop in segmentation frames (`>= 1` and `<= SEGMENTATION_FRAMES`),
/// snapping `hop_duration_s` to an exact integer multiple of `FRAME_SIZE`.
pub fn compute_hop_frames(hop_duration_s: f64) -> AppResult<usize> {
    if !hop_duration_s.is_finite() || hop_duration_s <= 0.0 {
        return Err(AppError::stt_provider(format!(
            "Invalid hop_duration_s: must be finite and > 0, got {hop_duration_s}"
        )));
    }
    let raw_frames = (hop_duration_s * EXPECTED_SAMPLE_RATE as f64 / FRAME_SIZE as f64).round();
    let hop_frames = (raw_frames as usize).clamp(1, SEGMENTATION_FRAMES);
    Ok(hop_frames)
}

/// Compute window start sample offsets for a recording of `total_samples`
/// given `hop_frames`.
fn compute_window_starts(total_samples: usize, hop_frames: usize) -> Vec<usize> {
    if total_samples == 0 {
        return Vec::new();
    }
    let hop_samples = hop_frames * FRAME_SIZE;
    let mut starts = vec![0usize];
    let mut next = 0usize;
    while next + WINDOW_SAMPLES < total_samples {
        next += hop_samples;
        starts.push(next);
    }
    starts
}

/// L2-normalize an `f32` embedding vector, rejecting empty or non-finite inputs.
fn l2_normalize_f32(emb: &[f32]) -> AppResult<Vec<f32>> {
    if emb.is_empty() {
        return Err(AppError::stt_provider(
            "Community-1 embedding model returned an empty vector".to_string(),
        ));
    }
    if emb.iter().any(|v| !v.is_finite()) {
        return Err(AppError::stt_provider(
            "Community-1 embedding model returned non-finite values".to_string(),
        ));
    }
    let norm = emb
        .iter()
        .map(|&v| (v as f64) * (v as f64))
        .sum::<f64>()
        .sqrt();
    if norm == 0.0 {
        return Ok(vec![0.0; emb.len()]);
    }
    Ok(emb.iter().map(|&v| (v as f64 / norm) as f32).collect())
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
    let denom = na.sqrt() * nb.sqrt();
    if denom == 0.0 { 0.0 } else { dot / denom }
}

/// Exact Hungarian (Kuhn-Munkres) algorithm for maximum-weight bipartite
/// matching on a rectangular `rows x cols` score matrix (`rows <= cols`).
///
/// Returns `assignment[r] = c` maximizing `sum_r scores[r][assignment[r]]`
/// with all assigned columns distinct. Deterministic on ties.
pub fn hungarian_max_assignment(scores: &[Vec<f64>]) -> Vec<usize> {
    let n = scores.len();
    if n == 0 {
        return Vec::new();
    }
    let m = scores[0].len();
    assert!(
        m >= n,
        "hungarian_max_assignment requires cols ({m}) >= rows ({n})"
    );

    // Convert maximization to minimization: cost[i][j] = max_score - scores[i][j].
    let max_score = scores
        .iter()
        .flat_map(|row| row.iter().copied())
        .filter(|v| v.is_finite())
        .fold(f64::NEG_INFINITY, f64::max);
    let shift = if max_score.is_finite() {
        max_score
    } else {
        0.0
    };
    let big_cost = 1e9_f64;

    // 1-indexed Jonker-Volgenant / classic Hungarian potentials (u, v, p, way).
    let mut u = vec![0.0_f64; n + 1];
    let mut v = vec![0.0_f64; m + 1];
    let mut p = vec![0usize; m + 1];
    let mut way = vec![0usize; m + 1];

    for i in 1..=n {
        p[0] = i;
        let mut j0 = 0usize;
        let mut minv = vec![f64::INFINITY; m + 1];
        let mut used = vec![false; m + 1];

        loop {
            used[j0] = true;
            let i0 = p[j0];
            let mut delta = f64::INFINITY;
            let mut j1 = 0usize;

            for j in 1..=m {
                if used[j] {
                    continue;
                }
                let raw = scores[i0 - 1][j - 1];
                let cost = if raw.is_finite() {
                    shift - raw
                } else {
                    big_cost
                };
                let cur = cost - u[i0] - v[j];
                if cur < minv[j] {
                    minv[j] = cur;
                    way[j] = j0;
                }
                if minv[j] < delta {
                    delta = minv[j];
                    j1 = j;
                }
            }

            for j in 0..=m {
                if used[j] {
                    u[p[j]] += delta;
                    v[j] -= delta;
                } else {
                    minv[j] -= delta;
                }
            }

            j0 = j1;
            if p[j0] == 0 {
                break;
            }
        }

        loop {
            let j1 = way[j0];
            p[j0] = p[j1];
            j0 = j1;
            if j0 == 0 {
                break;
            }
        }
    }

    let mut assignment = vec![0usize; n];
    for j in 1..=m {
        if p[j] > 0 {
            assignment[p[j] - 1] = j - 1;
        }
    }
    assignment
}

/// Assign a window's 3 local speaker slots to global speaker cluster IDs
/// (`0..num_global`) with cannot-link constraints via [`hungarian_max_assignment`].
///
/// - Inactive local slots (`active[s] == false`) receive `None`.
/// - When `num_global >= active_count` and `constrained == true`, active local
///   slots receive strictly distinct global speaker IDs maximizing total cosine
///   similarity.
/// - When `num_global < active_count` (e.g. `max_speakers = 1`), the highest-
///   affinity `num_global` slots get a bijective Hungarian match and any
///   remaining active slot falls back to its argmax global speaker so speech is
///   never dropped.
///
/// `similarities[s]` has length `num_global` for each local speaker `s in 0..3`.
pub fn hungarian_assign_window(
    similarities: &[Vec<f64>; NUM_LOCAL_SPEAKERS],
    active: [bool; NUM_LOCAL_SPEAKERS],
    constrained: bool,
) -> [Option<usize>; NUM_LOCAL_SPEAKERS] {
    let mut out = [None; NUM_LOCAL_SPEAKERS];
    let active_slots: Vec<usize> = (0..NUM_LOCAL_SPEAKERS).filter(|&s| active[s]).collect();
    if active_slots.is_empty() {
        return out;
    }
    let num_global = similarities[active_slots[0]].len();
    if num_global == 0 {
        return out;
    }

    if !constrained || num_global == 1 {
        for &s in &active_slots {
            let best_k = (0..num_global)
                .max_by(|&a, &b| {
                    similarities[s][a]
                        .total_cmp(&similarities[s][b])
                        .then_with(|| b.cmp(&a))
                })
                .unwrap_or(0);
            out[s] = Some(best_k);
        }
        return out;
    }

    if active_slots.len() <= num_global {
        let sub_scores: Vec<Vec<f64>> = active_slots
            .iter()
            .map(|&s| similarities[s].clone())
            .collect();
        let matched = hungarian_max_assignment(&sub_scores);
        for (&slot, global_k) in active_slots.iter().zip(matched) {
            out[slot] = Some(global_k);
        }
        return out;
    }

    // Fewer global clusters than active local slots: match global clusters to
    // distinct local slots via transposed Hungarian, then assign leftover local
    // slot(s) via unconstrained argmax.
    let mut transposed = vec![vec![0.0_f64; active_slots.len()]; num_global];
    for (col_idx, &slot) in active_slots.iter().enumerate() {
        for g in 0..num_global {
            transposed[g][col_idx] = similarities[slot][g];
        }
    }
    let matched_slots = hungarian_max_assignment(&transposed);
    for (g, col_idx) in matched_slots.into_iter().enumerate() {
        out[active_slots[col_idx]] = Some(g);
    }
    for &s in &active_slots {
        if out[s].is_none() {
            let best_k = (0..num_global)
                .max_by(|&a, &b| {
                    similarities[s][a]
                        .total_cmp(&similarities[s][b])
                        .then_with(|| b.cmp(&a))
                })
                .unwrap_or(0);
            out[s] = Some(best_k);
        }
    }
    out
}

/// Hann-weighted overlap-add of per-window local soft probabilities and
/// instantaneous speaker counts onto a recording-wide global frame grid.
///
/// Returns `(global_probs, global_counts)` where:
/// - `global_probs[frame][k]` is the Hann-weighted average probability of global
///   speaker `k` at global frame `frame`.
/// - `global_counts[frame]` is the rounded instantaneous active speaker count
///   (capped at `max_simultaneous`).
pub fn overlap_add_global_posteriors(
    window_soft_probs: &[Vec<[f32; NUM_LOCAL_SPEAKERS]>],
    window_counts: &[Vec<f32>],
    window_assignments: &[[Option<usize>; NUM_LOCAL_SPEAKERS]],
    hop_frames: usize,
    num_global_speakers: usize,
    max_simultaneous: usize,
) -> (Vec<Vec<f64>>, Vec<usize>) {
    let num_windows = window_soft_probs.len();
    if num_windows == 0 || num_global_speakers == 0 {
        return (Vec::new(), Vec::new());
    }
    let win_len = window_soft_probs[0].len();
    if win_len == 0 {
        return (Vec::new(), Vec::new());
    }
    let total_frames = (num_windows - 1) * hop_frames + win_len;
    let hann = hann_weights(win_len);

    let mut prob_acc = vec![vec![0.0_f64; num_global_speakers]; total_frames];
    let mut prob_wsum = vec![0.0_f64; total_frames];
    let mut count_acc = vec![0.0_f64; total_frames];

    for (w, ((soft_win, count_win), assign)) in window_soft_probs
        .iter()
        .zip(window_counts.iter())
        .zip(window_assignments.iter())
        .enumerate()
    {
        let base = w * hop_frames;
        let frames_here = soft_win.len().min(count_win.len()).min(win_len);

        for f in 0..frames_here {
            let gf = base + f;
            let hw = hann[f];
            prob_wsum[gf] += hw;
            count_acc[gf] += hw * (count_win[f] as f64);

            // Map local speakers -> global speaker IDs (max if multiple slots
            // share a global ID under unconstrained overflow).
            let mut local_to_global = [0.0_f64; NUM_LOCAL_SPEAKERS];
            let mut mapped_ids = [None; NUM_LOCAL_SPEAKERS];
            for s in 0..NUM_LOCAL_SPEAKERS {
                if let Some(gk) = assign[s]
                    && gk < num_global_speakers
                {
                    let p = soft_win[f][s] as f64;
                    // Check if an earlier local slot already mapped to gk.
                    if let Some(prev_idx) = mapped_ids[..s].iter().position(|&id| id == Some(gk)) {
                        if p > local_to_global[prev_idx] {
                            local_to_global[prev_idx] = p;
                        }
                    } else {
                        mapped_ids[s] = Some(gk);
                        local_to_global[s] = p;
                    }
                }
            }
            for s in 0..NUM_LOCAL_SPEAKERS {
                if let Some(gk) = mapped_ids[s] {
                    prob_acc[gf][gk] += hw * local_to_global[s];
                }
            }
        }
    }

    let cap = max_simultaneous.min(num_global_speakers);
    let mut global_counts = vec![0usize; total_frames];
    for gf in 0..total_frames {
        let ws = prob_wsum[gf];
        if ws > 0.0 {
            for p in prob_acc[gf].iter_mut().take(num_global_speakers) {
                *p /= ws;
            }
            let c = (count_acc[gf] / ws).round().max(0.0) as usize;
            global_counts[gf] = c.min(cap);
        }
    }

    (prob_acc, global_counts)
}

/// Convert frame-level global speaker probabilities and instantaneous speaker
/// counts into contiguous [`SpeakerTurn`]s.
///
/// - When `exclusive == false`: activates the top `global_counts[f]` speakers
///   per frame (preserving overlapping speech).
/// - When `exclusive == true`: activates at most ONE dominant argmax speaker
///   per frame (`min(global_counts[f], 1)`), producing strictly non-overlapping
///   turns for clean ASR word alignment.
pub fn decode_turns_from_posteriors(
    global_probs: &[Vec<f64>],
    global_counts: &[usize],
    exclusive: bool,
    total_duration_s: f64,
    min_duration_on_s: f64,
    min_duration_off_s: f64,
) -> Vec<SpeakerTurn> {
    let total_frames = global_probs.len().min(global_counts.len());
    if total_frames == 0 || total_duration_s <= 0.0 {
        return Vec::new();
    }
    let num_speakers = global_probs[0].len();
    if num_speakers == 0 {
        return Vec::new();
    }

    // Build discrete activity matrix active[speaker][frame].
    let mut active = vec![vec![false; total_frames]; num_speakers];
    let mut ranked: Vec<usize> = (0..num_speakers).collect();

    for f in 0..total_frames {
        let count = if exclusive {
            global_counts[f].min(1)
        } else {
            global_counts[f].min(num_speakers)
        };
        if count == 0 {
            continue;
        }
        let probs = &global_probs[f];
        if count == 1 {
            let best_k = (0..num_speakers)
                .max_by(|&a, &b| probs[a].total_cmp(&probs[b]).then_with(|| b.cmp(&a)))
                .unwrap_or(0);
            if probs[best_k] > 0.0 {
                active[best_k][f] = true;
            }
        } else {
            ranked.sort_by(|&a, &b| probs[b].total_cmp(&probs[a]).then_with(|| a.cmp(&b)));
            for &k in ranked.iter().take(count) {
                if probs[k] > 0.0 {
                    active[k][f] = true;
                }
            }
        }
    }

    let sr = EXPECTED_SAMPLE_RATE as f64;
    let frame_start_s =
        |f: usize| -> f64 { ((FRAME_START + f * FRAME_SIZE) as f64 / sr).min(total_duration_s) };
    let frame_end_s = |f: usize| -> f64 {
        ((FRAME_START + (f + 1) * FRAME_SIZE) as f64 / sr).min(total_duration_s)
    };

    let mut turns = Vec::new();
    for (speaker_id, track) in active.iter().enumerate() {
        let mut raw_turns: Vec<(f64, f64)> = Vec::new();
        let mut in_turn = false;
        let mut start_f = 0usize;

        for (f, &is_on) in track.iter().enumerate() {
            if is_on && !in_turn {
                in_turn = true;
                start_f = f;
            } else if !is_on && in_turn {
                let s = frame_start_s(start_f);
                let e = frame_end_s(f - 1);
                if e > s {
                    raw_turns.push((s, e));
                }
                in_turn = false;
            }
        }
        if in_turn {
            let s = frame_start_s(start_f);
            let e = frame_end_s(total_frames - 1);
            if e > s {
                raw_turns.push((s, e));
            }
        }

        // Bridge short same-speaker silence gaps <= min_duration_off_s.
        let mut merged: Vec<(f64, f64)> = Vec::with_capacity(raw_turns.len());
        for (s, e) in raw_turns {
            if let Some(last) = merged.last_mut()
                && s - last.1 <= min_duration_off_s
                && !exclusive
            {
                last.1 = last.1.max(e);
            } else if let Some(last) = merged.last_mut()
                && s <= last.1
            {
                last.1 = last.1.max(e);
            } else {
                merged.push((s, e));
            }
        }

        for (s, e) in merged {
            if e - s >= min_duration_on_s && e > s {
                turns.push(SpeakerTurn {
                    speaker_id,
                    start: s,
                    end: e,
                });
            }
        }
    }

    turns.sort_by(|a, b| {
        a.start
            .total_cmp(&b.start)
            .then_with(|| a.end.total_cmp(&b.end))
            .then_with(|| a.speaker_id.cmp(&b.speaker_id))
    });
    turns
}

/// Deterministic speaker ID renumbering ordered by first chronological
/// appearance in `turns`, applied consistently across `turns`,
/// `exclusive_turns`, and `speaker_embeddings`.
fn canonicalize_speaker_ids(
    turns: &mut [SpeakerTurn],
    exclusive_turns: &mut [SpeakerTurn],
    speaker_embeddings: &[Vec<f32>],
) -> (usize, Vec<Vec<f32>>) {
    let mut remap: HashMap<usize, usize> = HashMap::new();
    let mut next_id = 0usize;
    for t in turns.iter() {
        remap.entry(t.speaker_id).or_insert_with(|| {
            let id = next_id;
            next_id += 1;
            id
        });
    }
    for t in exclusive_turns.iter() {
        remap.entry(t.speaker_id).or_insert_with(|| {
            let id = next_id;
            next_id += 1;
            id
        });
    }
    for t in turns.iter_mut() {
        if let Some(&new_id) = remap.get(&t.speaker_id) {
            t.speaker_id = new_id;
        }
    }
    for t in exclusive_turns.iter_mut() {
        if let Some(&new_id) = remap.get(&t.speaker_id) {
            t.speaker_id = new_id;
        }
    }

    let mut ordered_embs = vec![Vec::new(); next_id];
    for (&old_id, &new_id) in &remap {
        if let Some(emb) = speaker_embeddings.get(old_id) {
            ordered_embs[new_id] = emb.clone();
        }
    }

    (next_id, ordered_embs)
}

// ---------------------------------------------------------------------------
// Community1Diarizer (End-to-End 3-Stage Pipeline)
// ---------------------------------------------------------------------------

/// `pyannote/speaker-diarization-community-1` speaker diarization engine.
///
/// Runs entirely locally on CPU via `ort = "=2.0.0-rc.15"` with shared
/// [`PrepackedWeights`] worker pools, pure-Rust PLDA + VBx HMM clustering
/// ([`crate::vbx`]), and Dual Output (`turns` + `exclusive_turns`).
pub struct Community1Diarizer {
    paths: Community1ModelPaths,
    config: Community1Config,
}

/// Stage 2 embedding output: per-window local-slot embeddings and whether each
/// slot met `min_clean_frames` (non-overlap speech).
type EmbeddingStageOutput = (
    Vec<[Option<Vec<f32>>; NUM_LOCAL_SPEAKERS]>,
    Vec<[bool; NUM_LOCAL_SPEAKERS]>,
);

/// Per-window Stage 1 output.
struct WindowSegmentation {
    soft_probs: Vec<[f32; NUM_LOCAL_SPEAKERS]>,
    full_masks: [Vec<f32>; NUM_LOCAL_SPEAKERS],
    clean_masks: [Vec<f32>; NUM_LOCAL_SPEAKERS],
    active_frames: [usize; NUM_LOCAL_SPEAKERS],
    clean_frames: [usize; NUM_LOCAL_SPEAKERS],
    counts: Vec<f32>,
}

/// Zero-copy view over caller-supplied 16 kHz mono samples (`i16` or `f32`),
/// avoiding full-recording `f32 -> i16 -> f32` round-trip allocations.
#[derive(Copy, Clone)]
enum Community1Audio<'a> {
    I16(&'a [i16]),
    F32(&'a [f32]),
}

impl<'a> Community1Audio<'a> {
    fn len(&self) -> usize {
        match self {
            Self::I16(s) => s.len(),
            Self::F32(s) => s.len(),
        }
    }

    fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Fill `dst` (length `WINDOW_SAMPLES`) with normalized `[-1.0, 1.0]` `f32`
    /// samples starting at `start_sample`, zero-padding any tail.
    fn fill_window_f32(&self, start_sample: usize, dst: &mut [f32], use_kaldi_convert: bool) {
        let end_sample = (start_sample + dst.len()).min(self.len());
        let actual_len = end_sample.saturating_sub(start_sample);
        match self {
            Self::I16(samples) => {
                if use_kaldi_convert {
                    knf_rs::convert_integer_to_float_audio(
                        &samples[start_sample..end_sample],
                        &mut dst[..actual_len],
                    );
                } else {
                    for (d, &src) in dst[..actual_len]
                        .iter_mut()
                        .zip(&samples[start_sample..end_sample])
                    {
                        *d = src as f32 / 32768.0;
                    }
                }
            }
            Self::F32(samples) => {
                for (d, &src) in dst[..actual_len]
                    .iter_mut()
                    .zip(&samples[start_sample..end_sample])
                {
                    *d = if src.is_finite() {
                        src.clamp(-1.0, 1.0)
                    } else {
                        0.0
                    };
                }
            }
        }
        dst[actual_len..].fill(0.0);
    }
}

/// Stage 2 embedding task grouped per active window so each worker computes
/// `knf_rs::compute_fbank` on demand and shares that fbank across the 1..=3
/// active local speakers in the window before immediately zeroizing/dropping it.
struct WindowEmbeddingTask {
    window_idx: usize,
    start_sample: usize,
    /// `(local_speaker_slot, mask_weights)` pairs for active speakers in this window.
    slots: Vec<(usize, Vec<f32>)>,
}

/// Pack active window tasks into batches whose total mask count stays bounded
/// by `emb_batch_size` (or a single window's `1..=3` masks if `emb_batch_size < 3`),
/// keeping peak per-worker fbank RAM around ~1-2 MB instead of buffering all
/// recording windows upfront.
fn pack_window_embedding_batches(
    tasks: &[WindowEmbeddingTask],
    emb_batch_size: usize,
) -> Vec<Vec<usize>> {
    let batch_cap = emb_batch_size.max(1);
    let mut batches: Vec<Vec<usize>> = Vec::new();
    let mut current: Vec<usize> = Vec::new();
    let mut current_masks = 0usize;

    for (task_idx, task) in tasks.iter().enumerate() {
        let task_masks = task.slots.len();
        if !current.is_empty() && current_masks + task_masks > batch_cap {
            batches.push(std::mem::take(&mut current));
            current_masks = 0;
        }
        current.push(task_idx);
        current_masks += task_masks;
    }
    if !current.is_empty() {
        batches.push(current);
    }
    batches
}

impl Community1Diarizer {
    /// Construct a new diarizer with model artifact paths and default
    /// `pyannote/community-1` configuration.
    pub fn new(paths: Community1ModelPaths) -> Self {
        Self {
            paths,
            config: Community1Config::default(),
        }
    }

    /// Construct a new diarizer with explicit [`Community1Config`].
    pub fn with_config(paths: Community1ModelPaths, config: Community1Config) -> Self {
        Self { paths, config }
    }

    /// Run full `pyannote/community-1` diarization on 16 kHz mono `i16` audio
    /// without cancellation.
    pub fn diarize(&self, samples_i16: &[i16], sample_rate: u32) -> AppResult<Community1Output> {
        self.diarize_cancellable(samples_i16, sample_rate, None)
    }

    /// Run full `pyannote/community-1` diarization on 16 kHz mono `i16` audio
    /// with cooperative cancellation support via [`CancellationToken`].
    pub fn diarize_cancellable(
        &self,
        samples_i16: &[i16],
        sample_rate: u32,
        cancel: Option<&CancellationToken>,
    ) -> AppResult<Community1Output> {
        self.diarize_audio_cancellable(Community1Audio::I16(samples_i16), sample_rate, cancel)
    }

    /// Zero-copy variant of [`Self::diarize_cancellable`] accepting 16 kHz mono
    /// `f32` PCM (`[-1.0, 1.0]`), eliminating full-recording `f32 -> i16`
    /// allocations when callers already hold 16 kHz `f32` audio.
    pub fn diarize_f32_cancellable(
        &self,
        samples_f32: &[f32],
        sample_rate: u32,
        cancel: Option<&CancellationToken>,
    ) -> AppResult<Community1Output> {
        self.diarize_audio_cancellable(Community1Audio::F32(samples_f32), sample_rate, cancel)
    }

    fn diarize_audio_cancellable(
        &self,
        audio: Community1Audio<'_>,
        sample_rate: u32,
        cancel: Option<&CancellationToken>,
    ) -> AppResult<Community1Output> {
        // First statement by design: re-arm process exit guard on every exit path.
        let _exit_rearm = ExitRearmOnDrop;

        if sample_rate != EXPECTED_SAMPLE_RATE {
            return Err(AppError::stt_provider(format!(
                "Community-1 diarization requires {EXPECTED_SAMPLE_RATE} Hz audio, got {sample_rate} Hz"
            )));
        }
        if let (Some(min_s), Some(max_s)) = (self.config.min_speakers, self.config.max_speakers)
            && min_s > max_s
            && max_s > 0
        {
            return Err(AppError::stt_provider(format!(
                "Invalid speaker bounds: min_speakers ({min_s}) > max_speakers ({max_s})"
            )));
        }
        if audio.is_empty() {
            return Ok(Community1Output {
                turns: Vec::new(),
                exclusive_turns: Vec::new(),
                num_speakers: 0,
                speaker_embeddings: Vec::new(),
            });
        }
        if cancel.is_some_and(CancellationToken::is_cancelled) {
            return Err(AppError::Cancelled);
        }

        let hop_frames = compute_hop_frames(self.config.hop_duration_s)?;
        let window_starts = compute_window_starts(audio.len(), hop_frames);
        let total_duration_s = audio.len() as f64 / EXPECTED_SAMPLE_RATE as f64;

        info!(
            samples = audio.len(),
            windows = window_starts.len(),
            hop_frames,
            workers = self.config.num_workers,
            "Starting community-1 speaker diarization"
        );

        // Load PLDA parameters early so missing/corrupt .npz fails fast before GPU/CPU inference.
        let plda_model =
            PldaModel::from_npz_files(&self.paths.xvec_transform_path, &self.paths.plda_path)?;

        // Stage 1: Batched powerset segmentation across PrepackedWeights worker pool.
        let seg_windows = self.run_segmentation_stage(audio, &window_starts, cancel)?;
        let any_speech = seg_windows
            .iter()
            .any(|w| w.active_frames.iter().any(|&c| c > 0));
        if !any_speech {
            info!(
                windows = window_starts.len(),
                "Community-1 detected no speech"
            );
            return Ok(Community1Output {
                turns: Vec::new(),
                exclusive_turns: Vec::new(),
                num_speakers: 0,
                speaker_embeddings: Vec::new(),
            });
        }

        // Stage 2: Multi-mask WeSpeaker ResNet34-LM embedding extraction.
        let (slot_embeddings, slot_is_clean) =
            self.run_embedding_stage(audio, &window_starts, &seg_windows, cancel)?;

        if cancel.is_some_and(CancellationToken::is_cancelled) {
            return Err(AppError::Cancelled);
        }

        // Stage 3: AHC -> PLDA -> VBx -> Hungarian cannot-link -> Hann overlap-add -> Dual Output.
        let output = self.run_clustering_and_reconstruction(
            &plda_model,
            &seg_windows,
            &slot_embeddings,
            &slot_is_clean,
            hop_frames,
            total_duration_s,
        )?;

        info!(
            windows = window_starts.len(),
            turns = output.turns.len(),
            exclusive_turns = output.exclusive_turns.len(),
            speakers = output.num_speakers,
            "Community-1 speaker diarization complete"
        );
        Ok(output)
    }

    /// Stage 1: Run `segmentation_model.onnx` over 10 s sliding windows in
    /// batches of `seg_batch_size` across the shared `PrepackedWeights` pool.
    fn run_segmentation_stage(
        &self,
        audio: Community1Audio<'_>,
        window_starts: &[usize],
        cancel: Option<&CancellationToken>,
    ) -> AppResult<Vec<WindowSegmentation>> {
        let pool = get_or_build_session_pool(
            &self.paths.segmentation_path,
            self.config.num_workers,
            GraphOptimizationLevel::Level3,
            self.config.session_idle_ttl,
        )?;

        let batch_size = self.config.seg_batch_size.max(1);
        let batches: Vec<(usize, &[usize])> = window_starts
            .chunks(batch_size)
            .enumerate()
            .map(|(b_idx, slice)| (b_idx * batch_size, slice))
            .collect();

        let next_batch = std::sync::atomic::AtomicUsize::new(0);
        let results: Mutex<Vec<Option<WindowSegmentation>>> =
            Mutex::new((0..window_starts.len()).map(|_| None).collect());
        let first_err: Mutex<Option<AppError>> = Mutex::new(None);

        let worker_count = pool.workers.len().min(batches.len().max(1));

        let panic_err: Option<AppError> = std::thread::scope(|scope| {
            let mut handles = Vec::with_capacity(worker_count);
            for worker_idx in 0..worker_count {
                let pool_ref = &pool;
                let batches_ref = &batches;
                let next_batch_ref = &next_batch;
                let results_ref = &results;
                let first_err_ref = &first_err;

                handles.push(scope.spawn(move || {
                    let mut session = pool_ref.workers[worker_idx]
                        .lock()
                        .unwrap_or_else(|p| p.into_inner());
                    let mut batch_buf: Zeroizing<Vec<f32>> = Zeroizing::new(Vec::new());

                    loop {
                        if cancel.is_some_and(CancellationToken::is_cancelled) {
                            let mut err_slot =
                                first_err_ref.lock().unwrap_or_else(|p| p.into_inner());
                            if err_slot.is_none() {
                                *err_slot = Some(AppError::Cancelled);
                            }
                            break;
                        }
                        if first_err_ref
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .is_some()
                        {
                            break;
                        }

                        let idx = next_batch_ref.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        if idx >= batches_ref.len() {
                            break;
                        }
                        let (base_win, starts_slice) = batches_ref[idx];
                        let b = starts_slice.len();
                        batch_buf.resize(b * WINDOW_SAMPLES, 0.0_f32);

                        for (bi, &start_sample) in starts_slice.iter().enumerate() {
                            let dst_off = bi * WINDOW_SAMPLES;
                            audio.fill_window_f32(
                                start_sample,
                                &mut batch_buf[dst_off..dst_off + WINDOW_SAMPLES],
                                false,
                            );
                        }

                        let batch_res = run_segmentation_batch(&mut session, &batch_buf, b);
                        match batch_res {
                            Ok(decoded_windows) => {
                                let mut out_guard =
                                    results_ref.lock().unwrap_or_else(|p| p.into_inner());
                                for (offset, seg) in decoded_windows.into_iter().enumerate() {
                                    out_guard[base_win + offset] = Some(seg);
                                }
                            }
                            Err(e) => {
                                let mut err_slot =
                                    first_err_ref.lock().unwrap_or_else(|p| p.into_inner());
                                if err_slot.is_none() {
                                    *err_slot = Some(e);
                                }
                                break;
                            }
                        }
                    }
                }));
            }

            let mut first_panic: Option<AppError> = None;
            for handle in handles {
                if handle.join().is_err() && first_panic.is_none() {
                    first_panic = Some(AppError::stt_provider(
                        "Community-1 segmentation worker thread panicked".to_string(),
                    ));
                }
            }
            first_panic
        });

        if let Some(err) = first_err.into_inner().unwrap_or_else(|p| p.into_inner()) {
            return Err(err);
        }
        if let Some(err) = panic_err {
            return Err(err);
        }

        let slots = results.into_inner().unwrap_or_else(|p| p.into_inner());
        slots
            .into_iter()
            .enumerate()
            .map(|(i, opt)| {
                opt.ok_or_else(|| {
                    AppError::stt_provider(format!("Missing segmentation result for window {i}"))
                })
            })
            .collect()
    }

    /// Stage 2: Extract multi-mask `WeSpeaker ResNet34-LM` embeddings across
    /// the shared `PrepackedWeights` worker pool, computing Kaldi Mel filterbanks
    /// on demand inside each worker thread (~1–2 MB peak RAM instead of ~1 GB).
    fn run_embedding_stage(
        &self,
        audio: Community1Audio<'_>,
        window_starts: &[usize],
        seg_windows: &[WindowSegmentation],
        cancel: Option<&CancellationToken>,
    ) -> AppResult<EmbeddingStageOutput> {
        let mut tasks: Vec<WindowEmbeddingTask> = Vec::new();
        let mut slot_is_clean = vec![[false; NUM_LOCAL_SPEAKERS]; seg_windows.len()];
        let mut total_jobs = 0usize;
        let mut clean_jobs = 0usize;

        for (w_idx, (&start_sample, seg)) in
            window_starts.iter().zip(seg_windows.iter()).enumerate()
        {
            if cancel.is_some_and(CancellationToken::is_cancelled) {
                return Err(AppError::Cancelled);
            }
            if seg.active_frames.iter().all(|&c| c == 0) {
                continue;
            }

            let mut slots = Vec::with_capacity(NUM_LOCAL_SPEAKERS);
            for s in 0..NUM_LOCAL_SPEAKERS {
                if seg.active_frames[s] == 0 {
                    continue;
                }
                let use_clean = seg.clean_frames[s] >= self.config.min_clean_frames;
                slot_is_clean[w_idx][s] = use_clean;
                let mask = if use_clean {
                    seg.clean_masks[s].clone()
                } else {
                    seg.full_masks[s].clone()
                };
                total_jobs += 1;
                if use_clean {
                    clean_jobs += 1;
                }
                slots.push((s, mask));
            }
            if !slots.is_empty() {
                tasks.push(WindowEmbeddingTask {
                    window_idx: w_idx,
                    start_sample,
                    slots,
                });
            }
        }

        let mut slot_embeddings: Vec<[Option<Vec<f32>>; NUM_LOCAL_SPEAKERS]> =
            (0..seg_windows.len()).map(|_| [None, None, None]).collect();
        if tasks.is_empty() {
            return Ok((slot_embeddings, slot_is_clean));
        }

        debug!(
            active_windows = tasks.len(),
            embedding_jobs = total_jobs,
            clean_jobs,
            "Prepared on-demand multi-mask embedding jobs"
        );

        let pool = get_or_build_session_pool(
            &self.paths.embedding_path,
            self.config.num_workers,
            GraphOptimizationLevel::Level3,
            self.config.session_idle_ttl,
        )?;

        let batches = pack_window_embedding_batches(&tasks, self.config.emb_batch_size);

        let next_batch = std::sync::atomic::AtomicUsize::new(0);
        let outputs: Mutex<Vec<[Option<Vec<f32>>; NUM_LOCAL_SPEAKERS]>> =
            Mutex::new((0..seg_windows.len()).map(|_| [None, None, None]).collect());
        let first_err: Mutex<Option<AppError>> = Mutex::new(None);
        let worker_count = pool.workers.len().min(batches.len().max(1));

        let panic_err: Option<AppError> = std::thread::scope(|scope| {
            let mut handles = Vec::with_capacity(worker_count);
            for worker_idx in 0..worker_count {
                let pool_ref = &pool;
                let batches_ref = &batches;
                let tasks_ref = &tasks;
                let next_batch_ref = &next_batch;
                let outputs_ref = &outputs;
                let first_err_ref = &first_err;

                handles.push(scope.spawn(move || {
                    let mut session = pool_ref.workers[worker_idx]
                        .lock()
                        .unwrap_or_else(|p| p.into_inner());
                    let mut window_f32: Zeroizing<Vec<f32>> =
                        Zeroizing::new(vec![0.0_f32; WINDOW_SAMPLES]);

                    loop {
                        if cancel.is_some_and(CancellationToken::is_cancelled) {
                            let mut err_slot =
                                first_err_ref.lock().unwrap_or_else(|p| p.into_inner());
                            if err_slot.is_none() {
                                *err_slot = Some(AppError::Cancelled);
                            }
                            break;
                        }
                        if first_err_ref
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .is_some()
                        {
                            break;
                        }

                        let b_idx =
                            next_batch_ref.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        if b_idx >= batches_ref.len() {
                            break;
                        }
                        let task_indices = &batches_ref[b_idx];
                        let res = run_window_embedding_batch(
                            &mut session,
                            audio,
                            task_indices,
                            tasks_ref,
                            &mut window_f32,
                        );
                        match res {
                            Ok(embs) => {
                                let mut guard =
                                    outputs_ref.lock().unwrap_or_else(|p| p.into_inner());
                                for ((win_idx, local_spk), emb) in embs {
                                    guard[win_idx][local_spk] = Some(emb);
                                }
                            }
                            Err(e) => {
                                let mut err_slot =
                                    first_err_ref.lock().unwrap_or_else(|p| p.into_inner());
                                if err_slot.is_none() {
                                    *err_slot = Some(e);
                                }
                                break;
                            }
                        }
                    }
                }));
            }

            let mut first_panic: Option<AppError> = None;
            for handle in handles {
                if handle.join().is_err() && first_panic.is_none() {
                    first_panic = Some(AppError::stt_provider(
                        "Community-1 embedding worker thread panicked".to_string(),
                    ));
                }
            }
            first_panic
        });

        if let Some(err) = first_err.into_inner().unwrap_or_else(|p| p.into_inner()) {
            return Err(err);
        }
        if let Some(err) = panic_err {
            return Err(err);
        }

        let resolved = outputs.into_inner().unwrap_or_else(|p| p.into_inner());
        for task in &tasks {
            for &(local_spk, _) in &task.slots {
                if resolved[task.window_idx][local_spk].is_none() {
                    return Err(AppError::stt_provider(
                        "Missing community-1 embedding output".to_string(),
                    ));
                }
            }
        }
        slot_embeddings = resolved;

        Ok((slot_embeddings, slot_is_clean))
    }

    /// Stage 3: AHC → PLDA → VBx clustering → Hungarian window assignment →
    /// Hann-weighted overlap-add → Dual Output (`turns` + `exclusive_turns`).
    fn run_clustering_and_reconstruction(
        &self,
        plda_model: &PldaModel,
        seg_windows: &[WindowSegmentation],
        slot_embeddings: &[[Option<Vec<f32>>; NUM_LOCAL_SPEAKERS]],
        slot_is_clean: &[[bool; NUM_LOCAL_SPEAKERS]],
        hop_frames: usize,
        total_duration_s: f64,
    ) -> AppResult<Community1Output> {
        // Collect clean training embeddings; fall back to all active embeddings if none are clean.
        let mut train_embs: Vec<Vec<f32>> = Vec::new();
        for (w, slots) in slot_embeddings.iter().enumerate() {
            for s in 0..NUM_LOCAL_SPEAKERS {
                if slot_is_clean[w][s]
                    && let Some(emb) = &slots[s]
                    && emb.iter().any(|&v| v != 0.0)
                {
                    train_embs.push(emb.clone());
                }
            }
        }
        if train_embs.is_empty() {
            for slots in slot_embeddings {
                for emb in slots.iter().flatten() {
                    if emb.iter().any(|&v| v != 0.0) {
                        train_embs.push(emb.clone());
                    }
                }
            }
        }

        // Compute global speaker centroids and whether constrained assignment is enabled.
        let (centroids, constrained_assignment): (Vec<Vec<f32>>, bool) = if train_embs.is_empty() {
            return Ok(Community1Output {
                turns: Vec::new(),
                exclusive_turns: Vec::new(),
                num_speakers: 0,
                speaker_embeddings: Vec::new(),
            });
        } else if train_embs.len() < 2 {
            let norm = l2_normalize_f32(&train_embs[0])?;
            (vec![norm], true)
        } else {
            let train_f64: Vec<Vec<f64>> = train_embs
                .iter()
                .map(|e| e.iter().map(|&v| v as f64).collect())
                .collect();

            let ahc_labels = ahc_cluster(&train_f64, self.config.ahc_threshold)?;
            let init_gamma = ahc_labels_to_soft_posteriors(&ahc_labels, DEFAULT_INIT_SMOOTHING);
            let plda_features = plda_model.transform(&train_f64)?;

            let vbx_cfg = VbxConfig {
                fa: self.config.vbx_fa,
                fb: self.config.vbx_fb,
                loop_p: self.config.vbx_loop_p,
                max_iters: self.config.vbx_max_iters,
                min_speakers: self.config.min_speakers,
                max_speakers: self.config.max_speakers,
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
                // Responsibility-weighted centroids matching pyannote's
                // `W.T @ train_embeddings / W.sum(0)`.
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
                        centroids.push(l2_normalize_f32(&mean_f32)?);
                    }
                }
            }
            if centroids.is_empty() {
                // Hard-assignment mean centroids (also used when min/max_speakers forced K).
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
                        let mean_f32: Vec<f32> =
                            sums[cid].iter().map(|&v| (v * inv) as f32).collect();
                        centroids.push(l2_normalize_f32(&mean_f32)?);
                    }
                }
            }

            // Mirror pyannote's VBxClustering: disable cannot-link only when
            // min/max constraints forced a different cluster count.
            (centroids, !was_forced)
        };

        let num_global = centroids.len();
        if num_global == 0 {
            return Ok(Community1Output {
                turns: Vec::new(),
                exclusive_turns: Vec::new(),
                num_speakers: 0,
                speaker_embeddings: Vec::new(),
            });
        }

        // Per-window Hungarian assignment with cannot-link constraints.
        let mut window_assignments: Vec<[Option<usize>; NUM_LOCAL_SPEAKERS]> =
            Vec::with_capacity(seg_windows.len());
        for slots in slot_embeddings {
            let mut active = [false; NUM_LOCAL_SPEAKERS];
            let mut sims: [Vec<f64>; NUM_LOCAL_SPEAKERS] = [
                vec![f64::NEG_INFINITY; num_global],
                vec![f64::NEG_INFINITY; num_global],
                vec![f64::NEG_INFINITY; num_global],
            ];
            for s in 0..NUM_LOCAL_SPEAKERS {
                if let Some(emb) = &slots[s] {
                    active[s] = true;
                    for (k, cent) in centroids.iter().enumerate() {
                        sims[s][k] = cosine_similarity_f32(emb, cent);
                    }
                }
            }
            window_assignments.push(hungarian_assign_window(
                &sims,
                active,
                constrained_assignment,
            ));
        }

        let soft_wins: Vec<Vec<[f32; NUM_LOCAL_SPEAKERS]>> =
            seg_windows.iter().map(|w| w.soft_probs.clone()).collect();
        let count_wins: Vec<Vec<f32>> = seg_windows.iter().map(|w| w.counts.clone()).collect();
        let max_sim = self
            .config
            .max_speakers
            .filter(|&m| m > 0)
            .map_or(num_global, |m| m.min(num_global));

        let (global_probs, global_counts) = overlap_add_global_posteriors(
            &soft_wins,
            &count_wins,
            &window_assignments,
            hop_frames,
            num_global,
            max_sim,
        );

        let mut turns = decode_turns_from_posteriors(
            &global_probs,
            &global_counts,
            false,
            total_duration_s,
            self.config.min_duration_on_s,
            self.config.min_duration_off_s,
        );
        let mut exclusive_turns = decode_turns_from_posteriors(
            &global_probs,
            &global_counts,
            true,
            total_duration_s,
            self.config.min_duration_on_s,
            self.config.min_duration_off_s,
        );

        let (num_speakers, speaker_embeddings) =
            canonicalize_speaker_ids(&mut turns, &mut exclusive_turns, &centroids);

        Ok(Community1Output {
            turns,
            exclusive_turns,
            num_speakers,
            speaker_embeddings,
        })
    }
}

// ---------------------------------------------------------------------------
// ONNX Batch Runners
// ---------------------------------------------------------------------------

fn run_segmentation_batch(
    session: &mut Session,
    batch_audio: &[f32],
    batch_size: usize,
) -> AppResult<Vec<WindowSegmentation>> {
    let input = TensorRef::from_array_view((
        [batch_size, 1_usize, WINDOW_SAMPLES],
        &batch_audio[..batch_size * WINDOW_SAMPLES],
    ))
    .map_err(|e| {
        AppError::stt_provider(format!(
            "Failed to construct community-1 segmentation input tensor: {e}"
        ))
    })?;

    let outputs = session
        .run(ort::inputs!["input_values" => input])
        .map_err(|e| {
            AppError::stt_provider(format!("Community-1 segmentation inference failed: {e}"))
        })?;

    let output = outputs
        .get("logits")
        .or_else(|| (outputs.len() > 0).then(|| &outputs[0]))
        .ok_or_else(|| {
            AppError::stt_provider("Community-1 segmentation model returned no outputs".to_string())
        })?;
    let (shape, data) = output.try_extract_tensor::<f32>().map_err(|e| {
        AppError::stt_provider(format!(
            "Failed to extract community-1 segmentation logits: {e}"
        ))
    })?;

    if shape.len() != 3 || shape.iter().any(|&d| d < 0) {
        return Err(AppError::stt_provider(format!(
            "Unexpected community-1 segmentation output rank/shape: {shape:?}"
        )));
    }
    let dims: Vec<usize> = shape.iter().map(|&d| d as usize).collect();
    if dims[0] != batch_size || dims[1] != SEGMENTATION_FRAMES || dims[2] != SEGMENTATION_CHANNELS {
        return Err(AppError::stt_provider(format!(
            "Unexpected community-1 segmentation output shape {dims:?} (expected [{batch_size}, {SEGMENTATION_FRAMES}, {SEGMENTATION_CHANNELS}])"
        )));
    }

    let view = ArrayViewD::<f32>::from_shape(IxDyn(&dims), data).map_err(|e| {
        AppError::stt_provider(format!("Failed to reshape segmentation output: {e}"))
    })?;

    let mut out = Vec::with_capacity(batch_size);
    for b in 0..batch_size {
        let mut soft_probs = Vec::with_capacity(SEGMENTATION_FRAMES);
        let mut full_masks = [
            Vec::with_capacity(SEGMENTATION_FRAMES),
            Vec::with_capacity(SEGMENTATION_FRAMES),
            Vec::with_capacity(SEGMENTATION_FRAMES),
        ];
        let mut clean_masks = [
            Vec::with_capacity(SEGMENTATION_FRAMES),
            Vec::with_capacity(SEGMENTATION_FRAMES),
            Vec::with_capacity(SEGMENTATION_FRAMES),
        ];
        let mut active_frames = [0usize; NUM_LOCAL_SPEAKERS];
        let mut clean_frames = [0usize; NUM_LOCAL_SPEAKERS];
        let mut counts = Vec::with_capacity(SEGMENTATION_FRAMES);

        for f in 0..SEGMENTATION_FRAMES {
            let mut logits = [0.0_f32; SEGMENTATION_CHANNELS];
            for c in 0..SEGMENTATION_CHANNELS {
                logits[c] = view[[b, f, c]];
            }
            let (probs, hard_mask, exp_count) = powerset_log_probs_to_speaker_probs(&logits);
            let active_cnt = hard_mask.iter().filter(|&&a| a).count();
            soft_probs.push(probs);
            counts.push(exp_count);

            for s in 0..NUM_LOCAL_SPEAKERS {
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

        out.push(WindowSegmentation {
            soft_probs,
            full_masks,
            clean_masks,
            active_frames,
            clean_frames,
            counts,
        });
    }

    Ok(out)
}

type WindowEmbeddingBatchOutput = Vec<((usize, usize), Vec<f32>)>;

/// Compute 80-dim Kaldi Mel filterbanks on demand for the 1..=4 windows in
/// `task_indices`, run batched `WeSpeaker ResNet34-LM` inference, and zeroize
/// all audio-derived filterbank buffers before returning.
fn run_window_embedding_batch(
    session: &mut Session,
    audio: Community1Audio<'_>,
    task_indices: &[usize],
    tasks: &[WindowEmbeddingTask],
    window_f32: &mut Zeroizing<Vec<f32>>,
) -> AppResult<WindowEmbeddingBatchOutput> {
    let total_masks: usize = task_indices.iter().map(|&i| tasks[i].slots.len()).sum();
    if total_masks == 0 {
        return Ok(Vec::new());
    }

    let mask_frames = tasks[task_indices[0]].slots[0].1.len();
    let mut fbank_frames: Option<usize> = None;
    let mut feat_batch: Zeroizing<Vec<f32>> = Zeroizing::new(Vec::new());
    let mut weight_batch: Vec<f32> = Vec::with_capacity(total_masks * mask_frames);
    let mut targets: Vec<(usize, usize)> = Vec::with_capacity(total_masks);

    for &t_idx in task_indices {
        let task = &tasks[t_idx];
        audio.fill_window_f32(task.start_sample, window_f32.as_mut_slice(), true);
        let fbank = knf_rs::compute_fbank(window_f32.as_slice())
            .map_err(|e| AppError::stt_provider(format!("Community-1 fbank failed: {e}")))?;
        window_f32.as_mut_slice().zeroize();

        let shape = fbank.shape();
        if shape.len() != 2 || shape[0] == 0 || shape[1] != 80 {
            return Err(AppError::stt_provider(format!(
                "Unexpected community-1 fbank shape: {shape:?} (expected [frames, 80])"
            )));
        }
        let ff = shape[0];
        if let Some(expected_ff) = fbank_frames {
            if ff != expected_ff {
                return Err(AppError::stt_provider(
                    "Inconsistent fbank frame count in community-1 embedding batch".to_string(),
                ));
            }
        } else {
            fbank_frames = Some(ff);
            feat_batch.reserve(total_masks * ff * 80);
        }
        let fbank_data = Zeroizing::new(fbank.into_raw_vec_and_offset().0);

        for (local_spk, mask) in &task.slots {
            if mask.len() != mask_frames {
                return Err(AppError::stt_provider(
                    "Inconsistent mask length in community-1 embedding batch".to_string(),
                ));
            }
            feat_batch.extend_from_slice(fbank_data.as_slice());
            weight_batch.extend_from_slice(mask);
            targets.push((task.window_idx, *local_spk));
        }
    }

    let b = targets.len();
    let ff = fbank_frames.unwrap_or(0);
    let feats_tensor = TensorRef::from_array_view(([b, ff, 80_usize], feat_batch.as_slice()))
        .map_err(|e| {
            AppError::stt_provider(format!(
                "Failed to create community-1 embedding input_features tensor: {e}"
            ))
        })?;
    let weights_tensor = Tensor::from_array(([b, mask_frames], weight_batch.into_boxed_slice()))
        .map_err(|e| {
            AppError::stt_provider(format!(
                "Failed to create community-1 embedding weights tensor: {e}"
            ))
        })?;

    let outputs = session
        .run(ort::inputs![
            "input_features" => feats_tensor,
            "weights" => weights_tensor
        ])
        .map_err(|e| {
            AppError::stt_provider(format!("Community-1 embedding inference failed: {e}"))
        })?;

    let emb_out = outputs
        .get("embeddings")
        .or_else(|| (outputs.len() > 0).then(|| &outputs[0]))
        .ok_or_else(|| {
            AppError::stt_provider("Community-1 embedding model returned no outputs".to_string())
        })?;
    let (shape, data) = emb_out.try_extract_tensor::<f32>().map_err(|e| {
        AppError::stt_provider(format!("Failed to extract community-1 embeddings: {e}"))
    })?;

    if shape.len() != 2 || shape[0] as usize != b || shape[1] <= 0 {
        return Err(AppError::stt_provider(format!(
            "Unexpected community-1 embedding output shape: {shape:?} (expected [{b}, {EMBEDDING_DIM}])"
        )));
    }
    let emb_dim = shape[1] as usize;
    let mut results = Vec::with_capacity(b);
    for (i, target) in targets.into_iter().enumerate() {
        let slice = &data[i * emb_dim..(i + 1) * emb_dim];
        if slice.iter().any(|v| !v.is_finite()) {
            return Err(AppError::stt_provider(
                "Community-1 embedding model produced non-finite values".to_string(),
            ));
        }
        results.push((target, slice.to_vec()));
    }
    Ok(results)
}

// ---------------------------------------------------------------------------
// Unit tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn powerset_to_multilabel_decodes_single_and_overlap_classes() {
        // Strong single speaker S1 (class 2)
        let mut logits = [-20.0_f32; SEGMENTATION_CHANNELS];
        logits[2] = 0.0;
        let (probs, mask, count) = powerset_log_probs_to_speaker_probs(&logits);
        assert!(probs[0] < 1e-4);
        assert!(probs[1] > 0.999);
        assert!(probs[2] < 1e-4);
        assert_eq!(mask, [false, true, false]);
        assert!((count - 1.0).abs() < 1e-3);

        // Overlap {S0, S2} (class 5)
        let mut overlap = [-20.0_f32; SEGMENTATION_CHANNELS];
        overlap[5] = 0.0;
        let (probs, mask, count) = powerset_log_probs_to_speaker_probs(&overlap);
        assert!(probs[0] > 0.999);
        assert!(probs[1] < 1e-4);
        assert!(probs[2] > 0.999);
        assert_eq!(mask, [true, false, true]);
        assert!((count - 2.0).abs() < 1e-3);

        // Soft 50/50 split between {S0} (1) and {S0, S1} (4):
        // P(S0) = 1.0, P(S1) = 0.5, P(S2) = 0.0, expected count = 1.5
        let mut split = [-30.0_f32; SEGMENTATION_CHANNELS];
        split[1] = 0.0;
        split[4] = 0.0;
        let (probs, _, count) = powerset_log_probs_to_speaker_probs(&split);
        assert!((probs[0] - 1.0).abs() < 1e-4);
        assert!((probs[1] - 0.5).abs() < 1e-4);
        assert!(probs[2] < 1e-4);
        assert!((count - 1.5).abs() < 1e-4);

        // Non-finite guard produces clean zeros instead of NaN.
        let nan_logits = [f32::NAN; SEGMENTATION_CHANNELS];
        let (probs, mask, count) = powerset_log_probs_to_speaker_probs(&nan_logits);
        assert_eq!(probs, [0.0, 0.0, 0.0]);
        assert_eq!(mask, [false, false, false]);
        assert_eq!(count, 0.0);
    }

    #[test]
    fn hann_weighted_overlap_add_smooths_adjacent_windows_and_preserves_overlap() {
        // Two overlapping windows of length 10, hop 5 -> 15 total frames.
        // Window 0: S0 active on frames 0..10 (prob 0.9), S1 active on frames 5..10 (prob 0.8)
        // Window 1: S0 active on frames 0..5 (prob 0.9), S1 active on frames 0..10 (prob 0.9)
        let mut w0 = vec![[0.0_f32; 3]; 10];
        let mut c0 = vec![0.0_f32; 10];
        for f in 0..10 {
            w0[f][0] = 0.9;
            c0[f] = if f >= 5 { 2.0 } else { 1.0 };
            if f >= 5 {
                w0[f][1] = 0.8;
            }
        }
        let mut w1 = vec![[0.0_f32; 3]; 10];
        let mut c1 = vec![0.0_f32; 10];
        for f in 0..10 {
            w1[f][1] = 0.9;
            if f < 5 {
                w1[f][0] = 0.9;
                c1[f] = 2.0;
            } else {
                c1[f] = 1.0;
            }
        }

        // Window 1 has local slots swapped relative to window 0? No, test a permutation!
        // Map window 0 local (0->G0, 1->G1), window 1 local (0->G0, 1->G1).
        let assigns = [[Some(0), Some(1), None], [Some(0), Some(1), None]];
        let (probs, counts) =
            overlap_add_global_posteriors(&[w0, w1], &[c0, c1], &assigns, 5, 2, 2);

        assert_eq!(probs.len(), 15);
        assert_eq!(counts.len(), 15);
        // Frames 0..5: only G0 active (count = 1)
        for f in 0..5 {
            assert_eq!(counts[f], 1);
            assert!((probs[f][0] - 0.9).abs() < 1e-5);
            assert!(probs[f][1] < 1e-5);
        }
        // Frames 5..10: overlap region (count = 2, both G0 & G1 > 0.8)
        for f in 5..10 {
            assert_eq!(counts[f], 2);
            assert!((probs[f][0] - 0.9).abs() < 1e-5);
            assert!(probs[f][1] >= 0.8 && probs[f][1] <= 0.9);
        }
        // Frames 10..15: only G1 active (count = 1)
        for f in 10..15 {
            assert_eq!(counts[f], 1);
            assert!(probs[f][0] < 1e-5);
            assert!((probs[f][1] - 0.9).abs() < 1e-5);
        }
    }

    #[test]
    fn exclusive_mode_produces_strictly_non_overlapping_argmax_turns() {
        // 20 frames:
        //   0..6:  G0 solo (0.95 vs 0.05), count 1
        //   6..14: overlap G0 & G1 (G0=0.60, G1=0.85), count 2 -> exclusive picks G1!
        //   14..20: G1 solo (0.05 vs 0.95), count 1
        let mut probs = Vec::new();
        let mut counts = Vec::new();
        for f in 0..20 {
            if f < 6 {
                probs.push(vec![0.95, 0.05]);
                counts.push(1);
            } else if f < 14 {
                probs.push(vec![0.60, 0.85]);
                counts.push(2);
            } else {
                probs.push(vec![0.05, 0.95]);
                counts.push(1);
            }
        }

        let standard = decode_turns_from_posteriors(&probs, &counts, false, 10.0, 0.0, 0.0);
        let exclusive = decode_turns_from_posteriors(&probs, &counts, true, 10.0, 0.0, 0.0);

        // Standard mode preserves overlap: G0 spans 0..14 and G1 spans 6..20.
        assert_eq!(standard.len(), 2);
        let g0_std = standard.iter().find(|t| t.speaker_id == 0).unwrap();
        let g1_std = standard.iter().find(|t| t.speaker_id == 1).unwrap();
        assert!(
            g0_std.end > g1_std.start,
            "standard mode must preserve overlap"
        );

        // Exclusive mode picks single dominant speaker per frame: G0 (0..6), G1 (6..20).
        assert_eq!(exclusive.len(), 2);
        assert_eq!(exclusive[0].speaker_id, 0);
        assert_eq!(exclusive[1].speaker_id, 1);
        assert!(
            exclusive[0].end <= exclusive[1].start + 1e-9,
            "exclusive mode turns must never overlap: {:?}",
            exclusive
        );
    }

    #[test]
    fn hungarian_window_matching_enforces_cannot_link_and_finds_global_optimum() {
        // Local S0 strongly prefers G0 (0.95) and moderately likes G1 (0.80).
        // Local S1 prefers G0 (0.90) and dislikes G1 (0.10).
        // Greedy would put S0 -> G0 (0.95) and force S1 -> G1 (0.10) = total 1.05.
        // Optimal Hungarian puts S0 -> G1 (0.80) and S1 -> G0 (0.90) = total 1.70!
        let sims = [
            vec![0.95, 0.80, 0.05],
            vec![0.90, 0.10, 0.05],
            vec![0.0, 0.0, 0.0],
        ];
        let assigned = hungarian_assign_window(&sims, [true, true, false], true);
        assert_eq!(assigned, [Some(1), Some(0), None]);

        // Overflow case: 3 active local speakers but only 2 global speakers.
        let sims_2g = [vec![0.9, 0.1], vec![0.2, 0.85], vec![0.7, 0.3]];
        let assigned_overflow = hungarian_assign_window(&sims_2g, [true, true, true], true);
        assert_eq!(assigned_overflow[0], Some(0));
        assert_eq!(assigned_overflow[1], Some(1));
        assert_eq!(assigned_overflow[2], Some(0));
    }

    #[test]
    fn guards_reject_malformed_inputs_and_respect_cancellation() {
        let paths = Community1ModelPaths {
            segmentation_path: PathBuf::from("/nonexistent/seg.onnx"),
            embedding_path: PathBuf::from("/nonexistent/emb.onnx"),
            xvec_transform_path: PathBuf::from("/nonexistent/xvec.npz"),
            plda_path: PathBuf::from("/nonexistent/plda.npz"),
        };

        // Wrong sample rate
        let diarizer = Community1Diarizer::new(paths.clone());
        let err = diarizer.diarize(&[0i16; 1600], 8_000).unwrap_err();
        assert!(err.to_string().contains("16000 Hz"));

        // Empty audio returns empty output without touching disk
        let empty = diarizer.diarize(&[], 16_000).unwrap();
        assert!(empty.turns.is_empty());
        assert!(empty.exclusive_turns.is_empty());
        assert_eq!(empty.num_speakers, 0);

        // Pre-cancelled token aborts immediately with AppError::Cancelled before loading models
        let token = CancellationToken::new();
        token.cancel();
        let err = diarizer
            .diarize_cancellable(&[100i16; 16_000], 16_000, Some(&token))
            .unwrap_err();
        assert!(
            matches!(err, AppError::Cancelled),
            "expected AppError::Cancelled, got {err:?}"
        );

        // Invalid speaker bounds (min > max)
        let bad_cfg = Community1Config {
            min_speakers: Some(4),
            max_speakers: Some(2),
            ..Community1Config::default()
        };
        let bad_diarizer = Community1Diarizer::with_config(paths, bad_cfg);
        let err = bad_diarizer.diarize(&[100i16; 16_000], 16_000).unwrap_err();
        assert!(err.to_string().contains("min_speakers"));

        // Invalid hop duration
        assert!(compute_hop_frames(0.0).is_err());
        assert!(compute_hop_frames(-1.0).is_err());
        assert!(compute_hop_frames(f64::NAN).is_err());
        assert_eq!(compute_hop_frames(1.0).unwrap(), 59);
        assert_eq!(compute_hop_frames(2.0).unwrap(), 119);
    }

    #[test]
    fn exit_rearm_hook_fires_on_early_error_path() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static CALLS: AtomicUsize = AtomicUsize::new(0);
        fn hook() {
            CALLS.fetch_add(1, Ordering::SeqCst);
        }
        set_exit_rearm_hook(hook);
        let before = CALLS.load(Ordering::SeqCst);
        let diarizer = Community1Diarizer::new(Community1ModelPaths::from_app_data_dir(Path::new(
            "/nonexistent",
        )));
        let _ = diarizer.diarize(&[0i16; 100], 8_000);
        assert!(CALLS.load(Ordering::SeqCst) > before);
    }

    #[test]
    fn shared_ort_environment_disables_telemetry() {
        let src = include_str!("lib.rs");
        let body = src
            .split("pub(crate) fn shared_ort_environment()")
            .nth(1)
            .expect("shared_ort_environment body must exist");
        assert!(
            body.contains(".with_telemetry(false)"),
            "shared_ort_environment() must disable ONNX Runtime telemetry"
        );
    }

    #[test]
    fn pool_cache_protects_in_flight_pools_and_coalesces_concurrent_cold_loads() {
        use std::sync::Barrier;
        use std::sync::atomic::{AtomicUsize, Ordering};

        #[derive(Debug)]
        struct DummyPool(usize);

        let now = Arc::new(Mutex::new(Instant::now()));
        let clock: PoolCacheClock = {
            let now = Arc::clone(&now);
            Arc::new(move || *now.lock().unwrap())
        };
        let cache = Arc::new(Community1PoolCache::<DummyPool>::with_clock(clock));
        let ttl = Duration::from_secs(300);

        let key_a = PoolKey {
            path: PathBuf::from("/models/seg.onnx"),
            num_workers: 2,
            opt_level: 3,
            file_len: 100,
            file_mtime_nanos: 1,
        };
        let key_b = PoolKey {
            path: PathBuf::from("/models/emb.onnx"),
            num_workers: 2,
            opt_level: 3,
            file_len: 200,
            file_mtime_nanos: 2,
        };

        // 1. Concurrent cold loads for the same PoolKey coalesce into a single build.
        let loads = Arc::new(AtomicUsize::new(0));
        let start_barrier = Arc::new(Barrier::new(4));
        let mut handles = Vec::new();
        for _ in 0..4 {
            let cache = Arc::clone(&cache);
            let key = key_a.clone();
            let loads = Arc::clone(&loads);
            let barrier = Arc::clone(&start_barrier);
            handles.push(std::thread::spawn(move || {
                barrier.wait();
                cache
                    .get_or_load(key, ttl, || {
                        let id = loads.fetch_add(1, Ordering::SeqCst) + 1;
                        std::thread::sleep(Duration::from_millis(40));
                        Ok(Arc::new(DummyPool(id)))
                    })
                    .expect("coalesced load succeeds")
            }));
        }
        let pools: Vec<Arc<DummyPool>> = handles.into_iter().map(|h| h.join().unwrap()).collect();
        assert_eq!(
            loads.load(Ordering::SeqCst),
            1,
            "concurrent cold loads for the same PoolKey must coalesce to 1 build"
        );
        for p in &pools[1..] {
            assert!(
                Arc::ptr_eq(&pools[0], p),
                "all coalesced callers must receive the exact same Arc<Pool>"
            );
        }

        // Keep one in-flight reference to `key_a`.
        let held_a = pools.into_iter().next().unwrap();

        // 2. Idle eviction AND sibling eviction during `get_or_load(key_b)` must
        //    NOT evict `key_a` while `held_a` is alive (`strong_count > 1`).
        *now.lock().unwrap() += Duration::from_secs(600);
        assert_eq!(
            cache.evict_idle(ttl),
            0,
            "in-flight pool must not be evicted"
        );
        let held_b = cache
            .get_or_load(key_b.clone(), ttl, || Ok(Arc::new(DummyPool(2))))
            .expect("load key_b");
        assert_eq!(held_b.0, 2);
        // `key_a` must still be a cache hit (no reload).
        let hit_a = cache
            .get_or_load(key_a.clone(), ttl, || {
                panic!("in-flight sibling key_a must not have been evicted")
            })
            .expect("cache hit for key_a");
        assert!(Arc::ptr_eq(&held_a, &hit_a));

        // 3. Once all holders drop and TTL elapses, eviction reclaims both pools.
        drop(hit_a);
        drop(held_a);
        drop(held_b);
        *now.lock().unwrap() += Duration::from_secs(600);
        assert_eq!(cache.evict_idle(ttl), 2);
    }

    #[test]
    fn community1_pool_cache_evict_idle_zero_ttl_evicts_at_zero_elapsed() {
        #[derive(Debug)]
        struct DummyPool;

        let fixed_now = Instant::now();
        let now = Arc::new(Mutex::new(fixed_now));
        let clock: PoolCacheClock = {
            let now = Arc::clone(&now);
            Arc::new(move || *now.lock().unwrap())
        };
        let cache = Community1PoolCache::<DummyPool>::with_clock(clock);

        let key_idle = PoolKey {
            path: PathBuf::from("/models/seg.onnx"),
            num_workers: 1,
            opt_level: 3,
            file_len: 10,
            file_mtime_nanos: 1,
        };
        let key_busy = PoolKey {
            path: PathBuf::from("/models/emb.onnx"),
            num_workers: 1,
            opt_level: 3,
            file_len: 20,
            file_mtime_nanos: 2,
        };

        let p_idle = cache
            .get_or_load(key_idle.clone(), Duration::from_secs(60), || {
                Ok(Arc::new(DummyPool))
            })
            .unwrap();
        let p_busy = cache
            .get_or_load(key_busy.clone(), Duration::from_secs(60), || {
                Ok(Arc::new(DummyPool))
            })
            .unwrap();

        // Drop `p_idle` without advancing the clock (`elapsed == Duration::ZERO`).
        drop(p_idle);
        assert_eq!(
            cache.evict_idle(Duration::ZERO),
            1,
            "Duration::ZERO must evict idle entries even when elapsed == 0 (coarse clock)"
        );

        // `p_busy` is still held (`strong_count > 1`), so it survived; once
        // dropped it must also evict immediately at `elapsed == Duration::ZERO`.
        drop(p_busy);
        assert_eq!(cache.evict_idle(Duration::ZERO), 1);
        assert_eq!(cache.evict_idle(Duration::ZERO), 0);

        // Exact-boundary TTL check (`elapsed == ttl` evicts).
        let ttl = Duration::from_secs(30);
        let p = cache
            .get_or_load(key_idle, ttl, || Ok(Arc::new(DummyPool)))
            .unwrap();
        drop(p);
        *now.lock().unwrap() += ttl;
        assert_eq!(cache.evict_idle(ttl), 1);
    }

    #[test]
    fn on_demand_embedding_batch_packing_bounds_masks_and_f32_entry_guards_match_i16() {
        let tasks = vec![
            WindowEmbeddingTask {
                window_idx: 0,
                start_sample: 0,
                slots: vec![(0, vec![1.0; 4]), (1, vec![1.0; 4])],
            },
            WindowEmbeddingTask {
                window_idx: 1,
                start_sample: 16_000,
                slots: vec![(0, vec![1.0; 4]), (1, vec![1.0; 4]), (2, vec![1.0; 4])],
            },
            WindowEmbeddingTask {
                window_idx: 2,
                start_sample: 32_000,
                slots: vec![(0, vec![1.0; 4])],
            },
        ];
        // emb_batch_size = 4: task 0 (2 masks) + task 1 (3 masks) > 4 -> split!
        // task 1 (3 masks) + task 2 (1 mask) == 4 -> packed together!
        let batches = pack_window_embedding_batches(&tasks, 4);
        assert_eq!(batches, vec![vec![0], vec![1, 2]]);

        // Zero-copy f32 entrypoint handles empty audio, sample-rate guard, and cancellation.
        let diarizer = Community1Diarizer::new(Community1ModelPaths::from_app_data_dir(Path::new(
            "/nonexistent",
        )));
        let empty = diarizer.diarize_f32_cancellable(&[], 16_000, None).unwrap();
        assert!(empty.turns.is_empty());
        assert!(
            diarizer
                .diarize_f32_cancellable(&[0.0; 160], 8_000, None)
                .is_err()
        );
        let tok = CancellationToken::new();
        tok.cancel();
        assert!(matches!(
            diarizer.diarize_f32_cancellable(&[0.1; 160], 16_000, Some(&tok)),
            Err(AppError::Cancelled)
        ));
    }
}
