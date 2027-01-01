//! Speaker diarization using pyannote ONNX models via ort.
//!
//! Implements the pyannote pipeline directly in Rust (no Python dependency):
//!
//! 1. **Batched parallel powerset segmentation** — pyannote `segmentation-3.0`
//!    ONNX model processes overlapping 10-second sliding windows
//!    (`HOP_FRAMES = 296` ≈ 4.995 s hop, exact multiple of `FRAME_SIZE` so
//!    adjacent windows align sample-for-sample) in batches of `B = 4` across a
//!    cached [`PrepackedWeights`] worker pool (`GraphOptimizationLevel::Level3`,
//!    `intra_threads = 1` per worker) on normalized `[-1.0, 1.0]` 16 kHz audio.
//!    Its output is a `(B, 589, 7)` log-softmax tensor, where each of the 589
//!    frames covers 270 samples starting at sample 721 and the 7 channels are
//!    pyannote's 3-speaker powerset classes:
//!    `0 = {}`, `1 = {S0}`, `2 = {S1}`, `3 = {S2}`, `4 = {S0,S1}`,
//!    `5 = {S0,S2}`, `6 = {S1,S2}`.
//!    Slots are permuted per window, so adjacent overlapping windows are aligned
//!    via optimal 3×3 bijection over their 293-frame shared overlap, keeping
//!    turns continuous across seams without gaps or boundary sliver drops.
//!    Overlap frames (classes 4–6) remain active on both speakers' tracks for
//!    turn emission, but are excluded from embedding extraction so dual-voice
//!    audio never contaminates centroids.
//!
//! 2. **Parallel variable-length speaker embedding extraction** — `knf-rs`
//!    80-dim Mel filterbank features and WeSpeaker `CAM++` ONNX inference
//!    (`GraphOptimizationLevel::Level3`, `B = 1` per worker — never zero-padded)
//!    run in parallel across the worker pool in longest-first order on each
//!    turn's clean (non-overlap) audio. Embeddings are validated for
//!    finiteness/uniform dimension and L2-normalized.
//!
//! 3. **Offline duration-weighted AHC clustering** — initial clusters are seeded
//!    from turns with `clean_duration_s >= 1.0` (falling back to all turns if
//!    none reach `1.0 s`), merged via clean-duration-weighted centroid linkage
//!    with L2-normalized centroids (`ASSIGN_THRESHOLD = 0.7`) while enforcing
//!    cannot-link constraints between simultaneously overlapping turns. When
//!    `max_speakers` is set, the `target` dominant clusters (ranked by total
//!    speech duration) are protected while remaining clusters are absorbed into
//!    their most-similar non-conflicting protected cluster. Short turns
//!    (`< 1.0 s`) are assigned afterward against converged centroids while
//!    respecting cannot-link constraints. All tie-breaks and enumerations are
//!    deterministic.
//!
//! All inference runs on CPU via the `ort` crate (ONNX Runtime bindings) with
//! telemetry disabled. The diarization pipeline runs inside `spawn_blocking` to
//! avoid blocking the async runtime.

use std::collections::{HashMap, HashSet};
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime};

use ndarray::{Array1, ArrayViewD, IxDyn};
use ort::session::Session;
use ort::session::builder::{GraphOptimizationLevel, PrepackedWeights};
use ort::value::TensorRef;
use tokio_util::sync::CancellationToken;
use zeroize::{Zeroize, Zeroizing};

/// Process-global ONNX Runtime environment, unified via
/// [`crate::shared_ort_environment`] so `diarization`, `community1`, and
/// `streaming_diar` never collide on ORT's single-environment-per-process limit.
fn ort_environment() -> AppResult<&'static ort::environment::Environment> {
    crate::shared_ort_environment()
}
use tracing::{debug, info};

use medical_core::error::{AppError, AppResult};
use medical_core::types::{PrecomputedDiarization, PrecomputedSpeakerTurn};

/// Exit-guard re-arm hook (2026-10-06 quit-time SIGABRT on v0.77.12).
///
/// The app installs an `atexit` guard (src-tauri `commands/restart.rs`)
/// that terminates via `libc::_exit(0)` so the ORT/knf C++ static
/// destructor that aborts on live worker threads never runs. atexit runs
/// LIFO, and the guard is registered at `run()` start — but the ORT/knf
/// island registers its destructors **lazily, at first inference** (the
/// v0.77.12 field crash: guard registered, diarization-heavy session,
/// destructor still ran first and aborted 130 ms after "update relaunch
/// committed"). The fix: after every diarization use, re-register the
/// guard so the newest atexit entry — the one that runs first — is always
/// ours again, postdating any registration the island made mid-run.
///
/// The hook decouples the crates: this crate knows *when* ORT ran; only
/// the app knows *what* to re-register. The app calls
/// [`set_exit_rearm_hook`] once at boot; [`SpeakerDiarizer::diarize`]
/// fires it on every exit path via [`ExitRearmOnDrop`]. Test binaries
/// leave it unset (a no-op) — the guard must never be registered in a
/// test process, where a `_exit(0)` shim would mask test failures.
static EXIT_REARM_HOOK: std::sync::Mutex<Option<fn()>> = std::sync::Mutex::new(None);

/// Register the app's exit-guard re-arm callback. Called once, early in
/// the app's `run()`. Overwrites any previous registration and forwards to
/// [`crate::community1::set_exit_rearm_hook`] so both ONNX engines stay
/// exit-protected.
pub fn set_exit_rearm_hook(hook: fn()) {
    let mut slot = EXIT_REARM_HOOK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    *slot = Some(hook);
    crate::community1::set_exit_rearm_hook(hook);
}

/// Fire the re-arm hook if one is registered. Never panics: a poisoned
/// lock still carries the hook (or None), and the hook itself is the
/// app's non-panicking `atexit` re-registration.
fn run_exit_rearm_hook() {
    let slot = EXIT_REARM_HOOK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(hook) = *slot {
        hook();
    }
}

/// Drop guard that fires the re-arm hook on every exit path from
/// [`SpeakerDiarizer::diarize`] — early return, error, and panic unwind
/// included: the ORT statics may have initialized even on a failed call
/// (sessions load before inference), and every one of those paths leaves
/// the process exit-ordered wrongly without a re-arm.
pub(crate) struct ExitRearmOnDrop;

impl Drop for ExitRearmOnDrop {
    fn drop(&mut self) {
        run_exit_rearm_hook();
    }
}

/// Required input sample rate for both pyannote segmentation-3.0 and knf-rs fbank.
pub(crate) const EXPECTED_SAMPLE_RATE: u32 = 16_000;

/// Number of output channels of pyannote segmentation-3.0: 7 powerset classes
/// for up to 3 local speakers (max 2 simultaneous):
/// `0 = {}`, `1 = {S0}`, `2 = {S1}`, `3 = {S2}`,
/// `4 = {S0,S1}`, `5 = {S0,S2}`, `6 = {S1,S2}`.
pub(crate) const SEGMENTATION_CHANNELS: usize = 7;

/// Number of local speaker tracks decoded from the 7 powerset classes.
pub(crate) const NUM_LOCAL_SPEAKERS: usize = 3;

/// Frames in the segmentation output for one 10 s window at 16 kHz.
/// (589 = (160000 - receptive_field) / 270 + 1; matches pyannote's pyannote.audio
/// framing for a 10 s chunk.)
pub(crate) const SEGMENTATION_FRAMES: usize = 589;

/// Sample offset of the first output frame within a 10 s window.
pub(crate) const FRAME_START: usize = 721;

/// Samples covered by each output frame.
pub(crate) const FRAME_SIZE: usize = 270;

/// Sliding-window hop in frames (~4.995 s). Chosen as an exact multiple of
/// [`FRAME_SIZE`] so consecutive 10 s windows align sample-for-sample across
/// their 293-frame (~4.94 s) shared overlap — eliminating the deterministic
/// 60.6 ms inter-window gap and boundary sliver drops.
pub(crate) const HOP_FRAMES: usize = 296;

/// Sliding-window hop in samples (`HOP_FRAMES * FRAME_SIZE = 79_920`).
pub(crate) const HOP_SAMPLES: usize = HOP_FRAMES * FRAME_SIZE;

/// Frames shared between consecutive overlapping 10 s windows (`589 - 296 = 293`).
pub(crate) const OVERLAP_FRAMES: usize = SEGMENTATION_FRAMES - HOP_FRAMES;

/// Midpoint frame inside the next window's overlap region where ownership
/// transitions from window `w` to window `w + 1` (`293 / 2 = 146`).
pub(crate) const SEAM_IN_NEXT: usize = OVERLAP_FRAMES / 2;

/// Corresponding frame inside the previous window where ownership ends
/// (`296 + 146 = 442`). Guarantees exact sample-for-sample continuity:
/// `w * HOP_FRAMES + SEAM_IN_PREV == (w + 1) * HOP_FRAMES + SEAM_IN_NEXT`.
pub(crate) const SEAM_IN_PREV: usize = HOP_FRAMES + SEAM_IN_NEXT;

/// Consecutive active frames required to confirm a turn onset on a speaker
/// track. Guards against 1–2 frame flicker; 3 frames ≈ 51 ms.
pub(crate) const SLOT_CHANGE_FRAMES: usize = 3;

/// Consecutive inactive frames on a track that close an open turn.
/// 24 frames ≈ 405 ms: bridges brief breaths/plosives without stretching a
/// turn across multi-second pauses.
pub(crate) const SILENCE_CLOSE_FRAMES: usize = 24;

/// Minimum shared active frames in the overlap band required to link a local
/// speaker track across a sliding-window seam (3 frames ≈ 51 ms).
pub(crate) const MIN_SEAM_OVERLAP_FRAMES: usize = 3;

/// Turns shorter than this are dropped (VAD flicker, not a real turn).
pub(crate) const MIN_TURN_S: f64 = 0.5;

/// Minimum clean (non-overlap) speech required inside a turn to run WeSpeaker
/// CAM++ embedding extraction (0.25 s = 4,000 samples ≫ 1 fbank frame).
pub(crate) const MIN_CLEAN_EMBED_S: f64 = 0.25;

/// Minimum clean speech duration required for a turn to seed an offline AHC
/// cluster. Turns shorter than this (e.g. brief backchannels) are deferred and
/// assigned against the converged centroids after AHC completes so noisy
/// sub-second embeddings never skew centroids or spawn phantom speakers.
const AHC_SEED_MIN_CLEAN_S: f64 = 1.0;

/// Minimum simultaneous time overlap (seconds) between two turns from distinct
/// local speaker tracks to emit a cannot-link constraint (≈ 3 frames / 51 ms).
const CANNOT_LINK_MIN_OVERLAP_S: f64 = 0.05;

/// Batch size per segmentation worker for `segmentation-3.0.onnx`.
const SEG_BATCH_SIZE: usize = 4;

/// Whether to normalize `segmentation-3.0` waveform inputs to `[-1.0, 1.0]`
/// (`i16 / 32768.0`). Empirically validated via A/B eval against AMI EN2009c
/// SDM + `tests/diar_eval/`.
const NORMALIZE_SEG_INPUT: bool = true;

/// Default idle duration after which cached ONNX diarizer session pools are
/// eligible for eviction via [`evict_diarizer_sessions_if_idle`] (30 minutes).
pub const DIARIZER_CACHE_IDLE_TIMEOUT: Duration = Duration::from_secs(30 * 60);

/// Offline AHC cosine-similarity merge threshold.
///
/// Calibrated on the eval fixtures (tests/diar_eval + tests/diar_eval_ami):
/// WeSpeaker CAM++ same-speaker turn similarity is ~0.75–0.98 and
/// cross-speaker similarity is ~0.20–0.50. 0.70 sits cleanly in the margin.
pub(crate) const ASSIGN_THRESHOLD: f32 = 0.7;

/// Loader function for [`DiarizerSessionCache`], injectable for unit tests.
pub type DiarizerPoolLoader<P> =
    Arc<dyn Fn(&Path, &Path, usize) -> AppResult<Arc<P>> + Send + Sync>;

/// Clock function for [`DiarizerSessionCache`], injectable for deterministic
/// idle-eviction tests (production uses [`Instant::now`]).
pub type DiarizerCacheClock = Arc<dyn Fn() -> Instant + Send + Sync>;

/// Cache of one loaded ONNX diarizer session pool, keyed by
/// `(segmentation_path, seg_fingerprint, embedding_path, emb_fingerprint)` and
/// minimum worker count, with out-of-lock loading so multi-second ONNX model
/// builds never block idle eviction or concurrent readers.
///
/// Mirrors [`crate::community1::Community1PoolCache`] and
/// [`crate::whisper::WhisperContextCache`].
pub struct DiarizerSessionCache<P> {
    loader: DiarizerPoolLoader<P>,
    clock: DiarizerCacheClock,
    inner: Mutex<DiarizerCacheState<P>>,
}

struct DiarizerCacheState<P> {
    entry: Option<CachedDiarizerPool<P>>,
    generation: u64,
}

type FileFingerprint = Option<(u64, u128)>;

struct CachedDiarizerPool<P> {
    segmentation_path: PathBuf,
    embedding_path: PathBuf,
    seg_fingerprint: FileFingerprint,
    emb_fingerprint: FileFingerprint,
    workers: usize,
    pool: Arc<P>,
    last_used: Instant,
}

fn optional_file_fingerprint(path: &Path) -> FileFingerprint {
    let meta = std::fs::metadata(path).ok()?;
    let mtime_nanos = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_nanos());
    Some((meta.len(), mtime_nanos))
}

impl<P> DiarizerSessionCache<P> {
    /// Create an empty cache using `loader` and the system monotonic clock.
    pub fn new(loader: DiarizerPoolLoader<P>) -> Self {
        Self::with_clock(loader, Arc::new(Instant::now))
    }

    /// Test seam: [`new`](Self::new) with an injectable clock.
    pub fn with_clock(loader: DiarizerPoolLoader<P>, clock: DiarizerCacheClock) -> Self {
        Self {
            loader,
            clock,
            inner: Mutex::new(DiarizerCacheState {
                entry: None,
                generation: 0,
            }),
        }
    }

    /// Return a cached pool for `(segmentation_path, embedding_path)` matching
    /// current on-disk `(file_len, mtime)` fingerprints with at least
    /// `min_workers` worker sessions, loading/growing it outside the cache lock
    /// and refreshing the idle timestamp on every hit. Failed loads are never
    /// cached.
    pub fn get(
        &self,
        segmentation_path: &Path,
        embedding_path: &Path,
        min_workers: usize,
    ) -> AppResult<Arc<P>> {
        let min_workers = min_workers.max(1);
        let seg_fingerprint = optional_file_fingerprint(segmentation_path);
        let emb_fingerprint = optional_file_fingerprint(embedding_path);

        let start_generation = {
            let mut state = self
                .inner
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(cached) = state.entry.as_mut()
                && cached.segmentation_path == segmentation_path
                && cached.embedding_path == embedding_path
                && cached.seg_fingerprint == seg_fingerprint
                && cached.emb_fingerprint == emb_fingerprint
                && cached.workers >= min_workers
            {
                cached.last_used = (self.clock)();
                return Ok(Arc::clone(&cached.pool));
            }
            state.generation
        };

        // Load outside the cache mutex so multi-second ONNX session builds do
        // not block `evict_if_idle` or `clear`.
        let pool = (self.loader)(segmentation_path, embedding_path, min_workers)?;

        let mut state = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if state.generation == start_generation {
            let keep_existing = state.entry.as_ref().is_some_and(|existing| {
                existing.segmentation_path == segmentation_path
                    && existing.embedding_path == embedding_path
                    && existing.seg_fingerprint == seg_fingerprint
                    && existing.emb_fingerprint == emb_fingerprint
                    && existing.workers >= min_workers
            });
            if !keep_existing {
                state.entry = Some(CachedDiarizerPool {
                    segmentation_path: segmentation_path.to_owned(),
                    embedding_path: embedding_path.to_owned(),
                    seg_fingerprint,
                    emb_fingerprint,
                    workers: min_workers,
                    pool: Arc::clone(&pool),
                    last_used: (self.clock)(),
                });
            }
        }
        Ok(pool)
    }

    /// Drop the cached session pool if it has been idle for at least `max_idle`.
    /// Returns `true` if a pool was evicted.
    ///
    /// Mirrors [`crate::whisper::WhisperContextCache::evict_if_idle`]: never
    /// evicts while an in-flight diarization holds an `Arc<P>` (`strong_count > 1`),
    /// refreshing `last_used` instead so long runs do not trigger duplicate
    /// multi-hundred-MB reloads.
    pub fn evict_if_idle(&self, max_idle: Duration) -> bool {
        let mut state = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match state.entry.as_mut() {
            Some(cached) if Arc::strong_count(&cached.pool) > 1 => {
                cached.last_used = (self.clock)();
                false
            }
            Some(cached) if (self.clock)().duration_since(cached.last_used) < max_idle => false,
            _ => {
                if state.entry.take().is_some() {
                    state.generation = state.generation.wrapping_add(1);
                    true
                } else {
                    false
                }
            }
        }
    }

    /// Unconditionally drop any cached session pool. Returns `true` if one was present.
    pub fn clear(&self) -> bool {
        let mut state = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.generation = state.generation.wrapping_add(1);
        state.entry.take().is_some()
    }

    /// Attempt to clear the cached session pool in preparation for deleting
    /// model files on disk.
    ///
    /// - If any caller currently holds an `Arc<P>` (`Arc::strong_count > 1`),
    ///   returns `false` without dropping the cached entry so the caller can
    ///   refuse model deletion while diarization is still in progress.
    /// - Otherwise drops any cached entry and **unconditionally** bumps
    ///   `generation` (even when `entry` was `None`), preventing an in-flight
    ///   out-of-lock [`get`](Self::get) load from populating the cache with
    ///   a just-deleted model. Returns `true`.
    pub fn try_clear_for_delete(&self) -> bool {
        let mut state = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(cached) = state.entry.as_ref()
            && Arc::strong_count(&cached.pool) > 1
        {
            return false;
        }
        state.entry.take();
        state.generation = state.generation.wrapping_add(1);
        true
    }
}

/// Shared ONNX Runtime session pool using [`PrepackedWeights`] so all `W`
/// worker sessions share one read-only packed weight buffer in RAM.
struct DiarizerSessionPool {
    _seg_weights: PrepackedWeights,
    _emb_weights: PrepackedWeights,
    seg_sessions: Vec<Mutex<Session>>,
    emb_sessions: Vec<Mutex<Session>>,
}

/// Compute a RAM/core-aware worker pool size for a machine with `cores`
/// logical CPUs and an optional caller cap (`max_workers`, e.g. `Some(4)` when
/// running concurrently with Metal Whisper on macOS).
fn resolve_worker_count_for_cores(cores: usize, max_workers: Option<usize>) -> usize {
    let base = if cores <= 1 {
        1
    } else {
        (cores / 2).clamp(2, 8)
    };
    match max_workers {
        Some(cap) => base.min(cap.max(1)),
        None => base,
    }
}

/// Resolve the ONNX worker count for the current host and optional cap.
pub fn resolve_diarizer_worker_count(max_workers: Option<usize>) -> usize {
    let cores = std::thread::available_parallelism()
        .map(NonZeroUsize::get)
        .unwrap_or(4);
    resolve_worker_count_for_cores(cores, max_workers)
}

/// Build a pool of `workers` segmentation sessions and `workers` CAM++
/// embedding sessions sharing one read-only [`PrepackedWeights`] buffer per
/// model (`GraphOptimizationLevel::Level3`, `intra_threads = 1`,
/// `inter_threads = 1`). Fires [`run_exit_rearm_hook`] immediately after pool
/// creation so ORT's lazy `atexit` registrations never outrun the exit guard.
fn load_diarizer_session_pool(
    segmentation_path: &Path,
    embedding_path: &Path,
    workers: usize,
) -> AppResult<Arc<DiarizerSessionPool>> {
    let workers = workers.max(1);
    let env = ort_environment()?;
    let seg_weights = PrepackedWeights::new();
    let emb_weights = PrepackedWeights::new();

    let mut seg_sessions = Vec::with_capacity(workers);
    for _ in 0..workers {
        let session = Session::builder(env)
            .map_err(|e| {
                AppError::stt_provider(format!(
                    "Failed to create segmentation session builder: {e}"
                ))
            })?
            .with_optimization_level(GraphOptimizationLevel::Level3)
            .map_err(|e| AppError::stt_provider(format!("Failed to set optimization level: {e}")))?
            .with_intra_threads(1)
            .map_err(|e| AppError::stt_provider(format!("Failed to set intra threads: {e}")))?
            .with_inter_threads(1)
            .map_err(|e| AppError::stt_provider(format!("Failed to set inter threads: {e}")))?
            .with_prepacked_weights(&seg_weights)
            .map_err(|e| {
                AppError::stt_provider(format!("Failed to attach prepacked weights: {e}"))
            })?
            .commit_from_file(segmentation_path)
            .map_err(|e| {
                AppError::stt_provider(format!("Failed to load segmentation model: {e}"))
            })?;
        seg_sessions.push(Mutex::new(session));
    }

    let mut emb_sessions = Vec::with_capacity(workers);
    for _ in 0..workers {
        let session = Session::builder(env)
            .map_err(|e| {
                AppError::stt_provider(format!("Failed to create embedding session builder: {e}"))
            })?
            // GraphOptimizationLevel::Level3 is bit-identical (cos = 1.0) on
            // bundled ORT 1.31.0 (ort = "=2.0.0-rc.15"); the historical L1+
            // norm explosion was specific to ORT ~1.22 (ort rc.13) and is fixed
            // upstream.
            .with_optimization_level(GraphOptimizationLevel::Level3)
            .map_err(|e| AppError::stt_provider(format!("Failed to set optimization level: {e}")))?
            .with_intra_threads(1)
            .map_err(|e| AppError::stt_provider(format!("Failed to set intra threads: {e}")))?
            .with_inter_threads(1)
            .map_err(|e| AppError::stt_provider(format!("Failed to set inter threads: {e}")))?
            .with_prepacked_weights(&emb_weights)
            .map_err(|e| {
                AppError::stt_provider(format!("Failed to attach prepacked weights: {e}"))
            })?
            .commit_from_file(embedding_path)
            .map_err(|e| AppError::stt_provider(format!("Failed to load embedding model: {e}")))?;
        emb_sessions.push(Mutex::new(session));
    }

    // Re-arm exit guard immediately after ORT session pool creation so any
    // lazily registered C++ static destructors run after our atexit shim.
    run_exit_rearm_hook();

    info!(
        workers,
        "Loaded cached ONNX diarizer session pool with PrepackedWeights"
    );

    Ok(Arc::new(DiarizerSessionPool {
        _seg_weights: seg_weights,
        _emb_weights: emb_weights,
        seg_sessions,
        emb_sessions,
    }))
}

fn global_diarizer_cache() -> &'static DiarizerSessionCache<DiarizerSessionPool> {
    static CACHE: OnceLock<DiarizerSessionCache<DiarizerSessionPool>> = OnceLock::new();
    CACHE.get_or_init(|| DiarizerSessionCache::new(Arc::new(load_diarizer_session_pool)))
}

/// Evict the process-global ONNX diarizer session caches (both legacy
/// `pyannote-3.0` and `pyannote/community-1`) if they have been idle for at
/// least `max_idle`. Returns `true` if any cached pool was dropped.
pub fn evict_diarizer_cache_if_idle(max_idle: Duration) -> bool {
    let legacy = global_diarizer_cache().evict_if_idle(max_idle);
    let community1 = crate::community1::evict_idle_sessions(max_idle) > 0;
    legacy || community1
}

/// Evict the process-global ONNX diarizer session cache if it has been idle for
/// at least [`DIARIZER_CACHE_IDLE_TIMEOUT`] (30 minutes).
pub fn evict_diarizer_sessions_if_idle() -> bool {
    evict_diarizer_cache_if_idle(DIARIZER_CACHE_IDLE_TIMEOUT)
}

/// Attempt to clear the process-global legacy `pyannote-3.0` diarizer session
/// cache in preparation for deleting its model files.
///
/// Returns `false` if a diarization worker still holds an active session pool
/// (`Arc::strong_count > 1`), leaving the cache untouched so the caller can
/// reject deletion. Otherwise drops any idle cached pool and unconditionally
/// bumps the cache generation so an in-flight load cannot repopulate the cache
/// with a deleted model, returning `true`.
pub fn try_clear_diarizer_cache_for_delete() -> bool {
    global_diarizer_cache().try_clear_for_delete()
}

/// Zero-copy view over caller-supplied 16 kHz mono samples (`i16` or `f32`),
/// eliminating the redundant `f32 → i16 → f32` round-trip when providers
/// already hold 16 kHz mono `f32` audio.
#[derive(Copy, Clone)]
enum AudioSamples<'a> {
    I16(&'a [i16]),
    F32(&'a [f32]),
}

impl<'a> AudioSamples<'a> {
    fn len(&self) -> usize {
        match self {
            Self::I16(s) => s.len(),
            Self::F32(s) => s.len(),
        }
    }

    fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Fill `dst[..actual_len]` with a segmentation window slice and zero-pad
    /// the remainder of `dst`.
    fn fill_segmentation_window(
        &self,
        chunk_start: usize,
        chunk_end: usize,
        dst: &mut [f32],
        normalize_to_unit: bool,
    ) {
        let actual_len = chunk_end.saturating_sub(chunk_start).min(dst.len());
        match self {
            Self::I16(samples) => {
                let src = &samples[chunk_start..chunk_start + actual_len];
                if normalize_to_unit {
                    for (d, &s) in dst[..actual_len].iter_mut().zip(src.iter()) {
                        *d = s as f32 / 32_768.0;
                    }
                } else {
                    for (d, &s) in dst[..actual_len].iter_mut().zip(src.iter()) {
                        *d = s as f32;
                    }
                }
            }
            Self::F32(samples) => {
                let src = &samples[chunk_start..chunk_start + actual_len];
                if normalize_to_unit {
                    for (d, &s) in dst[..actual_len].iter_mut().zip(src.iter()) {
                        *d = if s.is_finite() {
                            s.clamp(-1.0, 1.0)
                        } else {
                            0.0
                        };
                    }
                } else {
                    for (d, &s) in dst[..actual_len].iter_mut().zip(src.iter()) {
                        *d = if s.is_finite() {
                            (s * 32_767.0).clamp(-32_768.0, 32_767.0)
                        } else {
                            0.0
                        };
                    }
                }
            }
        }
        dst[actual_len..].fill(0.0);
    }

    /// Gather clean (non-overlap) sample ranges into `out` in `[-1.0, 1.0]`
    /// f32 format for `knf_rs::compute_fbank`.
    fn gather_fbank_f32(&self, ranges: &[(usize, usize)], out: &mut Vec<f32>) {
        let clean_len: usize = ranges.iter().map(|&(s, e)| e.saturating_sub(s)).sum();
        out.resize(clean_len, 0.0);
        let mut cursor = 0usize;
        match self {
            Self::I16(samples) => {
                for &(s, e) in ranges {
                    let s = s.min(samples.len());
                    let e = e.min(samples.len());
                    if s < e {
                        let len = e - s;
                        knf_rs::convert_integer_to_float_audio(
                            &samples[s..e],
                            &mut out[cursor..cursor + len],
                        );
                        cursor += len;
                    }
                }
            }
            Self::F32(samples) => {
                for &(s, e) in ranges {
                    let s = s.min(samples.len());
                    let e = e.min(samples.len());
                    if s < e {
                        let len = e - s;
                        for (dst, &src) in out[cursor..cursor + len].iter_mut().zip(&samples[s..e])
                        {
                            *dst = if src.is_finite() {
                                src.clamp(-1.0, 1.0)
                            } else {
                                0.0
                            };
                        }
                        cursor += len;
                    }
                }
            }
        }
        out.truncate(cursor);
    }
}

/// A speaker turn: a contiguous time range attributed to one speaker.
///
/// Speaker IDs are zero-based and assigned by the offline AHC clustering
/// algorithm in [`SpeakerDiarizer::diarize()`]. The merge layer formats them as
/// `"Speaker N"` (1-based) for display.
#[derive(Debug, Clone, PartialEq)]
pub struct SpeakerTurn {
    /// Zero-based speaker cluster ID.
    pub speaker_id: usize,
    /// Turn start time in seconds.
    pub start: f64,
    /// Turn end time in seconds.
    pub end: f64,
}

/// Engine identifier for `pyannote/community-1` (VBx + Exclusive Speaker Mode).
pub const ENGINE_COMMUNITY1: &str = "community-1";

/// Engine identifier for legacy `pyannote segmentation-3.0 + WeSpeaker CAM++`.
pub const ENGINE_PYANNOTE30: &str = "pyannote-3.0";

/// Unified diarization result returned by [`diarize_best_available`] and
/// [`crate::streaming_diar::LiveDiarizationSession::finish`].
#[derive(Debug, Clone, PartialEq)]
pub struct DiarizationOutput {
    /// Standard overlapping speaker turns.
    pub turns: Vec<SpeakerTurn>,
    /// Optional Exclusive Speaker Mode turns (single foreground speaker per
    /// frame), populated by `pyannote/community-1` for clean ASR word alignment.
    pub exclusive_turns: Option<Vec<SpeakerTurn>>,
    /// Active engine identifier (`"community-1"` or `"pyannote-3.0"`).
    pub engine: &'static str,
}

impl DiarizationOutput {
    /// Convert into the PHI-free [`PrecomputedDiarization`] carrier attached to
    /// [`medical_core::types::SttConfig::precomputed_diarization`].
    pub fn to_precomputed(&self) -> PrecomputedDiarization {
        PrecomputedDiarization {
            turns: self
                .turns
                .iter()
                .map(|t| PrecomputedSpeakerTurn {
                    speaker_id: t.speaker_id,
                    start: t.start,
                    end: t.end,
                })
                .collect(),
            exclusive_turns: self.exclusive_turns.as_ref().map(|ex| {
                ex.iter()
                    .map(|t| PrecomputedSpeakerTurn {
                        speaker_id: t.speaker_id,
                        start: t.start,
                        end: t.end,
                    })
                    .collect()
            }),
            engine: self.engine.to_owned(),
        }
    }

    /// Serialize raw diarization turns (including optional `exclusive_turns`)
    /// into a PHI-free JSON value for `Transcript.metadata["diarization_raw"]`
    /// so beam-search retries can reuse exact acoustic turns without re-running
    /// ONNX inference or losing `exclusive_turns`.
    pub(crate) fn serialize_raw_metadata(
        turns: &[SpeakerTurn],
        exclusive_turns: Option<&[SpeakerTurn]>,
        engine: Option<&str>,
        attempted: bool,
        failed: Option<&str>,
    ) -> Option<serde_json::Value> {
        if !attempted || failed.is_some() || turns.is_empty() {
            return None;
        }
        let pre = PrecomputedDiarization {
            turns: turns
                .iter()
                .map(|t| PrecomputedSpeakerTurn {
                    speaker_id: t.speaker_id,
                    start: t.start,
                    end: t.end,
                })
                .collect(),
            exclusive_turns: exclusive_turns.map(|ex| {
                ex.iter()
                    .map(|t| PrecomputedSpeakerTurn {
                        speaker_id: t.speaker_id,
                        start: t.start,
                        end: t.end,
                    })
                    .collect()
            }),
            engine: engine.unwrap_or(ENGINE_PYANNOTE30).to_owned(),
        };
        serde_json::to_value(pre).ok()
    }

    /// Reconstruct a [`DiarizationOutput`] from a caller-supplied
    /// [`PrecomputedDiarization`].
    pub fn from_precomputed(precomputed: &PrecomputedDiarization) -> Self {
        let engine = match precomputed.engine.as_str() {
            ENGINE_COMMUNITY1 => ENGINE_COMMUNITY1,
            ENGINE_PYANNOTE30 => ENGINE_PYANNOTE30,
            _ => "precomputed",
        };
        Self {
            turns: precomputed
                .turns
                .iter()
                .map(|t| SpeakerTurn {
                    speaker_id: t.speaker_id,
                    start: t.start,
                    end: t.end,
                })
                .collect(),
            exclusive_turns: precomputed.exclusive_turns.as_ref().map(|ex| {
                ex.iter()
                    .map(|t| SpeakerTurn {
                        speaker_id: t.speaker_id,
                        start: t.start,
                        end: t.end,
                    })
                    .collect()
            }),
            engine,
        }
    }
}

/// Legacy pyannote segmentation ONNX filename.
pub(crate) const LEGACY_SEG_FILENAME: &str = "segmentation-3.0.onnx";
/// Legacy WeSpeaker CAM++ embedding ONNX filename.
pub(crate) const LEGACY_EMB_FILENAME: &str = "wespeaker_en_voxceleb_CAM++.onnx";

/// Resolve the `app_data_dir` containing a complete `pyannote/community-1`
/// install. Accepts either `app_data_dir` directly (`{dir}/models/community-1/*`)
/// or `{app_data_dir}/models` (`{dir}/community-1/*`).
pub(crate) fn resolve_community1_app_data_dir(dir: &Path) -> Option<PathBuf> {
    if crate::models::is_community1_downloaded(dir) {
        return Some(dir.to_path_buf());
    }
    if dir.file_name() == Some(std::ffi::OsStr::new("models"))
        && let Some(parent) = dir.parent()
        && crate::models::is_community1_downloaded(parent)
    {
        return Some(parent.to_path_buf());
    }
    None
}

/// Resolve legacy `segmentation-3.0.onnx` + `wespeaker_en_voxceleb_CAM++.onnx`
/// paths from `dir`, accepting `app_data_dir` (`{dir}/models/pyannote/*`),
/// `models_dir` (`{dir}/pyannote/*`), or a flat directory (`{dir}/*`).
pub(crate) fn resolve_legacy_pyannote_paths(dir: &Path) -> (PathBuf, PathBuf) {
    let std_seg = crate::models::pyannote_model_path(dir, LEGACY_SEG_FILENAME);
    let std_emb = crate::models::pyannote_model_path(dir, LEGACY_EMB_FILENAME);
    if crate::models::is_downloaded_file(&std_seg) && crate::models::is_downloaded_file(&std_emb) {
        return (std_seg, std_emb);
    }
    let sub_seg = dir.join("pyannote").join(LEGACY_SEG_FILENAME);
    let sub_emb = dir.join("pyannote").join(LEGACY_EMB_FILENAME);
    if crate::models::is_downloaded_file(&sub_seg) && crate::models::is_downloaded_file(&sub_emb) {
        return (sub_seg, sub_emb);
    }
    let flat_seg = dir.join(LEGACY_SEG_FILENAME);
    let flat_emb = dir.join(LEGACY_EMB_FILENAME);
    if crate::models::is_downloaded_file(&flat_seg) && crate::models::is_downloaded_file(&flat_emb)
    {
        return (flat_seg, flat_emb);
    }
    (std_seg, std_emb)
}

/// Infer `app_data_dir` from a standard legacy pyannote model path
/// (`{app_data_dir}/models/pyannote/<filename>`). Returns `None` for non-standard
/// or flat test paths.
pub(crate) fn infer_app_data_dir_from_pyannote_path(seg_path: &Path) -> Option<PathBuf> {
    let pyannote_dir = seg_path.parent()?;
    if pyannote_dir.file_name() != Some(std::ffi::OsStr::new("pyannote")) {
        return None;
    }
    let models_dir = pyannote_dir.parent()?;
    if models_dir.file_name() != Some(std::ffi::OsStr::new("models")) {
        return None;
    }
    models_dir.parent().map(Path::to_path_buf)
}

/// Run the best available local speaker diarization engine for `models_dir`.
///
/// Auto-engine dispatch:
/// 1. When all four `pyannote/community-1` artifacts are installed under
///    `models_dir` (accepting either `app_data_dir` or `{app_data_dir}/models`),
///    runs [`crate::community1::Community1Diarizer`] and returns both `turns`
///    and `Some(exclusive_turns)` with `engine: "community-1"`.
/// 2. Otherwise falls back to the upgraded P1 `segmentation-3.0 + WeSpeaker CAM++`
///    pipeline ([`SpeakerDiarizer::diarize_f32_with_cancel`]) with
///    `exclusive_turns: None` and `engine: "pyannote-3.0"`.
pub fn diarize_best_available(
    models_dir: &Path,
    samples_f32: &[f32],
    sample_rate: u32,
    max_speakers: Option<usize>,
    max_workers: Option<usize>,
    cancel: Option<&CancellationToken>,
) -> AppResult<DiarizationOutput> {
    let (seg_path, emb_path) = resolve_legacy_pyannote_paths(models_dir);
    diarize_best_available_with_legacy_paths(
        Some(models_dir),
        &seg_path,
        &emb_path,
        samples_f32,
        sample_rate,
        max_speakers,
        max_workers,
        cancel,
    )
}

/// Internal dispatcher used by STT providers that carry explicit legacy
/// `(seg_path, emb_path)` overrides alongside an optional `app_data_dir` for
/// `pyannote/community-1` discovery.
#[allow(clippy::too_many_arguments)]
pub(crate) fn diarize_best_available_with_legacy_paths(
    app_data_dir: Option<&Path>,
    seg_path: &Path,
    emb_path: &Path,
    samples_f32: &[f32],
    sample_rate: u32,
    max_speakers: Option<usize>,
    max_workers: Option<usize>,
    cancel: Option<&CancellationToken>,
) -> AppResult<DiarizationOutput> {
    if cancel.is_some_and(CancellationToken::is_cancelled) {
        return Err(AppError::Cancelled);
    }

    if let Some(c1_root) = app_data_dir.and_then(resolve_community1_app_data_dir) {
        let paths = crate::community1::Community1ModelPaths::from_app_data_dir(&c1_root);
        let mut config = crate::community1::Community1Config::default();
        config.max_speakers = max_speakers.filter(|&m| m > 0);
        if let Some(w) = max_workers {
            config.num_workers = config.num_workers.min(w.max(1)).clamp(1, 4);
        }
        let diarizer = crate::community1::Community1Diarizer::with_config(paths, config);
        match diarizer.diarize_f32_cancellable(samples_f32, sample_rate, cancel) {
            Ok(output) => {
                return Ok(DiarizationOutput {
                    turns: output.turns,
                    exclusive_turns: Some(output.exclusive_turns),
                    engine: ENGINE_COMMUNITY1,
                });
            }
            Err(AppError::Cancelled) => return Err(AppError::Cancelled),
            Err(err) => {
                let legacy_available = crate::models::is_downloaded_file(seg_path)
                    && crate::models::is_downloaded_file(emb_path);
                if legacy_available {
                    tracing::warn!(
                        fallback = ENGINE_PYANNOTE30,
                        "Community-1 diarization failed to load or run; falling back to pyannote-3.0"
                    );
                } else {
                    return Err(err);
                }
            }
        }
    }

    let fallback_cancel = CancellationToken::new();
    let effective_cancel = cancel.unwrap_or(&fallback_cancel);
    let max_spk_u32 = max_speakers.and_then(|m| u32::try_from(m).ok());
    let diarizer = SpeakerDiarizer::new(seg_path.to_path_buf(), emb_path.to_path_buf());
    let turns = diarizer.diarize_f32_with_cancel(
        samples_f32,
        sample_rate,
        max_spk_u32,
        effective_cancel,
        max_workers,
    )?;
    Ok(DiarizationOutput {
        turns,
        exclusive_turns: None,
        engine: ENGINE_PYANNOTE30,
    })
}

/// A raw speech segment (one speaker-homogeneous turn candidate) referencing
/// clean (single-speaker, non-overlap) sample index ranges in the caller's
/// buffer so no full-audio copy is retained.
#[derive(Debug, Clone)]
pub(crate) struct SpeechSegment {
    pub(crate) start: f64,
    pub(crate) end: f64,
    /// Non-overlapping sample index ranges `(start_idx, end_idx)` into
    /// `samples_i16` containing only single-speaker (clean) frames.
    pub(crate) clean_ranges: Vec<(usize, usize)>,
    /// Stitched local-track identity within a connected window chain, allowing
    /// heavily overlapped turns to inherit the clean cluster ID of the same
    /// local speaker without feeding dual-voice audio into CAM++.
    pub(crate) local_group_id: usize,
}

impl SpeechSegment {
    pub(crate) fn duration_s(&self) -> f64 {
        (self.end - self.start).max(0.0)
    }

    pub(crate) fn clean_sample_count(&self) -> usize {
        self.clean_ranges
            .iter()
            .map(|&(s, e)| e.saturating_sub(s))
            .sum()
    }

    pub(crate) fn clean_duration_s(&self, sample_rate: f64) -> f64 {
        self.clean_sample_count() as f64 / sample_rate
    }
}

/// Safe: push a speech segment if it spans a non-empty range of real audio.
///
/// `start_offset` and `end_samples` are both in **sample units** (not seconds).
/// Guards against out-of-bounds slicing when the model's frame offset lands
/// past the real audio (e.g., in zero-padded regions), and drops segments
/// whose clamped range is empty — the downstream fbank extractor panics or
/// produces NaN on zero-length input.
#[cfg(test)]
fn push_segment_if_valid(
    segments: &mut Vec<SpeechSegment>,
    start_offset: f64,
    end_samples: usize,
    samples_i16: &[i16],
    sample_rate: f64,
) {
    if !start_offset.is_finite()
        || start_offset < 0.0
        || !sample_rate.is_finite()
        || sample_rate <= 0.0
    {
        return;
    }
    let start_idx = start_offset as usize;
    let end_idx = end_samples.min(samples_i16.len());

    if start_idx >= end_idx {
        return;
    }

    segments.push(SpeechSegment {
        start: start_offset / sample_rate,
        end: end_idx as f64 / sample_rate,
        clean_ranges: vec![(start_idx, end_idx)],
        local_group_id: 0,
    });
}

/// Select the argmax powerset class index (`0..7`), ignoring non-finite logits
/// (`NaN`, `±Inf`) and falling back to class `0` (silence) when no channel is
/// finite. Avoids `f32::total_cmp` promoting `+NaN` above finite logits.
pub(crate) fn argmax_powerset_logits<I>(logits: I) -> usize
where
    I: IntoIterator<Item = f32>,
{
    let mut best_idx = 0usize;
    let mut best_val = f32::NEG_INFINITY;
    for (idx, v) in logits.into_iter().enumerate() {
        if v.is_finite() && v > best_val {
            best_val = v;
            best_idx = idx;
        }
    }
    if best_val.is_finite() { best_idx } else { 0 }
}

/// Decode a pyannote `segmentation-3.0` powerset class index (`0..=6`) into a
/// 3-speaker activity mask `[s0, s1, s2]`.
///
/// Powerset mapping:
/// - `0`: `{}` (non-speech)
/// - `1`: `{S0}`
/// - `2`: `{S1}`
/// - `3`: `{S2}`
/// - `4`: `{S0, S1}` (overlap)
/// - `5`: `{S0, S2}` (overlap)
/// - `6`: `{S1, S2}` (overlap)
pub(crate) fn decode_powerset_class(class_idx: usize) -> [bool; NUM_LOCAL_SPEAKERS] {
    match class_idx {
        1 => [true, false, false],
        2 => [false, true, false],
        3 => [false, false, true],
        4 => [true, true, false],
        5 => [true, false, true],
        6 => [false, true, true],
        _ => [false, false, false],
    }
}

/// Append a sample range `[start, end)` to a coalesced list of clean ranges.
pub(crate) fn push_clean_range(ranges: &mut Vec<(usize, usize)>, start: usize, end: usize) {
    if start >= end {
        return;
    }
    if let Some(last) = ranges.last_mut()
        && last.1 == start
    {
        last.1 = end;
    } else {
        ranges.push((start, end));
    }
}

/// L2-normalize an embedding vector in place, validating that it is non-empty
/// and contains only finite values. A zero-norm vector stays zero rather than
/// producing `NaN`.
pub(crate) fn l2_normalize(emb: &[f32]) -> AppResult<Vec<f32>> {
    if emb.is_empty() {
        return Err(AppError::stt_provider(
            "Embedding model returned an empty vector".to_string(),
        ));
    }
    if emb.iter().any(|v| !v.is_finite()) {
        return Err(AppError::stt_provider(
            "Embedding model returned non-finite values".to_string(),
        ));
    }
    let norm = emb.iter().map(|&v| v * v).sum::<f32>().sqrt();
    if !norm.is_finite() {
        return Err(AppError::stt_provider(
            "Embedding norm overflowed to non-finite".to_string(),
        ));
    }
    if norm == 0.0 {
        return Ok(vec![0.0; emb.len()]);
    }
    Ok(emb.iter().map(|&v| v / norm).collect())
}

/// Assemble final sorted [`SpeakerTurn`]s from clustered embeddable segments
/// plus any heavily/purely overlapped segments whose local-track group has a
/// clean anchor. Pure-overlap turns with no clean anchor in their local group
/// are dropped so dual-voice audio never enters CAM++ or spawns phantom IDs.
pub(crate) fn assemble_turns(
    embeddable: &[SpeechSegment],
    speaker_ids: &[usize],
    overlap_only: &[SpeechSegment],
    sample_rate: f64,
) -> Vec<SpeakerTurn> {
    let mut group_speaker_dur: HashMap<usize, HashMap<usize, f64>> = HashMap::new();
    for (seg, &speaker_id) in embeddable.iter().zip(speaker_ids.iter()) {
        *group_speaker_dur
            .entry(seg.local_group_id)
            .or_default()
            .entry(speaker_id)
            .or_insert(0.0) += seg.clean_duration_s(sample_rate);
    }
    let group_to_speaker: HashMap<usize, usize> = group_speaker_dur
        .into_iter()
        .filter_map(|(group_id, per_speaker)| {
            per_speaker
                .into_iter()
                .max_by(|a, b| a.1.total_cmp(&b.1).then_with(|| b.0.cmp(&a.0)))
                .map(|(spk, _)| (group_id, spk))
        })
        .collect();

    let mut turns: Vec<SpeakerTurn> = embeddable
        .iter()
        .zip(speaker_ids.iter())
        .map(|(seg, &speaker_id)| SpeakerTurn {
            speaker_id,
            start: seg.start,
            end: seg.end,
        })
        .collect();
    for seg in overlap_only {
        if let Some(&speaker_id) = group_to_speaker.get(&seg.local_group_id) {
            turns.push(SpeakerTurn {
                speaker_id,
                start: seg.start,
                end: seg.end,
            });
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

/// Speaker diarization using pyannote ONNX models.
///
/// Runs the three-stage pipeline:
/// 1. **Batched parallel segmentation** — `segmentation-3.0.onnx` (`B = 4` per
///    worker across a cached [`PrepackedWeights`] session pool) + deterministic
///    sliding-window seam stitching.
/// 2. **Parallel variable-length embeddings** — `knf-rs` Mel filterbank +
///    WeSpeaker `CAM++` (`B = 1` per worker, `GraphOptimizationLevel::Level3`,
///    never zero-padded) scheduled longest-first across worker threads.
/// 3. **Offline duration-weighted AHC clustering** — centroid linkage weighted
///    by clean speech duration with L2-normalized centroids, simultaneous
///    cannot-link enforcement, deferred short-turn assignment (`< 1.0 s`), and
///    duration-ranked most-similar `max_speakers` absorption.
pub struct SpeakerDiarizer {
    segmentation_path: PathBuf,
    embedding_path: PathBuf,
}

impl SpeakerDiarizer {
    /// Create a diarizer with paths to the pyannote segmentation and WeSpeaker
    /// embedding ONNX models.
    ///
    /// No models are loaded at construction time — loading happens lazily into
    /// the process-global [`DiarizerSessionCache`] on first use.
    pub fn new(segmentation_path: PathBuf, embedding_path: PathBuf) -> Self {
        Self {
            segmentation_path,
            embedding_path,
        }
    }

    /// Run speaker diarization on 16 kHz mono i16 audio.
    ///
    /// Returns a list of [`SpeakerTurn`]s with start/end timestamps and speaker IDs.
    /// Returns `Ok(vec![])` if no speech is detected. Returns `Err` if models
    /// fail to load or inference fails.
    pub fn diarize(
        &self,
        samples_i16: &[i16],
        sample_rate: u32,
        max_speakers: Option<u32>,
    ) -> AppResult<Vec<SpeakerTurn>> {
        // First statement by design: this call may lazily initialize the
        // ORT/knf C++ statics (registering their atexit destructors AFTER
        // the app's boot-time exit guard), so every path out of this
        // function must re-arm the guard — see [`set_exit_rearm_hook`].
        let _exit_rearm = ExitRearmOnDrop;
        info!(
            samples = samples_i16.len(),
            sample_rate, "Starting speaker diarization"
        );
        let cancel = CancellationToken::new();
        self.diarize_samples_inner(
            AudioSamples::I16(samples_i16),
            sample_rate,
            max_speakers,
            &cancel,
            None,
            NORMALIZE_SEG_INPUT,
            MIN_TURN_S,
            ASSIGN_THRESHOLD,
        )
    }

    /// Cancellable variant of [`Self::diarize`] on 16 kHz mono `i16` audio with
    /// an optional worker-count cap (`max_workers`).
    pub fn diarize_with_cancel(
        &self,
        samples_i16: &[i16],
        sample_rate: u32,
        max_speakers: Option<u32>,
        cancel: &CancellationToken,
        max_workers: Option<usize>,
    ) -> AppResult<Vec<SpeakerTurn>> {
        let _exit_rearm = ExitRearmOnDrop;
        info!(
            samples = samples_i16.len(),
            sample_rate,
            max_workers = ?max_workers,
            "Starting speaker diarization (i16, cancellable)"
        );
        self.diarize_samples_inner(
            AudioSamples::I16(samples_i16),
            sample_rate,
            max_speakers,
            cancel,
            max_workers,
            NORMALIZE_SEG_INPUT,
            MIN_TURN_S,
            ASSIGN_THRESHOLD,
        )
    }

    /// Zero-round-trip cancellable diarization directly on 16 kHz mono `f32`
    /// audio (`[-1.0, 1.0]`), avoiding the redundant `f32 → i16 → f32`
    /// conversion when STT providers already hold 16 kHz `f32` PCM.
    pub fn diarize_f32_with_cancel(
        &self,
        samples_f32: &[f32],
        sample_rate: u32,
        max_speakers: Option<u32>,
        cancel: &CancellationToken,
        max_workers: Option<usize>,
    ) -> AppResult<Vec<SpeakerTurn>> {
        let _exit_rearm = ExitRearmOnDrop;
        info!(
            samples = samples_f32.len(),
            sample_rate,
            max_workers = ?max_workers,
            "Starting speaker diarization (f32, cancellable)"
        );
        self.diarize_samples_inner(
            AudioSamples::F32(samples_f32),
            sample_rate,
            max_speakers,
            cancel,
            max_workers,
            NORMALIZE_SEG_INPUT,
            MIN_TURN_S,
            ASSIGN_THRESHOLD,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn diarize_samples_inner(
        &self,
        audio: AudioSamples<'_>,
        sample_rate: u32,
        max_speakers: Option<u32>,
        cancel: &CancellationToken,
        max_workers: Option<usize>,
        normalize_seg_input: bool,
        min_turn_s: f64,
        ahc_threshold: f32,
    ) -> AppResult<Vec<SpeakerTurn>> {
        if cancel.is_cancelled() {
            return Err(AppError::Cancelled);
        }

        if sample_rate != EXPECTED_SAMPLE_RATE {
            return Err(AppError::stt_provider(format!(
                "Speaker diarization requires {EXPECTED_SAMPLE_RATE} Hz audio, got {sample_rate} Hz"
            )));
        }

        if audio.is_empty() {
            return Ok(Vec::new());
        }

        let effective_workers = resolve_diarizer_worker_count(max_workers);
        let pool = global_diarizer_cache().get(
            &self.segmentation_path,
            &self.embedding_path,
            effective_workers,
        )?;

        if cancel.is_cancelled() {
            return Err(AppError::Cancelled);
        }

        // Stage 1: batched parallel segmentation + sequential seam stitching
        let segments = self.detect_speech_segments_with_pool(
            &pool,
            audio,
            sample_rate,
            effective_workers,
            cancel,
            normalize_seg_input,
        )?;
        info!(segments = segments.len(), "Segmentation stage complete");
        for (i, seg) in segments.iter().enumerate() {
            debug!(
                segment = i,
                start = format!("{:.2}", seg.start),
                end = format!("{:.2}", seg.end),
                duration = format!("{:.2}", seg.duration_s()),
                clean_samples = seg.clean_sample_count(),
                "Speech segment"
            );
        }

        if segments.is_empty() {
            return Ok(Vec::new());
        }

        // Drop sub-min_turn_s slivers BEFORE embedding/clustering: tiny slivers
        // rarely carry reliable speaker identity and waste compute.
        let mut segments: Vec<SpeechSegment> = segments
            .into_iter()
            .filter(|seg| seg.duration_s() >= min_turn_s)
            .collect();

        if segments.is_empty() {
            return Ok(Vec::new());
        }

        // Chronological order gives deterministic clustering input and ensures
        // Cluster 0 is always the first-speaking voice.
        segments.sort_by(|a, b| {
            a.start
                .total_cmp(&b.start)
                .then_with(|| a.end.total_cmp(&b.end))
                .then_with(|| a.local_group_id.cmp(&b.local_group_id))
        });

        let sr_f64 = sample_rate as f64;
        // Partition into turns with enough clean (single-speaker) speech for
        // CAM++ vs heavily/purely overlapped turns (never fed into CAM++).
        let mut embeddable: Vec<SpeechSegment> = Vec::with_capacity(segments.len());
        let mut overlap_only: Vec<SpeechSegment> = Vec::new();
        for seg in segments {
            if seg.clean_duration_s(sr_f64) >= MIN_CLEAN_EMBED_S {
                embeddable.push(seg);
            } else {
                overlap_only.push(seg);
            }
        }

        if embeddable.is_empty() {
            return Ok(Vec::new());
        }

        if cancel.is_cancelled() {
            return Err(AppError::Cancelled);
        }

        // Stage 2: Parallel variable-length fbank + CAM++ embeddings from clean frames only
        let embeddings = self.extract_embeddings_with_pool(
            &pool,
            audio,
            &embeddable,
            effective_workers,
            cancel,
        )?;
        info!(embeddings = embeddings.len(), "Embedding stage complete");

        // Stage 3: Offline duration-weighted AHC + cannot-link + deferred short turns
        let clean_durations_s: Vec<f64> = embeddable
            .iter()
            .map(|s| s.clean_duration_s(sr_f64))
            .collect();
        let total_durations_s: Vec<f64> =
            embeddable.iter().map(SpeechSegment::duration_s).collect();
        let cannot_link = build_cannot_link_pairs(&embeddable);
        let speaker_ids = cluster_speakers_ahc(
            &embeddings,
            &clean_durations_s,
            &total_durations_s,
            &cannot_link,
            ahc_threshold,
            max_speakers,
        );

        let turns = assemble_turns(&embeddable, &speaker_ids, &overlap_only, sr_f64);

        let num_speakers = turns
            .iter()
            .map(|t| t.speaker_id)
            .max()
            .map_or(0, |m| m + 1);
        info!(
            segments = embeddable.len(),
            overlap_resolved = turns.len().saturating_sub(embeddable.len()),
            embeddings = embeddings.len(),
            turns = turns.len(),
            speakers = num_speakers,
            workers = effective_workers,
            "Diarization complete (stage counts)"
        );

        Ok(turns)
    }

    /// Stage 1: Run batched pyannote segmentation (`B = 4` per worker) across
    /// overlapping 10 s windows (`HOP_FRAMES = 296` ≈ 4.995 s) in parallel via
    /// `std::thread::scope`, then decode the 7-class powerset outputs in exact
    /// chronological window order through [`SlidingWindowDecoder`].
    fn detect_speech_segments_with_pool(
        &self,
        pool: &DiarizerSessionPool,
        audio: AudioSamples<'_>,
        sample_rate: u32,
        effective_workers: usize,
        cancel: &CancellationToken,
        normalize_seg_input: bool,
    ) -> AppResult<Vec<SpeechSegment>> {
        if audio.is_empty() {
            return Ok(Vec::new());
        }
        if sample_rate != EXPECTED_SAMPLE_RATE {
            return Err(AppError::stt_provider(format!(
                "Speaker diarization requires {EXPECTED_SAMPLE_RATE} Hz audio, got {sample_rate} Hz"
            )));
        }

        let window_size = (sample_rate as usize) * 10; // 160,000 samples (10 s)
        let sr_f64 = sample_rate as f64;

        // Build overlapping sliding-window start offsets (step = HOP_SAMPLES).
        let mut chunk_starts = vec![0usize];
        let mut next_start = 0usize;
        while next_start + window_size < audio.len() {
            next_start += HOP_SAMPLES;
            chunk_starts.push(next_start);
        }

        let num_windows = chunk_starts.len();
        let num_batches = num_windows.div_ceil(SEG_BATCH_SIZE);
        let workers = effective_workers
            .min(num_batches)
            .min(pool.seg_sessions.len())
            .max(1);

        let next_batch = AtomicUsize::new(0);
        let abort = AtomicBool::new(false);
        let chunk_starts_ref = &chunk_starts;

        type WorkerMasks = Vec<(usize, Vec<[bool; NUM_LOCAL_SPEAKERS]>)>;

        let worker_results: Vec<AppResult<WorkerMasks>> = std::thread::scope(|scope| {
            let mut handles = Vec::with_capacity(workers);
            for session_mutex in pool.seg_sessions.iter().take(workers) {
                let next_batch = &next_batch;
                let abort = &abort;
                handles.push(scope.spawn(move || -> AppResult<WorkerMasks> {
                    let mut session = session_mutex
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    let mut batch_buf = vec![0.0_f32; SEG_BATCH_SIZE * window_size];
                    let mut local_out: WorkerMasks = Vec::new();

                    loop {
                        if cancel.is_cancelled() {
                            abort.store(true, Ordering::Release);
                            return Err(AppError::Cancelled);
                        }
                        if abort.load(Ordering::Acquire) {
                            return Ok(local_out);
                        }

                        let batch_idx = next_batch.fetch_add(1, Ordering::Relaxed);
                        if batch_idx >= num_batches {
                            break;
                        }

                        let win_start = batch_idx * SEG_BATCH_SIZE;
                        let win_end = (win_start + SEG_BATCH_SIZE).min(num_windows);
                        let batch_len = win_end - win_start;

                        for k in 0..batch_len {
                            let chunk_start = chunk_starts_ref[win_start + k];
                            let chunk_end = (chunk_start + window_size).min(audio.len());
                            let slot = &mut batch_buf[k * window_size..(k + 1) * window_size];
                            audio.fill_segmentation_window(
                                chunk_start,
                                chunk_end,
                                slot,
                                normalize_seg_input,
                            );
                        }

                        let input = TensorRef::from_array_view((
                            [batch_len, 1_usize, window_size],
                            &batch_buf[..batch_len * window_size],
                        ))
                        .map_err(|e| {
                            abort.store(true, Ordering::Release);
                            AppError::stt_provider(format!("Failed to create input tensor: {e}"))
                        })?;

                        let outputs = session.run(ort::inputs![input]).map_err(|e| {
                            abort.store(true, Ordering::Release);
                            AppError::stt_provider(format!("Segmentation inference failed: {e}"))
                        })?;

                        let (_, output) = outputs.iter().next().ok_or_else(|| {
                            abort.store(true, Ordering::Release);
                            AppError::stt_provider(
                                "Segmentation model returned no outputs".to_string(),
                            )
                        })?;
                        let (shape, data) = output.try_extract_tensor::<f32>().map_err(|e| {
                            abort.store(true, Ordering::Release);
                            AppError::stt_provider(format!(
                                "Failed to extract segmentation output: {e}"
                            ))
                        })?;

                        if shape.len() != 3 || shape.iter().any(|&d| d < 0) {
                            abort.store(true, Ordering::Release);
                            return Err(AppError::stt_provider(format!(
                                "Unexpected segmentation output rank/shape: {shape:?}"
                            )));
                        }
                        let shape_slice: Vec<usize> = shape.iter().map(|&d| d as usize).collect();
                        if shape_slice[0] != batch_len
                            || shape_slice[1] != SEGMENTATION_FRAMES
                            || shape_slice[2] != SEGMENTATION_CHANNELS
                        {
                            abort.store(true, Ordering::Release);
                            return Err(AppError::stt_provider(format!(
                                "Unexpected segmentation output shape: {:?} (expected [{}, {}, {}])",
                                shape_slice,
                                batch_len,
                                SEGMENTATION_FRAMES,
                                SEGMENTATION_CHANNELS
                            )));
                        }

                        let view = ArrayViewD::<f32>::from_shape(IxDyn(&shape_slice), data)
                            .map_err(|e| {
                                abort.store(true, Ordering::Release);
                                AppError::stt_provider(format!("Failed to reshape output: {e}"))
                            })?;

                        for (k, frames) in view.outer_iter().enumerate() {
                            let mut masks = Vec::with_capacity(SEGMENTATION_FRAMES);
                            for frame in frames.axis_iter(ndarray::Axis(0)) {
                                let max_index = argmax_powerset_logits(frame.iter().copied());
                                masks.push(decode_powerset_class(max_index));
                            }
                            local_out.push((win_start + k, masks));
                        }
                    }

                    Ok(local_out)
                }));
            }

            handles
                .into_iter()
                .map(|h| {
                    h.join().map_err(|_| {
                        AppError::stt_provider("Segmentation worker thread panicked".to_string())
                    })?
                })
                .collect()
        });

        if cancel.is_cancelled() {
            return Err(AppError::Cancelled);
        }

        let mut ordered_masks: Vec<Option<Vec<[bool; NUM_LOCAL_SPEAKERS]>>> =
            vec![None; num_windows];
        for res in worker_results {
            for (win_idx, masks) in res? {
                ordered_masks[win_idx] = Some(masks);
            }
        }

        let mut decoder = SlidingWindowDecoder::new(audio.len(), sr_f64);
        for (win_idx, masks_opt) in ordered_masks.into_iter().enumerate() {
            let masks = masks_opt.ok_or_else(|| {
                AppError::stt_provider(format!("Missing segmentation output for window {win_idx}"))
            })?;
            let is_last = win_idx + 1 == num_windows;
            decoder.push_window(masks, is_last);
        }

        let segments = decoder.finish();

        debug!(
            windows = num_windows,
            batches = num_batches,
            workers,
            segments = segments.len(),
            "Segmentation turn candidates"
        );

        Ok(segments)
    }

    /// Stage 2: Extract L2-normalized speaker embeddings for each speech segment
    /// using ONLY its clean (non-overlap) audio frames via parallel
    /// `knf_rs::compute_fbank` + variable-length WeSpeaker `CAM++` (`B = 1` per
    /// worker — never zero-padded!).
    fn extract_embeddings_with_pool(
        &self,
        pool: &DiarizerSessionPool,
        audio: AudioSamples<'_>,
        segments: &[SpeechSegment],
        effective_workers: usize,
        cancel: &CancellationToken,
    ) -> AppResult<Vec<Vec<f32>>> {
        if segments.is_empty() {
            return Ok(Vec::new());
        }

        // Longest-processing-time-first (LPT) work order keeps threads balanced
        // when variable-length turns range from 0.25 s to 30+ s.
        let mut work_order: Vec<usize> = (0..segments.len()).collect();
        work_order.sort_unstable_by(|&a, &b| {
            segments[b]
                .clean_sample_count()
                .cmp(&segments[a].clean_sample_count())
                .then_with(|| a.cmp(&b))
        });

        let workers = effective_workers
            .min(segments.len())
            .min(pool.emb_sessions.len())
            .max(1);
        let next_job = AtomicUsize::new(0);
        let abort = AtomicBool::new(false);
        let work_order_ref = &work_order;

        type WorkerEmbs = Vec<(usize, Vec<f32>)>;

        let worker_results: Vec<AppResult<WorkerEmbs>> = std::thread::scope(|scope| {
            let mut handles = Vec::with_capacity(workers);
            for session_mutex in pool.emb_sessions.iter().take(workers) {
                let next_job = &next_job;
                let abort = &abort;
                handles.push(scope.spawn(move || -> AppResult<WorkerEmbs> {
                    let mut session = session_mutex
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    let mut samples_f32: Vec<f32> = Vec::new();
                    let mut local_out: WorkerEmbs = Vec::new();

                    loop {
                        if cancel.is_cancelled() {
                            abort.store(true, Ordering::Release);
                            return Err(AppError::Cancelled);
                        }
                        if abort.load(Ordering::Acquire) {
                            return Ok(local_out);
                        }

                        let job = next_job.fetch_add(1, Ordering::Relaxed);
                        if job >= work_order_ref.len() {
                            break;
                        }
                        let seg_idx = work_order_ref[job];
                        let seg = &segments[seg_idx];

                        let clean_len = seg.clean_sample_count();
                        if clean_len == 0 {
                            abort.store(true, Ordering::Release);
                            return Err(AppError::stt_provider(
                                "Segment passed to embedding extraction has no clean audio"
                                    .to_string(),
                            ));
                        }

                        audio.gather_fbank_f32(&seg.clean_ranges, &mut samples_f32);

                        // Compute 80-dim Mel filterbank features in parallel across workers.
                        let features = knf_rs::compute_fbank(&samples_f32).map_err(|e| {
                            samples_f32.zeroize();
                            abort.store(true, Ordering::Release);
                            AppError::stt_provider(format!("fbank computation failed: {e}"))
                        })?;
                        samples_f32.zeroize();
                        let feat_shape = features.shape().to_vec(); // [frames, 80]
                        if feat_shape.len() != 2 || feat_shape[0] == 0 || feat_shape[1] == 0 {
                            abort.store(true, Ordering::Release);
                            return Err(AppError::stt_provider(format!(
                                "Unexpected fbank feature shape: {feat_shape:?}"
                            )));
                        }
                        let feat_data = Zeroizing::new(features.into_raw_vec_and_offset().0);

                        // Variable-length B=1 input [1, frames, 80] — NEVER zero-pad CAM++!
                        let input = TensorRef::from_array_view((
                            [1_usize, feat_shape[0], feat_shape[1]],
                            feat_data.as_slice(),
                        ))
                        .map_err(|e| {
                            abort.store(true, Ordering::Release);
                            AppError::stt_provider(format!("Failed to create embedding input: {e}"))
                        })?;

                        let outputs = session.run(ort::inputs!["feats" => input]).map_err(|e| {
                            abort.store(true, Ordering::Release);
                            AppError::stt_provider(format!("Embedding inference failed: {e}"))
                        })?;

                        let emb_output = outputs.get("embs").ok_or_else(|| {
                            abort.store(true, Ordering::Release);
                            AppError::stt_provider(
                                "Embedding model missing 'embs' output".to_string(),
                            )
                        })?;

                        let (_, data) = emb_output.try_extract_tensor::<f32>().map_err(|e| {
                            abort.store(true, Ordering::Release);
                            AppError::stt_provider(format!("Failed to extract embedding: {e}"))
                        })?;

                        let normalized = l2_normalize(data).inspect_err(|_| {
                            abort.store(true, Ordering::Release);
                        })?;
                        local_out.push((seg_idx, normalized));
                    }

                    Ok(local_out)
                }));
            }

            handles
                .into_iter()
                .map(|h| {
                    h.join().map_err(|_| {
                        AppError::stt_provider("Embedding worker thread panicked".to_string())
                    })?
                })
                .collect()
        });

        if cancel.is_cancelled() {
            return Err(AppError::Cancelled);
        }

        let mut ordered_embs: Vec<Option<Vec<f32>>> = vec![None; segments.len()];
        for res in worker_results {
            for (seg_idx, emb) in res? {
                ordered_embs[seg_idx] = Some(emb);
            }
        }

        let mut expected_dim: Option<usize> = None;
        let mut embeddings = Vec::with_capacity(segments.len());
        for (idx, emb_opt) in ordered_embs.into_iter().enumerate() {
            let emb = emb_opt.ok_or_else(|| {
                AppError::stt_provider(format!("Missing embedding output for segment {idx}"))
            })?;
            match expected_dim {
                None => expected_dim = Some(emb.len()),
                Some(dim) if dim != emb.len() => {
                    return Err(AppError::stt_provider(format!(
                        "Inconsistent embedding dimension: expected {dim}, got {}",
                        emb.len()
                    )));
                }
                _ => {}
            }
            embeddings.push(emb);
        }

        Ok(embeddings)
    }
}

/// Per-track turn accumulator inside [`SlidingWindowDecoder`].
#[derive(Default)]
struct TrackState {
    open: bool,
    start_sample: usize,
    end_sample: usize,
    silence_run: usize,
    clean_ranges: Vec<(usize, usize)>,
    pending_run: usize,
    pending_start: usize,
    pending_clean: Vec<(usize, usize)>,
    group_id: usize,
}

impl TrackState {
    fn new(group_id: usize) -> Self {
        Self {
            group_id,
            ..Self::default()
        }
    }

    fn flush(&mut self, total_samples: usize, sample_rate: f64, out: &mut Vec<SpeechSegment>) {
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
                out.push(SpeechSegment {
                    start: start_idx as f64 / sample_rate,
                    end: end_idx as f64 / sample_rate,
                    clean_ranges,
                    local_group_id: self.group_id,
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
    }
}

/// Find the optimal 1-to-1 bijection mapping previous window's 3 local speakers
/// to the next window's 3 local speakers over their 293-frame shared overlap.
/// Returns `(perm, scores)` where `perm[prev] = next` and `scores[prev]` is the
/// number of shared active frames for that matched pair.
pub(crate) fn match_overlap_tracks(
    prev_overlap: &[[bool; NUM_LOCAL_SPEAKERS]],
    next_overlap: &[[bool; NUM_LOCAL_SPEAKERS]],
) -> ([usize; NUM_LOCAL_SPEAKERS], [usize; NUM_LOCAL_SPEAKERS]) {
    let mut matrix = [[0usize; NUM_LOCAL_SPEAKERS]; NUM_LOCAL_SPEAKERS];
    let len = prev_overlap.len().min(next_overlap.len());
    for i in 0..len {
        let p_mask = prev_overlap[i];
        let n_mask = next_overlap[i];
        for p in 0..NUM_LOCAL_SPEAKERS {
            if !p_mask[p] {
                continue;
            }
            for n in 0..NUM_LOCAL_SPEAKERS {
                if n_mask[n] {
                    matrix[p][n] += 1;
                }
            }
        }
    }

    // All 3! = 6 permutations in lexicographic order (deterministic tie-break).
    const PERMS: [[usize; 3]; 6] = [
        [0, 1, 2],
        [0, 2, 1],
        [1, 0, 2],
        [1, 2, 0],
        [2, 0, 1],
        [2, 1, 0],
    ];

    let mut best_perm = PERMS[0];
    let mut best_total = 0usize;
    for perm in PERMS {
        let total = matrix[0][perm[0]] + matrix[1][perm[1]] + matrix[2][perm[2]];
        if total > best_total {
            best_total = total;
            best_perm = perm;
        }
    }

    let scores = [
        matrix[0][best_perm[0]],
        matrix[1][best_perm[1]],
        matrix[2][best_perm[2]],
    ];
    (best_perm, scores)
}

/// Streaming decoder over overlapping 10 s pyannote windows (`HOP_FRAMES = 296`).
///
/// Each window owns a strictly contiguous slice of global frames:
/// - Window 0: `0..SEAM_IN_PREV` (or `0..SEGMENTATION_FRAMES` if single window)
/// - Middle windows: `SEAM_IN_NEXT..SEAM_IN_PREV`
/// - Final window (when >1 windows): `SEAM_IN_NEXT..SEGMENTATION_FRAMES`
///
/// At every seam (`w -> w + 1`), local speaker tracks are matched across the
/// 293-frame shared overlap via [`match_overlap_tracks`]: tracks with at least
/// [`MIN_SEAM_OVERLAP_FRAMES`] shared activity continue seamlessly across the
/// seam (zero boundary gap, zero `<0.5 s` sliver drop); unlinked tracks flush
/// cleanly so unrelated speakers in different windows never fuse.
struct SlidingWindowDecoder {
    total_samples: usize,
    sample_rate: f64,
    window_count: usize,
    prev_frames: Option<Vec<[bool; NUM_LOCAL_SPEAKERS]>>,
    tracks: [TrackState; NUM_LOCAL_SPEAKERS],
    next_group_id: usize,
    segments: Vec<SpeechSegment>,
}

impl SlidingWindowDecoder {
    fn new(total_samples: usize, sample_rate: f64) -> Self {
        Self {
            total_samples,
            sample_rate,
            window_count: 0,
            prev_frames: None,
            tracks: [TrackState::new(0), TrackState::new(1), TrackState::new(2)],
            next_group_id: NUM_LOCAL_SPEAKERS,
            segments: Vec::new(),
        }
    }

    fn push_window(&mut self, frames: Vec<[bool; NUM_LOCAL_SPEAKERS]>, is_last: bool) {
        let win_idx = self.window_count;
        self.window_count += 1;

        let local_start = if win_idx == 0 {
            0
        } else {
            // Align prev_frames[HOP_FRAMES..] with frames[..OVERLAP_FRAMES]
            // and remap/flush tracks across the seam before consuming frames
            // starting at SEAM_IN_NEXT.
            if let Some(prev) = self.prev_frames.as_ref() {
                let prev_overlap = &prev[HOP_FRAMES.min(prev.len())..];
                let next_overlap = &frames[..OVERLAP_FRAMES.min(frames.len())];
                let (perm, scores) = match_overlap_tracks(prev_overlap, next_overlap);

                let mut new_tracks = [
                    TrackState::new(self.next_group_id),
                    TrackState::new(self.next_group_id + 1),
                    TrackState::new(self.next_group_id + 2),
                ];
                self.next_group_id += NUM_LOCAL_SPEAKERS;

                for p in 0..NUM_LOCAL_SPEAKERS {
                    let n = perm[p];
                    if scores[p] >= MIN_SEAM_OVERLAP_FRAMES {
                        // Same local speaker continues across the seam.
                        let carried = std::mem::take(&mut self.tracks[p]);
                        new_tracks[n] = carried;
                    } else {
                        // No overlap match: flush any open turn so local slots
                        // never leak across unrelated windows.
                        self.tracks[p].flush(
                            self.total_samples,
                            self.sample_rate,
                            &mut self.segments,
                        );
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
            self.step_frame(mask, f_start, f_end);
        }

        self.prev_frames = Some(frames);
    }

    fn step_frame(&mut self, mask: [bool; NUM_LOCAL_SPEAKERS], f_start: usize, f_end: usize) {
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
                // Any inactive frame resets pending onset so isolated 1–2 frame
                // flickers separated by silence never accumulate into a fake turn.
                track.pending_run = 0;
                track.pending_clean.clear();
                if track.open {
                    track.silence_run += 1;
                    if track.silence_run >= SILENCE_CLOSE_FRAMES {
                        track.flush(self.total_samples, self.sample_rate, &mut self.segments);
                    }
                }
            }
        }
    }

    fn finish(mut self) -> Vec<SpeechSegment> {
        for track in &mut self.tracks {
            track.flush(self.total_samples, self.sample_rate, &mut self.segments);
        }
        self.segments
    }
}

/// Normalize an `Array1<f32>` to unit L2 norm in place (leaving zero-norm
/// vectors untouched rather than producing `NaN`).
fn normalize_array1_in_place(v: &mut Array1<f32>) {
    let norm = v.dot(v).sqrt();
    if norm.is_finite() && norm > 0.0 {
        for x in v.iter_mut() {
            *x /= norm;
        }
    }
}

/// Build symmetric cannot-link pairs `(i, j)` (`i < j`) for speech segments
/// whose spans co-occur simultaneously by at least [`CANNOT_LINK_MIN_OVERLAP_S`]
/// on distinct local speaker tracks (`local_group_id`).
pub(crate) fn build_cannot_link_pairs(segments: &[SpeechSegment]) -> Vec<(usize, usize)> {
    let mut pairs = Vec::new();
    for i in 0..segments.len() {
        for j in (i + 1)..segments.len() {
            if segments[j].start >= segments[i].end {
                break;
            }
            let overlap =
                segments[i].end.min(segments[j].end) - segments[i].start.max(segments[j].start);
            if overlap >= CANNOT_LINK_MIN_OVERLAP_S
                && segments[i].local_group_id != segments[j].local_group_id
            {
                pairs.push((i, j));
            }
        }
    }
    pairs
}

/// Cluster state for offline duration-weighted Agglomerative Hierarchical
/// Clustering (AHC) with L2-normalized centroids and cannot-link constraints.
#[derive(Debug, Clone)]
struct AhcCluster {
    /// Unit L2-normalized centroid weighted by `clean_duration_s`.
    centroid: Array1<f32>,
    /// Total clean (non-overlap) speech duration used to weight centroid merges.
    clean_duration_s: f64,
    /// Total speech duration (including overlap) used to rank dominant speakers.
    total_duration_s: f64,
    /// Number of member segments currently in this cluster.
    weight: usize,
    /// Member segment indices (used for deterministic earliest-speaker ordering
    /// and cannot-link checks during deferred short-turn assignment).
    members: Vec<usize>,
    /// Cluster IDs that cannot be merged with this cluster due to simultaneous
    /// speech co-occurrence.
    cannot_link: HashSet<usize>,
}

/// Merge AHC cluster `from` into `to` using clean-duration-weighted centroid
/// averaging followed by L2 normalization, propagating cannot-link edges.
fn merge_ahc_clusters(clusters: &mut HashMap<usize, AhcCluster>, to: usize, from: usize) {
    let from_cluster = clusters.remove(&from).expect("absorbed AHC cluster exists");

    // Rewire every neighbor that referenced `from` in its cannot-link set so it
    // now references `to` (ignoring self-links if any).
    let from_cl: Vec<usize> = from_cluster.cannot_link.iter().copied().collect();
    for neighbor in &from_cl {
        if let Some(nc) = clusters.get_mut(neighbor) {
            nc.cannot_link.remove(&from);
            if *neighbor != to {
                nc.cannot_link.insert(to);
            }
        }
    }

    let to_cluster = clusters.get_mut(&to).expect("surviving AHC cluster exists");
    let w_to = to_cluster.clean_duration_s.max(1e-6) as f32;
    let w_from = from_cluster.clean_duration_s.max(1e-6) as f32;
    let total_w = w_to + w_from;
    for (c, &f) in to_cluster
        .centroid
        .iter_mut()
        .zip(from_cluster.centroid.iter())
    {
        *c = (*c * w_to + f * w_from) / total_w;
    }
    normalize_array1_in_place(&mut to_cluster.centroid);

    to_cluster.clean_duration_s += from_cluster.clean_duration_s;
    to_cluster.total_duration_s += from_cluster.total_duration_s;
    to_cluster.weight += from_cluster.weight;
    to_cluster.members.extend(from_cluster.members);
    to_cluster.cannot_link.remove(&from);
    for neighbor in from_cl {
        if neighbor != to && neighbor != from {
            to_cluster.cannot_link.insert(neighbor);
        }
    }
}

/// Cap AHC cluster count to at most `target` by protecting the `target`
/// dominant clusters (ranked by total speech duration desc, weight desc, id
/// asc) and absorbing each remaining cluster into its most-similar
/// non-conflicting protected cluster (falling back to most-similar protected
/// cluster only if all protected clusters have a cannot-link constraint).
fn merge_ahc_to_limit(clusters: &mut HashMap<usize, AhcCluster>, target: usize) {
    if target == 0 || clusters.len() <= target {
        return;
    }

    let mut ranked: Vec<(usize, f64, usize)> = clusters
        .iter()
        .map(|(&id, c)| (id, c.total_duration_s, c.weight))
        .collect();
    ranked.sort_unstable_by(|a, b| {
        b.1.total_cmp(&a.1)
            .then_with(|| b.2.cmp(&a.2))
            .then_with(|| a.0.cmp(&b.0))
    });

    let mut protected: Vec<usize> = ranked.iter().take(target).map(|&(id, _, _)| id).collect();
    protected.sort_unstable();

    let best_protected_sim = |clusters: &HashMap<usize, AhcCluster>, u_id: usize| -> f32 {
        let u = &clusters[&u_id];
        let mut best_allowed = f32::NEG_INFINITY;
        let mut best_any = f32::NEG_INFINITY;
        for &p_id in &protected {
            let sim = cosine_similarity(&u.centroid, &clusters[&p_id].centroid);
            if sim > best_any {
                best_any = sim;
            }
            if !u.cannot_link.contains(&p_id) && sim > best_allowed {
                best_allowed = sim;
            }
        }
        if best_allowed.is_finite() {
            best_allowed
        } else {
            best_any
        }
    };

    let mut unprotected: Vec<(usize, f32)> = ranked
        .iter()
        .skip(target)
        .map(|&(u_id, _, _)| (u_id, best_protected_sim(clusters, u_id)))
        .collect();
    unprotected.sort_unstable_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));

    for (u_id, _) in unprotected {
        let mut best_allowed: Option<(usize, f32)> = None;
        let mut best_any: Option<(usize, f32)> = None;
        for &p_id in &protected {
            let sim = cosine_similarity(&clusters[&u_id].centroid, &clusters[&p_id].centroid);
            if best_any.is_none_or(|(_, s)| sim > s) {
                best_any = Some((p_id, sim));
            }
            if !clusters[&u_id].cannot_link.contains(&p_id)
                && best_allowed.is_none_or(|(_, s)| sim > s)
            {
                best_allowed = Some((p_id, sim));
            }
        }
        if let Some((p_id, sim)) = best_allowed.or(best_any) {
            debug!(
                surviving = p_id,
                absorbed = u_id,
                similarity = format!("{:.4}", sim),
                clusters = clusters.len(),
                "Capping AHC speaker count (duration-ranked most-similar absorption)"
            );
            merge_ahc_clusters(clusters, p_id, u_id);
        }
    }
}

/// Stage 3: Offline duration-weighted Agglomerative Hierarchical Clustering
/// (centroid linkage with L2-normalized centroids) + simultaneous cannot-link
/// enforcement + deferred short-turn (`< 1.0 s`) assignment + duration-ranked
/// `max_speakers` cap.
pub(crate) fn cluster_speakers_ahc(
    embeddings: &[Vec<f32>],
    clean_durations_s: &[f64],
    total_durations_s: &[f64],
    cannot_link_pairs: &[(usize, usize)],
    threshold: f32,
    max_speakers: Option<u32>,
) -> Vec<usize> {
    let n = embeddings.len();
    if n == 0 {
        return Vec::new();
    }

    let norm_embs: Vec<Array1<f32>> = embeddings
        .iter()
        .map(|emb| {
            let norm = l2_normalize(emb).unwrap_or_else(|_| vec![0.0; emb.len()]);
            Array1::from_vec(norm)
        })
        .collect();

    // Symmetric per-segment cannot-link adjacency list.
    let mut seg_cl: Vec<HashSet<usize>> = vec![HashSet::new(); n];
    for &(a, b) in cannot_link_pairs {
        if a < n && b < n && a != b {
            seg_cl[a].insert(b);
            seg_cl[b].insert(a);
        }
    }

    // Seed AHC only with long turns (clean_duration_s >= AHC_SEED_MIN_CLEAN_S);
    // fall back to all turns when no turn reaches the threshold.
    let mut long_indices: Vec<usize> = Vec::with_capacity(n);
    let mut short_indices: Vec<usize> = Vec::new();
    for i in 0..n {
        let clean_dur = clean_durations_s.get(i).copied().unwrap_or(1.0);
        if clean_dur >= AHC_SEED_MIN_CLEAN_S {
            long_indices.push(i);
        } else {
            short_indices.push(i);
        }
    }
    if long_indices.is_empty() {
        long_indices = (0..n).collect();
        short_indices.clear();
    }
    let long_set: HashSet<usize> = long_indices.iter().copied().collect();

    let mut clusters: HashMap<usize, AhcCluster> = HashMap::with_capacity(long_indices.len());
    for &idx in &long_indices {
        let clean_dur = clean_durations_s.get(idx).copied().unwrap_or(1.0).max(1e-6);
        let total_dur = total_durations_s
            .get(idx)
            .copied()
            .unwrap_or(clean_dur)
            .max(0.0);
        let cl: HashSet<usize> = seg_cl[idx]
            .iter()
            .copied()
            .filter(|other| long_set.contains(other))
            .collect();
        clusters.insert(
            idx,
            AhcCluster {
                centroid: norm_embs[idx].clone(),
                clean_duration_s: clean_dur,
                total_duration_s: total_dur,
                weight: 1,
                members: vec![idx],
                cannot_link: cl,
            },
        );
    }

    // Offline AHC loop: iteratively merge the highest-similarity pair not
    // barred by cannot-link constraints while similarity > threshold.
    loop {
        if clusters.len() < 2 {
            break;
        }
        let mut ids: Vec<usize> = clusters.keys().copied().collect();
        ids.sort_unstable();

        let mut best_pair: Option<(usize, usize, f32)> = None;
        for i in 0..ids.len() {
            let id_a = ids[i];
            let c_a = &clusters[&id_a];
            for &id_b in &ids[(i + 1)..] {
                if c_a.cannot_link.contains(&id_b) {
                    continue;
                }
                let sim = cosine_similarity(&c_a.centroid, &clusters[&id_b].centroid);
                if sim > threshold && best_pair.is_none_or(|(_, _, best_sim)| sim > best_sim) {
                    best_pair = Some((id_a, id_b, sim));
                }
            }
        }

        match best_pair {
            Some((id_to, id_from, sim)) => {
                debug!(
                    speaker_a = id_to,
                    speaker_b = id_from,
                    similarity = format!("{:.4}", sim),
                    "AHC duration-weighted cluster merge"
                );
                merge_ahc_clusters(&mut clusters, id_to, id_from);
            }
            None => break,
        }
    }

    // Enforce max_speakers cap on converged clusters (0 treated as no-limit).
    let effective_max = max_speakers.filter(|&m| m > 0).map(|m| m as usize);
    if let Some(max) = effective_max
        && clusters.len() > max
    {
        merge_ahc_to_limit(&mut clusters, max);
    }

    // Deferred short-turn assignment against converged centroids, respecting
    // cannot-link constraints so backchannels overlapping Speaker A land on
    // Speaker B instead of Speaker A.
    let mut next_new_id = n;
    for &seg_idx in &short_indices {
        let mut candidate_ids: Vec<usize> = clusters.keys().copied().collect();
        candidate_ids.sort_unstable();

        let mut best_allowed: Option<(usize, f32)> = None;
        let mut best_any: Option<(usize, f32)> = None;
        for cid in candidate_ids {
            let c = &clusters[&cid];
            let sim = cosine_similarity(&norm_embs[seg_idx], &c.centroid);
            if best_any.is_none_or(|(_, s)| sim > s) {
                best_any = Some((cid, sim));
            }
            let conflicts = c.members.iter().any(|m| seg_cl[seg_idx].contains(m));
            if !conflicts && best_allowed.is_none_or(|(_, s)| sim > s) {
                best_allowed = Some((cid, sim));
            }
        }

        if let Some((cid, _)) = best_allowed {
            let c = clusters.get_mut(&cid).expect("target cluster exists");
            c.members.push(seg_idx);
            c.weight += 1;
            c.total_duration_s += total_durations_s
                .get(seg_idx)
                .copied()
                .unwrap_or(0.0)
                .max(0.0);
        } else if effective_max.is_none_or(|max| clusters.len() < max) {
            // Room under max_speakers (or unconstrained) and every existing
            // cluster overlaps this turn simultaneously: spawn a dedicated cluster.
            let id = next_new_id;
            next_new_id += 1;
            let clean_dur = clean_durations_s
                .get(seg_idx)
                .copied()
                .unwrap_or(0.25)
                .max(1e-6);
            let total_dur = total_durations_s
                .get(seg_idx)
                .copied()
                .unwrap_or(clean_dur)
                .max(0.0);
            clusters.insert(
                id,
                AhcCluster {
                    centroid: norm_embs[seg_idx].clone(),
                    clean_duration_s: clean_dur,
                    total_duration_s: total_dur,
                    weight: 1,
                    members: vec![seg_idx],
                    cannot_link: HashSet::new(),
                },
            );
        } else if let Some((cid, _)) = best_any {
            let c = clusters.get_mut(&cid).expect("fallback cluster exists");
            c.members.push(seg_idx);
            c.weight += 1;
            c.total_duration_s += total_durations_s
                .get(seg_idx)
                .copied()
                .unwrap_or(0.0)
                .max(0.0);
        }
    }

    // Renumber surviving clusters 0, 1, 2, ... deterministically ordered by each
    // cluster's earliest member segment index so Speaker 0 is always the
    // first-speaking voice.
    let mut ordered_clusters: Vec<(usize, usize)> = clusters
        .iter()
        .map(|(&cid, c)| (cid, c.members.iter().copied().min().unwrap_or(cid)))
        .collect();
    ordered_clusters.sort_unstable_by(|a, b| a.1.cmp(&b.1).then_with(|| a.0.cmp(&b.0)));

    let mut assignments = vec![0usize; n];
    for (new_id, (cid, _)) in ordered_clusters.iter().enumerate() {
        for &seg_idx in &clusters[cid].members {
            assignments[seg_idx] = new_id;
        }
    }

    debug!(
        embeddings = n,
        long_seeds = long_indices.len(),
        deferred_short = short_indices.len(),
        cannot_link_edges = cannot_link_pairs.len(),
        final_clusters = ordered_clusters.len(),
        "Offline AHC clustering complete"
    );

    assignments
}

/// Convenience wrapper for clustering with uniform clean/total durations and no
/// cannot-link pairs (retained for existing unit tests).
#[cfg(test)]
fn cluster_speakers_with_durations(
    embeddings: &[Vec<f32>],
    durations_s: &[f64],
    threshold: f32,
    max_speakers: Option<u32>,
) -> Vec<usize> {
    cluster_speakers_ahc(
        embeddings,
        durations_s,
        durations_s,
        &[],
        threshold,
        max_speakers,
    )
}

#[cfg(test)]
fn cluster_speakers(
    embeddings: &[Vec<f32>],
    threshold: f32,
    max_speakers: Option<u32>,
) -> Vec<usize> {
    let durations = vec![1.0; embeddings.len()];
    cluster_speakers_with_durations(embeddings, &durations, threshold, max_speakers)
}

/// Legacy cluster struct retained for v0.93.4 unit-test coverage of
/// `merge_weighted` and `merge_to_limit`.
#[cfg(test)]
#[derive(Debug, Clone)]
struct Cluster {
    centroid: Array1<f32>,
    weight: usize,
    duration_s: f64,
}

/// Deterministic enumeration of cluster pairs, ordered (min_id, max_id).
#[cfg(test)]
fn sorted_cluster_pairs(clusters: &HashMap<usize, Cluster>) -> Vec<(usize, usize)> {
    if clusters.len() < 2 {
        return Vec::new();
    }
    let mut ids: Vec<usize> = clusters.keys().copied().collect();
    ids.sort_unstable();
    let mut pairs = Vec::with_capacity(ids.len() * (ids.len() - 1) / 2);
    for i in 0..ids.len() {
        for j in (i + 1)..ids.len() {
            pairs.push((ids[i], ids[j]));
        }
    }
    pairs
}

/// Merge cluster `from` into cluster `to`, combining centroids by member weight.
#[cfg(test)]
fn merge_weighted(
    clusters: &mut HashMap<usize, Cluster>,
    assignments: &mut [usize],
    to: usize,
    from: usize,
) {
    let from_cluster = clusters.remove(&from).expect("absorbed cluster exists");
    let to_cluster = clusters.get_mut(&to).expect("surviving cluster exists");

    let total = (to_cluster.weight + from_cluster.weight) as f32;
    let to_w = to_cluster.weight as f32;
    let from_w = from_cluster.weight as f32;
    for (c, &f) in to_cluster
        .centroid
        .iter_mut()
        .zip(from_cluster.centroid.iter())
    {
        *c = (*c * to_w + f * from_w) / total;
    }
    to_cluster.weight += from_cluster.weight;
    to_cluster.duration_s += from_cluster.duration_s;

    for a in assignments.iter_mut() {
        if *a == from {
            *a = to;
        }
    }

    debug!(
        surviving = to,
        absorbed = from,
        weight = to_cluster.weight,
        "Weighted cluster merge"
    );
}

/// Merge centroids with cosine similarity above `merge_threshold`.
/// Reassigns affected segments to the surviving centroid.
#[cfg(test)]
#[allow(dead_code)]
fn merge_similar_centroids(
    clusters: &mut HashMap<usize, Cluster>,
    assignments: &mut [usize],
    merge_threshold: f32,
) {
    loop {
        let mut best_merge: Option<(usize, usize, f32)> = None; // (id_to, id_from, similarity)

        for (id_a, id_b) in sorted_cluster_pairs(clusters) {
            let sim = cosine_similarity(&clusters[&id_a].centroid, &clusters[&id_b].centroid);
            if sim > merge_threshold {
                // Deterministic tie-break: pairs are enumerated in sorted
                // (min_id, max_id) order and only strictly greater similarity
                // replaces the incumbent.
                if best_merge.is_none() || sim > best_merge.unwrap().2 {
                    best_merge = Some((id_a, id_b, sim));
                }
            }
        }

        match best_merge {
            Some((id_to, id_from, sim)) => {
                debug!(
                    speaker_a = id_to,
                    speaker_b = id_from,
                    similarity = format!("{:.4}", sim),
                    "Merging similar speaker centroids"
                );
                merge_weighted(clusters, assignments, id_to, id_from);
            }
            None => break,
        }
    }
}

/// Cap cluster count to at most `target` by protecting the `target` dominant
/// clusters (ranked by total speech duration descending, then member count
/// descending, then cluster ID ascending) and absorbing every remaining
/// unprotected cluster into its **most-similar** protected cluster.
///
/// Protected clusters are never merged into each other (preventing the
/// conglomerate chain-collapse), and absorbing unprotected clusters into their
/// *most-similar* protected cluster (in descending order of best match
/// confidence) ensures outlier turns of Speaker A fold into Speaker A rather
/// than Speaker B.
#[cfg(test)]
fn merge_to_limit(
    clusters: &mut HashMap<usize, Cluster>,
    assignments: &mut [usize],
    target: usize,
) {
    if target == 0 || clusters.len() <= target {
        return;
    }

    // Rank clusters deterministically: total speech duration desc, weight desc, id asc.
    let mut ranked: Vec<(usize, f64, usize)> = clusters
        .iter()
        .map(|(&id, c)| (id, c.duration_s, c.weight))
        .collect();
    ranked.sort_unstable_by(|a, b| {
        b.1.total_cmp(&a.1)
            .then_with(|| b.2.cmp(&a.2))
            .then_with(|| a.0.cmp(&b.0))
    });

    // Protected dominant voices (sorted ascending so similarity ties pick lowest ID).
    let mut protected: Vec<usize> = ranked.iter().take(target).map(|&(id, _, _)| id).collect();
    protected.sort_unstable();

    // Unprotected clusters sorted by highest initial match to any protected cluster
    // (tie-break lowest ID) so high-confidence fragments reinforce centroids first.
    let mut unprotected: Vec<(usize, f32)> = ranked
        .iter()
        .skip(target)
        .map(|&(u_id, _, _)| {
            let best_sim = protected
                .iter()
                .map(|&p_id| {
                    cosine_similarity(&clusters[&u_id].centroid, &clusters[&p_id].centroid)
                })
                .fold(f32::NEG_INFINITY, f32::max);
            (u_id, best_sim)
        })
        .collect();
    unprotected.sort_unstable_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));

    for (u_id, _) in unprotected {
        let mut best_target: Option<(usize, f32)> = None;
        for &p_id in &protected {
            let sim = cosine_similarity(&clusters[&u_id].centroid, &clusters[&p_id].centroid);
            if best_target.is_none_or(|(_, best_sim)| sim > best_sim) {
                best_target = Some((p_id, sim));
            }
        }
        if let Some((p_id, sim)) = best_target {
            debug!(
                surviving = p_id,
                absorbed = u_id,
                similarity = format!("{:.4}", sim),
                clusters = clusters.len(),
                "Capping speaker count (most-similar protected absorption)"
            );
            merge_weighted(clusters, assignments, p_id, u_id);
        }
    }
}

fn cosine_similarity(a: &Array1<f32>, b: &Array1<f32>) -> f32 {
    if a.len() != b.len() || a.is_empty() {
        return 0.0;
    }
    let dot = a.dot(b);
    let norm_a = a.dot(a).sqrt();
    let norm_b = b.dot(b).sqrt();
    if !dot.is_finite()
        || !norm_a.is_finite()
        || !norm_b.is_finite()
        || norm_a == 0.0
        || norm_b == 0.0
    {
        return 0.0;
    }
    (dot / (norm_a * norm_b)).clamp(-1.0, 1.0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ort::value::Tensor;
    use std::cmp::Ordering;
    use std::path::PathBuf;
    // Aliased to avoid colliding with `std::cmp::Ordering`.
    use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};

    /// The re-arm hook round-trips: set → fired on demand, unset → no-op.
    /// (The Drop-guard wiring inside `diarize` is pinned structurally by
    /// the src-tauri restart tests' cross-crate contract test — firing the
    /// real hook here would need the app's guard, which must never be
    /// registered in a test process.)
    #[test]
    fn exit_rearm_hook_fires_when_set() {
        static FIRED: AtomicUsize = AtomicUsize::new(0);
        fn count_hook() {
            FIRED.fetch_add(1, AtomicOrdering::SeqCst);
        }
        run_exit_rearm_hook(); // unset: no-op, must not panic
        assert_eq!(FIRED.load(AtomicOrdering::SeqCst), 0);
        set_exit_rearm_hook(count_hook);
        run_exit_rearm_hook();
        run_exit_rearm_hook();
        // NOT an exact count: libtest runs tests in parallel threads, and
        // ungated tests in this module call `diarize` (e.g.
        // `diarizer_missing_models_returns_error`), whose Drop guard fires
        // whatever hook is registered at that instant — a concurrent hit
        // during the window above would push the count past 2.
        assert!(
            FIRED.load(AtomicOrdering::SeqCst) >= 2,
            "the hook must fire once per run_exit_rearm_hook call"
        );
        // Restore the unset state for any test that runs after this one.
        set_exit_rearm_hook(noop_hook);
    }

    fn noop_hook() {}

    /// `diarize` must instantiate the re-arm Drop guard as its FIRST
    /// action — the structural pin that every path through diarization
    /// re-arms the app's exit guard (early returns, errors, and panics
    /// included). Comment-stripped source, per the restart.rs pin style.
    #[test]
    fn diarize_instantiates_the_rearm_drop_guard_first() {
        let code: String = include_str!("diarization.rs")
            .lines()
            .filter(|l| {
                let t = l.trim_start();
                !(t.starts_with("///") || t.starts_with("//!") || t.starts_with("//"))
            })
            .collect::<Vec<_>>()
            .join("\n");
        let body = code
            .split("pub fn diarize(")
            .nth(1)
            .and_then(|rest| rest.split("info!(").next())
            .expect("diarize body must exist");
        assert!(
            body.contains("let _exit_rearm = ExitRearmOnDrop;"),
            "diarize must hold the ExitRearmOnDrop guard before any other statement"
        );
    }

    /// ORT exit-abort investigation harness (2026-09-08 + 2026-10-06 crash
    /// reviews).
    ///
    /// App crashes (2026-09-07, 2026-09-08, 2026-10-06) aborted inside a
    /// C++ static destructor during process exit after sessions where
    /// diarization (ONNX Runtime) had run. The 2026-10-06 crash fired on
    /// v0.77.12 — WITH the unconditional atexit guard — proving the guard
    /// loses the LIFO race: ORT/knf register their destructors lazily at
    /// first inference (after the guard's boot-time registration), so they
    /// run FIRST at exit. This harness reproduces the raw shape (full
    /// diarize() inference + live parked worker threads + normal process
    /// exit) WITHOUT any guard, to watch the destructor's behavior after
    /// any `ort` re-pin. The fix itself lives in src-tauri
    /// (commands/restart.rs: direct `_exit` on owned exits + the re-arm
    /// hook this module fires); use
    /// [`ort_exit_repro_guard_rearm_exits_clean`] to verify the mechanism.
    ///
    ///     FERRISCRIBE_ORT_REPRO=<models dir> cargo test -p medical-stt-providers --lib ort_exit_repro_abort_shape -- --nocapture
    #[test]
    fn ort_exit_repro_abort_shape() {
        let Some(dir) = std::env::var_os("FERRISCRIBE_ORT_REPRO") else {
            eprintln!("skipping: set FERRISCRIBE_ORT_REPRO=<models dir> to run");
            return;
        };
        let root = PathBuf::from(&dir);
        let segmentation = root.join("pyannote").join("segmentation-3.0.onnx");
        let embedding = root
            .join("pyannote")
            .join("wespeaker_en_voxceleb_CAM++.onnx");
        if !segmentation.exists() || !embedding.exists() {
            eprintln!("skipping: no diarization models under {}", root.display());
            return;
        }
        // Full pipeline — inference, not just session construction: the
        // crashed app sessions ran diarize() (thread pools + EP state)
        // before exiting.
        let diarizer = SpeakerDiarizer::new(segmentation, embedding);
        // A quiet, constant tone with envelope changes — zeros alone get
        // filtered by the VAD and skip embedding inference entirely.
        let mut samples = vec![0i16; 16000 * 12];
        for (i, s) in samples.iter_mut().enumerate() {
            *s = ((i as f32 * 0.05).sin() * 8000.0) as i16;
        }
        match diarizer.diarize(&samples, 16000, None) {
            Ok(turns) => eprintln!("diarize returned {} turns", turns.len()),
            Err(e) => eprintln!("diarize error (repro continues): {e}"),
        }
        // Live worker threads at exit — the abort condition the 2026-10-06
        // crash report showed (47 live threads: tokio/r2d2/WebKit/audio).
        // FINDING (2026-09-08, re-confirmed 2026-10-06): this harness exits
        // CLEAN even with them — plain parked std threads do not trigger
        // the destructor's abort; the field crash still requires the full
        // app exit environment (GCD/WebKit/tokio mix). Kept anyway so the
        // harness stays as close to the field shape as a test binary can
        // get, and so any future `ort` re-pin re-answers the question.
        let parked: Vec<_> = (0..8)
            .map(|i| {
                std::thread::Builder::new()
                    .name(format!("repro-parked-{i}"))
                    .spawn(|| {
                        loop {
                            std::thread::park();
                        }
                    })
                    .expect("spawn parked thread")
            })
            .collect();
        eprintln!(
            "pipeline done with {} parked threads live; exiting normally next — watch for signal 6",
            parked.len()
        );
        // Deliberately leak `parked`: they must stay live through process
        // exit (joining them would change the exit shape under test).
    }

    /// The FIX-side verification harness (2026-10-06): same shape as
    /// [`ort_exit_repro_abort_shape`] — full diarize() inference, live
    /// parked threads — but with the app guard's exact mechanism
    /// installed: an atexit shim registered AFTER the ORT work (the
    /// re-arm position), terminating via `_exit(0)`. If the LIFO
    /// re-ordering works, the process ends cleanly with exit code 0 and
    /// NO signal 6, regardless of what the ORT/knf destructors would do.
    ///
    /// This test TERMINATES the test process on success (that is the
    /// thing being verified) — run it alone:
    ///
    ///     FERRISCRIBE_ORT_REPRO=<models dir> cargo test -p medical-stt-providers --lib ort_exit_repro_guard_rearm -- --nocapture
    ///
    /// The shim is a local copy of the app's (src-tauri
    /// commands/restart.rs pins the real one structurally); NEVER register
    /// the real app guard here — a `_exit(0)` shim in a shared test
    /// process masks test failures by exiting 0.
    #[test]
    fn ort_exit_repro_guard_rearm_exits_clean() {
        let Some(dir) = std::env::var_os("FERRISCRIBE_ORT_REPRO") else {
            eprintln!("skipping: set FERRISCRIBE_ORT_REPRO=<models dir> to run");
            return;
        };
        let root = PathBuf::from(&dir);
        let segmentation = root.join("pyannote").join("segmentation-3.0.onnx");
        let embedding = root
            .join("pyannote")
            .join("wespeaker_en_voxceleb_CAM++.onnx");
        if !segmentation.exists() || !embedding.exists() {
            eprintln!("skipping: no diarization models under {}", root.display());
            return;
        }
        extern "C" fn guard_shim() {
            // The app's real shim consults its bypass matrix; here the
            // bypass is the whole point, so terminate directly.
            unsafe { libc::_exit(0) }
        }
        let diarizer = SpeakerDiarizer::new(segmentation, embedding);
        let mut samples = vec![0i16; 16000 * 12];
        for (i, s) in samples.iter_mut().enumerate() {
            *s = ((i as f32 * 0.05).sin() * 8000.0) as i16;
        }
        match diarizer.diarize(&samples, 16000, None) {
            Ok(turns) => eprintln!("diarize returned {} turns", turns.len()),
            Err(e) => eprintln!("diarize error (repro continues): {e}"),
        }
        let parked: Vec<_> = (0..8)
            .map(|i| {
                std::thread::Builder::new()
                    .name(format!("repro-guard-parked-{i}"))
                    .spawn(|| {
                        loop {
                            std::thread::park();
                        }
                    })
                    .expect("spawn parked thread")
            })
            .collect();
        eprintln!(
            "{} parked threads live; re-arming the exit guard AFTER the ORT work, then exiting",
            parked.len()
        );
        // The re-arm position: AFTER diarize() returned, so this atexit
        // entry postdates every registration ORT/knf made during the run
        // and runs FIRST at exit (LIFO) — the ordering the 2026-10-06 fix
        // restores for the exit paths the app cannot terminate directly.
        let rc = unsafe { libc::atexit(guard_shim) };
        assert_eq!(rc, 0, "guard shim registration must succeed");
        eprintln!(
            "guard armed; exiting through normal process exit next — must be clean (no signal 6)"
        );
        // The harness exits when the test process ends; the shim converts
        // that exit into _exit(0) before any C++ destructor can run.
    }

    /// Multi-speaker eval: alternating speakers with NO intervening silence,
    /// including handoffs across the 10 s inference-window boundary.
    ///
    /// Fixture: TTS-rendered (macOS `say`, Daniel + Karen voices), hard-concatenated
    /// 22 s conversation:
    ///
    ///   spk_A  0.0–5.0   spk_B  5.0–9.7   spk_A  9.7–14.0 (spans window boundary)
    ///   spk_B  14.0–18.0 spk_A  18.0–22.0
    ///
    /// Proves the D1 fix: baseline boolean VAD yields 4 mixed-speaker segments
    /// whose embeddings cross-similarity is ~0.96 → ONE cluster (collapse).
    /// With dominant-slot change detection the pipeline recovers ≥2 speakers
    /// with turn boundaries within 0.7 s of ground truth.
    ///
    /// To regenerate the fixture:
    ///
    ///     say -v Daniel --file-format=AIFF -o spk_Daniel.aiff "<line>"
    ///     afconvert -f WAVE -d LEI16@16000 -c 1 spk_Daniel.aiff spk_Daniel.wav
    ///     # then hard-concatenate trimmed turns per tests/diar_eval/README.md
    ///
    ///     FERRISCRIBE_DIAR_EVAL=<dir with mix_two_speaker_nosilence.wav + models parent> \
    ///       cargo test -p medical-stt-providers --lib diar_eval -- --nocapture
    #[test]
    fn diar_eval_two_speaker_no_silence() {
        let Some(dir) = std::env::var_os("FERRISCRIBE_DIAR_EVAL") else {
            eprintln!("skipping: set FERRISCRIBE_DIAR_EVAL=<models dir> to run");
            return;
        };
        let root = PathBuf::from(&dir);
        let mix = root.join("mix_two_speaker_nosilence.wav");
        let models = root.join("pyannote");
        if !mix.exists()
            || !models.join("segmentation-3.0.onnx").exists()
            || !models.join("wespeaker_en_voxceleb_CAM++.onnx").exists()
        {
            eprintln!(
                "skipping: eval fixture or models missing under {}",
                root.display()
            );
            return;
        }

        // Decode WAV (16 kHz mono i16) without extra deps.
        let bytes = std::fs::read(&mix).expect("read mix wav");
        assert_eq!(&bytes[0..4], b"RIFF", "WAV header");
        assert_eq!(&bytes[8..12], b"WAVE", "WAVE tag");
        let mut pos = 12;
        let mut data: Option<(usize, usize)> = None;
        while pos + 8 <= bytes.len() {
            let id = &bytes[pos..pos + 4];
            let sz = u32::from_le_bytes(bytes[pos + 4..pos + 8].try_into().unwrap()) as usize;
            match id {
                b"fmt " => {
                    let fmt = u16::from_le_bytes(bytes[pos + 8..pos + 10].try_into().unwrap());
                    let ch = u16::from_le_bytes(bytes[pos + 10..pos + 12].try_into().unwrap());
                    let rate = u32::from_le_bytes(bytes[pos + 12..pos + 16].try_into().unwrap());
                    let bits = u16::from_le_bytes(bytes[pos + 22..pos + 24].try_into().unwrap());
                    assert_eq!(fmt, 1, "PCM");
                    assert_eq!(ch, 1, "mono");
                    assert_eq!(rate, 16000, "16 kHz");
                    assert_eq!(bits, 16, "16-bit");
                }
                b"data" => data = Some((pos + 8, sz)),
                _ => {}
            }
            pos += 8 + sz + (sz % 2); // chunks are word-aligned
        }
        let (doff, dsz) = data.expect("data chunk");
        let samples: Vec<i16> = bytes[doff..doff + dsz]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| i16::from_le_bytes(*c))
            .collect();
        eprintln!(
            "eval audio: {} samples ({:.1}s)",
            samples.len(),
            samples.len() as f64 / 16000.0
        );

        let diarizer = SpeakerDiarizer::new(
            models.join("segmentation-3.0.onnx"),
            models.join("wespeaker_en_voxceleb_CAM++.onnx"),
        );
        let turns = diarize_and_report(&diarizer, &samples);

        // Ground truth handoffs (seconds).
        let gt_boundaries = [5.0_f64, 9.7, 14.0, 18.0];
        let gt_speakers = 2;

        let unique: std::collections::HashSet<usize> = turns.iter().map(|t| t.speaker_id).collect();
        eprintln!(
            "eval result: {} turns, {} speakers: {:?}",
            turns.len(),
            unique.len(),
            turns
                .iter()
                .map(|t| (t.speaker_id, (t.start, t.end)))
                .collect::<Vec<_>>()
        );

        // D1 acceptance: the two alternating speakers must be separated.
        assert!(
            unique.len() >= gt_speakers,
            "D1 regression: multi-speaker audio collapsed to {} speaker(s); turns: {:?}",
            unique.len(),
            turns
        );

        // Boundary quality: each GT handoff must have a detected boundary
        // within 0.7 s, and turn count must be within 1 of GT (5 turns).
        let detected: Vec<f64> = turns
            .windows(2)
            .filter_map(|w| (w[0].speaker_id != w[1].speaker_id).then_some(w[1].start))
            .collect();
        for &gt in &gt_boundaries {
            let best = detected
                .iter()
                .map(|&d| (d - gt).abs())
                .fold(f64::INFINITY, f64::min);
            assert!(
                best <= 0.7,
                "GT handoff at {:.2}s has no detected boundary within 0.7s (detected: {:?})",
                gt,
                detected
            );
        }
        assert!(
            (turns.len() as i64 - 5).abs() <= 1,
            "expected ~5 turns, got {}: {:?}",
            turns.len(),
            turns
        );

        // Objective attribution accuracy: attribute each detected turn to the
        // GT interval it overlaps most (resolving the cluster-ID ↔ GT-speaker
        // permutation implicitly), then measure the fraction of GT speaking
        // time covered by correctly-attributed detected time.
        let duration_s = samples.len() as f64 / 16000.0;
        let gt_turns: Vec<(usize, f64, f64)> = {
            let mut v = Vec::with_capacity(gt_boundaries.len() + 1);
            let mut speaker = 0; // GT alternates A=0, B=1 starting at 0.0
            let mut prev = 0.0;
            for &b in gt_boundaries.iter().chain(std::iter::once(&duration_s)) {
                v.push((speaker, prev, b));
                prev = b;
                speaker = 1 - speaker;
            }
            v
        };
        let total_time: f64 = gt_turns.iter().map(|&(_, s, e)| e - s).sum();
        let mut correct_time = 0.0f64;
        for t in &turns {
            let attributed_speaker = gt_turns
                .iter()
                .map(|&(sp, s, e)| (sp, (t.end.min(e) - t.start.max(s)).max(0.0)))
                .max_by(|a, b| {
                    a.1.partial_cmp(&b.1)
                        .unwrap_or(Ordering::Equal)
                        .then(a.0.cmp(&b.0))
                })
                .map(|(sp, _)| sp)
                .unwrap_or(0);
            for &(sp, s, e) in &gt_turns {
                if sp == attributed_speaker {
                    correct_time += (t.end.min(e) - t.start.max(s)).max(0.0);
                }
            }
        }
        let accuracy = correct_time / total_time;
        eprintln!(
            "attribution accuracy: {:.1}% ({:.2}s correct of {:.2}s GT speech)",
            accuracy * 100.0,
            correct_time,
            total_time
        );
        assert!(
            accuracy >= 0.85,
            "attribution accuracy {:.1}% below 85% floor",
            accuracy * 100.0
        );

        // DER (250 ms collar, permutation-invariant matching, no-overlap
        // policy — see der_with_collar docs) reported alongside attribution;
        // ceiling chosen with headroom above the observed post-D1 value.
        let der = der_with_collar(&turns, &gt_turns, duration_s, 0.25);
        eprintln!("DER (250ms collar): {:.1}%", der * 100.0);
        assert!(der <= 0.10, "DER {:.1}% above 10% ceiling", der * 100.0);
    }

    /// Optimal-map DER (diarization error rate) on a 10 ms time grid with a
    /// collar around every GT turn boundary and permutation-invariant
    /// speaker matching (exhaustive hyp→GT mapping search; the fixture's
    /// speaker counts keep this trivially small).
    ///
    /// Overlap policy (declared): the fixture contains NO overlapping speech
    /// — turns are hard-concatenated — and the pipeline never emits
    /// overlapping turns; a grid point covered by more than one hypothesis
    /// turn would be attributed to the earliest-starting turn. Points within
    /// `collar_s` of a GT boundary are excluded from scoring entirely
    /// (neither credit nor error), forgiving boundary jitter.
    ///
    /// DER = (speaker confusion + missed detection + false alarm) / GT speech,
    /// each measured on the collared grid.
    fn der_with_collar(
        turns: &[SpeakerTurn],
        gt_turns: &[(usize, f64, f64)],
        duration_s: f64,
        collar_s: f64,
    ) -> f64 {
        const STEP: f64 = 0.01;
        let hyp_ids: Vec<usize> = {
            let mut v: Vec<usize> = turns.iter().map(|t| t.speaker_id).collect();
            v.sort_unstable();
            v.dedup();
            v
        };
        let gt_speakers: Vec<usize> = {
            let mut v: Vec<usize> = gt_turns.iter().map(|&(s, _, _)| s).collect();
            v.sort_unstable();
            v.dedup();
            v
        };
        if hyp_ids.is_empty() {
            // No detected speech at all: everything missed.
            return 1.0;
        }
        let hyp_index = |id: usize| hyp_ids.iter().position(|&h| h == id).unwrap_or(0);

        // Internal GT boundaries only (0.0 / duration edges get no collar).
        let boundaries: Vec<f64> = gt_turns
            .iter()
            .flat_map(|&(_, s, e)| [s, e])
            .filter(|&b| b > 0.0 && b < duration_s)
            .collect();

        // Odometer over all functions hyp_ids -> gt_speakers.
        let mut choice = vec![0usize; hyp_ids.len()];
        let mut best_der = f64::INFINITY;
        loop {
            let mut confusion = 0.0_f64;
            let mut missed = 0.0_f64;
            let mut false_alarm = 0.0_f64;
            let mut total = 0.0_f64;
            let mut t = 0.0_f64;
            while t < duration_s {
                let collared = boundaries.iter().any(|&b| (t - b).abs() <= collar_s);
                if !collared {
                    let gt = gt_turns
                        .iter()
                        .find(|&&(_, s, e)| t >= s && t < e)
                        .map(|&(s, _, _)| s);
                    let hyp = turns
                        .iter()
                        .find(|tr| t >= tr.start && t < tr.end)
                        .map(|tr| tr.speaker_id);
                    match (gt, hyp) {
                        (Some(g), Some(h)) => {
                            total += STEP;
                            if gt_speakers[choice[hyp_index(h)]] != g {
                                confusion += STEP;
                            }
                        }
                        (Some(_), None) => {
                            total += STEP;
                            missed += STEP;
                        }
                        (None, Some(_)) => false_alarm += STEP,
                        (None, None) => {}
                    }
                }
                t += STEP;
            }
            if total > 0.0 {
                let der = (confusion + missed + false_alarm) / total;
                if der < best_der {
                    best_der = der;
                }
            }
            // Increment the odometer; terminate after the last mapping.
            let mut i = choice.len();
            loop {
                if i == 0 {
                    return best_der;
                }
                i -= 1;
                choice[i] += 1;
                if choice[i] < gt_speakers.len() {
                    break;
                }
                choice[i] = 0;
            }
        }
    }

    /// Shared helper for eval tests: run diarize and print the instrumented
    /// stage counts for before/after comparison.
    fn diarize_and_report(diarizer: &SpeakerDiarizer, samples: &[i16]) -> Vec<SpeakerTurn> {
        diarizer.diarize(samples, 16000, None).expect("diarize")
    }

    #[test]
    fn cosine_similarity_identical() {
        let a = Array1::from_vec(vec![1.0, 2.0, 3.0]);
        let sim = cosine_similarity(&a, &a);
        assert!((sim - 1.0).abs() < 1e-5);
    }

    #[test]
    fn cosine_similarity_orthogonal() {
        let a = Array1::from_vec(vec![1.0, 0.0]);
        let b = Array1::from_vec(vec![0.0, 1.0]);
        let sim = cosine_similarity(&a, &b);
        assert!(sim.abs() < 1e-5);
    }

    #[test]
    fn cluster_single_speaker() {
        let emb = vec![1.0, 0.0, 0.0];
        let embeddings = vec![emb.clone(), emb.clone(), emb.clone()];
        let ids = cluster_speakers(&embeddings, 0.5, None);
        assert!(ids.iter().all(|&id| id == 0));
    }

    #[test]
    fn cluster_two_speakers() {
        let speaker_a = vec![1.0, 0.0, 0.0];
        let speaker_b = vec![0.0, 1.0, 0.0]; // orthogonal → different speaker
        let embeddings = vec![
            speaker_a.clone(),
            speaker_b.clone(),
            speaker_a.clone(),
            speaker_b.clone(),
        ];
        let ids = cluster_speakers(&embeddings, 0.5, None);
        assert_eq!(ids[0], ids[2]); // same speaker
        assert_eq!(ids[1], ids[3]); // same speaker
        assert_ne!(ids[0], ids[1]); // different speakers
    }

    #[test]
    fn cluster_centroid_updates_reduce_over_clustering() {
        // Speaker A's voice shifts across segments (simulating emotion/distance changes).
        // Without centroid updates, later segments would create new clusters.
        // With centroid updates, the running mean keeps them grouped.
        let a1 = vec![1.0, 0.1, 0.0];
        let a2 = vec![0.9, 0.2, 0.1]; // similar to a1
        let a3 = vec![0.8, 0.3, 0.15]; // drifting but still same speaker
        let a4 = vec![0.75, 0.35, 0.2]; // further drift
        let speaker_b = vec![0.0, 1.0, 0.0]; // clearly different speaker

        let embeddings = vec![a1, speaker_b.clone(), a2, a3, a4, speaker_b];
        let ids = cluster_speakers(&embeddings, 0.5, None);

        // All A segments should be the same speaker
        assert_eq!(ids[0], ids[2], "a1 and a2 should be same speaker");
        assert_eq!(ids[0], ids[3], "a1 and a3 should be same speaker");
        assert_eq!(ids[0], ids[4], "a1 and a4 should be same speaker");
        // B segments should be the same speaker
        assert_eq!(ids[1], ids[5], "b1 and b2 should be same speaker");
        // A and B should be different
        assert_ne!(ids[0], ids[1], "A and B should be different speakers");
    }

    #[test]
    fn cluster_max_speakers_caps_output() {
        // Create 4 distinct clusters, then cap at 2
        let embeddings = vec![
            vec![1.0, 0.0, 0.0, 0.0],
            vec![0.0, 1.0, 0.0, 0.0],
            vec![0.0, 0.0, 1.0, 0.0],
            vec![0.0, 0.0, 0.0, 1.0],
        ];
        let ids = cluster_speakers(&embeddings, 0.5, Some(2));
        let unique: std::collections::HashSet<usize> = ids.iter().copied().collect();
        assert!(
            unique.len() <= 2,
            "Expected at most 2 speakers, got {}",
            unique.len()
        );
    }

    #[test]
    fn cluster_merge_similar_centroids() {
        // Two very similar embeddings that would normally be separate clusters
        // (similarity just above threshold but below merge threshold)
        let a = vec![1.0, 0.0, 0.0];
        let b = vec![0.95, 0.05, 0.0]; // very similar to a (cosine ~0.999)
        let c = vec![0.0, 1.0, 0.0]; // orthogonal

        let embeddings = vec![a, b, c];
        let ids = cluster_speakers(&embeddings, 0.5, None);

        // a and b should be merged (similarity > 0.75 merge threshold)
        assert_eq!(ids[0], ids[1], "Similar embeddings should be merged");
        // c should be separate
        assert_ne!(ids[0], ids[2], "Dissimilar embedding should be separate");
    }

    fn make_cluster(v: Vec<f32>, weight: usize, duration_s: f64) -> Cluster {
        Cluster {
            centroid: Array1::from_vec(v),
            weight,
            duration_s,
        }
    }

    /// D3 regression: `merge_weighted` must combine centroids by member weight,
    /// not delete the absorbed cluster without updating the survivor.
    #[test]
    fn merge_weighted_combines_centroids_by_weight() {
        let mut clusters: HashMap<usize, Cluster> = HashMap::new();
        clusters.insert(0, make_cluster(vec![0.9, 0.3], 2, 10.0)); // 2 members
        clusters.insert(1, make_cluster(vec![0.0, 1.0], 1, 5.0)); // 1 member
        let mut assignments = vec![0, 0, 1];

        merge_weighted(&mut clusters, &mut assignments, 0, 1);

        assert_eq!(clusters.len(), 1, "absorbed cluster must be removed");
        let c = &clusters[&0];
        assert_eq!(c.weight, 3, "weights must carry through the merge");
        assert!(
            (c.duration_s - 15.0).abs() < 1e-9,
            "durations must carry through the merge"
        );
        // Weighted mean: (2*[0.9,0.3] + 1*[0,1]) / 3 = [0.6, 0.5333]
        assert!((c.centroid[0] - 0.6).abs() < 1e-6, "got {}", c.centroid[0]);
        assert!(
            (c.centroid[1] - 0.5333334).abs() < 1e-5,
            "got {}",
            c.centroid[1]
        );
        assert!(
            assignments.iter().all(|&a| a == 0),
            "assignments remapped to survivor"
        );
    }

    /// D3 + #8-1 regression: chained merges must use weighted centroids and
    /// absorb each unprotected cluster into its MOST-similar protected cluster
    /// (never the least-similar / opposite speaker).
    #[test]
    fn merge_to_limit_uses_weighted_centroids_in_chain() {
        let mut clusters: HashMap<usize, Cluster> = HashMap::new();
        // Protected dominant voices (ranked by duration): 0 (Doctor) and 1 (Patient).
        clusters.insert(0, make_cluster(vec![1.0, 0.0], 2, 20.0));
        clusters.insert(1, make_cluster(vec![0.0, 1.0], 2, 18.0));
        // Unprotected outlier turns: 2 matches Doctor, 3 matches Patient.
        clusters.insert(2, make_cluster(vec![0.98, 0.05], 1, 2.0));
        clusters.insert(3, make_cluster(vec![0.05, 0.98], 1, 2.0));
        let mut assignments = vec![0, 0, 1, 1, 2, 3];

        merge_to_limit(&mut clusters, &mut assignments, 2);

        assert_eq!(clusters.len(), 2);
        let c0 = &clusters[&0];
        assert_eq!(c0.weight, 3, "Doctor (0) absorbs Doctor-like cluster 2");
        assert!(
            (c0.duration_s - 22.0).abs() < 1e-9,
            "duration carried through"
        );
        // Weighted mean: (2*[1.0, 0.0] + 1*[0.98, 0.05]) / 3
        assert!((c0.centroid[0] - 2.98 / 3.0).abs() < 1e-6);
        assert!((c0.centroid[1] - 0.05 / 3.0).abs() < 1e-6);

        let c1 = &clusters[&1];
        assert_eq!(c1.weight, 3, "Patient (1) absorbs Patient-like cluster 3");
        assert!((c1.centroid[0] - 0.05 / 3.0).abs() < 1e-6);
        assert!((c1.centroid[1] - 2.98 / 3.0).abs() < 1e-6);

        assert_eq!(
            assignments,
            vec![0, 0, 1, 1, 0, 1],
            "each outlier must merge into its most-similar protected voice"
        );
    }

    /// Real-audio collapse + #8-1 regression: dominant voices must survive on
    /// opposite sides of the cap AND every outlier turn must fold into the
    /// matching voice (Doctor-quiet `[0.9, 0.1]` → Doctor `[1, 0]`,
    /// Patient-quiet `[0.1, 0.9]` → Patient `[0, 1]`), never the opposite voice.
    #[test]
    fn merge_to_limit_keeps_heaviest_clusters_apart() {
        let mut clusters: HashMap<usize, Cluster> = HashMap::new();
        clusters.insert(0, make_cluster(vec![1.0, 0.0], 10, 40.0)); // Doctor
        clusters.insert(1, make_cluster(vec![0.0, 1.0], 9, 36.0)); // Patient
        clusters.insert(2, make_cluster(vec![0.8, 0.6], 1, 2.0)); // Closer to Doctor (0.8 > 0.6)
        clusters.insert(3, make_cluster(vec![0.9, 0.1], 1, 2.0)); // Doctor quiet turn
        clusters.insert(4, make_cluster(vec![0.1, 0.9], 1, 2.0)); // Patient quiet turn
        let mut assignments = vec![
            0, 0, 0, 0, 0, 0, 0, 0, 0, 0, // 0..10: Doctor
            1, 1, 1, 1, 1, 1, 1, 1, 1, // 10..19: Patient
            2, // 19: mixed-closer-to-Doctor
            3, // 20: Doctor quiet turn
            4, // 21: Patient quiet turn
        ];

        merge_to_limit(&mut clusters, &mut assignments, 2);

        assert_eq!(clusters.len(), 2, "cap enforced");
        assert!(
            clusters.contains_key(&0) && clusters.contains_key(&1),
            "both dominant voice clusters must survive, got {:?}",
            clusters.keys().collect::<Vec<_>>()
        );
        // Anti-collapse: the two dominant voices stay separated.
        assert_ne!(assignments[0], assignments[10], "voices must not merge");
        // Correct attribution (previously inverted by least-similar-first!).
        assert_eq!(
            assignments[20], assignments[0],
            "Doctor-quiet [0.9, 0.1] must merge into Doctor [1, 0], NOT Patient"
        );
        assert_eq!(
            assignments[21], assignments[10],
            "Patient-quiet [0.1, 0.9] must merge into Patient [0, 1], NOT Doctor"
        );
        assert_eq!(
            assignments[19], assignments[0],
            "[0.8, 0.6] is more similar to Doctor [1, 0] than Patient [0, 1]"
        );
        let unique: std::collections::HashSet<usize> = assignments.iter().copied().collect();
        assert_eq!(unique.len(), 2);
    }

    /// #8-1 regression: protected clusters are ranked by total speech duration
    /// rather than raw segment count so a speaker giving 2 long monologues
    /// isn't displaced by 4 short 0.5 s noise/backchannel slivers.
    #[test]
    fn merge_to_limit_ranks_protected_clusters_by_duration_not_segment_count() {
        let mut clusters: HashMap<usize, Cluster> = HashMap::new();
        // Patient: 2 long monologues = 20 s
        clusters.insert(0, make_cluster(vec![1.0, 0.0], 2, 20.0));
        // Doctor: 3 turns = 12 s
        clusters.insert(1, make_cluster(vec![0.0, 1.0], 3, 12.0));
        // Short noise/backchannel cluster: 4 tiny turns = 2 s total (higher count, tiny duration)
        clusters.insert(2, make_cluster(vec![0.85, 0.52], 4, 2.0));
        let mut assignments = vec![0, 0, 1, 1, 1, 2, 2, 2, 2];

        merge_to_limit(&mut clusters, &mut assignments, 2);

        assert_eq!(clusters.len(), 2);
        assert!(
            clusters.contains_key(&0) && clusters.contains_key(&1),
            "Patient (20s) and Doctor (12s) must survive over 4-turn 2s cluster"
        );
        assert_ne!(assignments[0], assignments[2]);
        assert_eq!(
            assignments[5], assignments[0],
            "short cluster [0.85, 0.52] absorbs into its closest dominant voice (0)"
        );
    }

    /// D3 regression: deterministic output — same embeddings, same assignments.
    /// (HashMap iteration order must not influence merge order/tie-breaks.)
    #[test]
    fn cluster_merge_deterministic() {
        // Three clusters arranged so different merge orders give different
        // final assignments for a borderline probe.
        let embeddings = vec![
            vec![1.0, 0.0, 0.0],
            vec![0.0, 1.0, 0.0],
            vec![0.0, 0.0, 1.0],
            vec![0.6, 0.6, 0.0],
            vec![0.0, 0.6, 0.6],
        ];
        let first = cluster_speakers(&embeddings, 0.5, Some(2));
        let second = cluster_speakers(&embeddings, 0.5, Some(2));
        assert_eq!(first, second, "clustering must be deterministic");
        let unique: std::collections::HashSet<usize> = first.iter().copied().collect();
        assert_eq!(unique.len(), 2, "max_speakers=2 must cap at 2");
    }

    #[test]
    fn diarizer_missing_models_returns_error() {
        let diarizer = SpeakerDiarizer::new(
            PathBuf::from("/nonexistent/seg.onnx"),
            PathBuf::from("/nonexistent/emb.onnx"),
        );
        let result = diarizer.diarize(&[0i16; 16000], 16000, None);
        assert!(result.is_err());
    }

    #[test]
    fn diarize_rejects_zero_and_non_16khz_sample_rate_without_panic() {
        let diarizer = SpeakerDiarizer::new(
            PathBuf::from("/nonexistent/seg.onnx"),
            PathBuf::from("/nonexistent/emb.onnx"),
        );
        for bad_rate in [0u32, 8000, 44_100, 48_000] {
            let err = diarizer
                .diarize(&[0i16; 16000], bad_rate, None)
                .expect_err("non-16kHz sample rate must return Err");
            assert!(
                err.to_string().contains("16000"),
                "expected 16000 Hz validation error, got: {err}"
            );
        }
    }

    #[test]
    fn ort_environment_disables_telemetry() {
        let diar_src = include_str!("diarization.rs");
        let diar_body = diar_src
            .split("fn ort_environment()")
            .nth(1)
            .and_then(|rest| rest.split("static EXIT_REARM_HOOK").next())
            .expect("ort_environment body must exist");
        assert!(
            diar_body.contains("crate::shared_ort_environment()"),
            "ort_environment() must delegate to crate::shared_ort_environment()"
        );

        let lib_src = include_str!("lib.rs");
        let lib_body = lib_src
            .split("fn shared_ort_environment()")
            .nth(1)
            .and_then(|rest| rest.split("pub(crate) fn is_word_alignment_usable").next())
            .expect("shared_ort_environment body must exist");
        assert!(
            lib_body.contains(".with_telemetry(false)"),
            "shared_ort_environment() must disable ONNX Runtime telemetry"
        );
    }

    #[test]
    fn l2_normalize_and_cosine_similarity_guard_edge_cases() {
        let norm = l2_normalize(&[3.0, 4.0]).unwrap();
        assert!((norm[0] - 0.6).abs() < 1e-6);
        assert!((norm[1] - 0.8).abs() < 1e-6);
        assert_eq!(l2_normalize(&[0.0, 0.0]).unwrap(), vec![0.0, 0.0]);
        assert!(l2_normalize(&[]).is_err());
        assert!(l2_normalize(&[1.0, f32::NAN]).is_err());
        assert!(l2_normalize(&[f32::INFINITY, 0.0]).is_err());

        // Mismatched dimensions and NaN vectors return 0.0 without panicking.
        let a = Array1::from_vec(vec![1.0, 0.0]);
        let b = Array1::from_vec(vec![1.0, 0.0, 0.0]);
        assert_eq!(cosine_similarity(&a, &b), 0.0);
        let nan_vec = Array1::from_vec(vec![f32::NAN, 1.0]);
        assert_eq!(cosine_similarity(&a, &nan_vec), 0.0);
    }

    #[test]
    fn push_segment_if_valid_normal_case() {
        let mut segments = Vec::new();
        let samples = vec![0i16; 16000];
        push_segment_if_valid(&mut segments, 0.0, 8000, &samples, 16000.0);
        assert_eq!(segments.len(), 1);
        assert_eq!(segments[0].start, 0.0);
        assert_eq!(segments[0].end, 0.5);
        assert_eq!(segments[0].clean_sample_count(), 8000);
    }

    #[test]
    fn push_segment_if_valid_start_past_end() {
        let mut segments = Vec::new();
        let samples = vec![0i16; 16000];
        push_segment_if_valid(&mut segments, 10000.0, 5000, &samples, 16000.0);
        assert_eq!(segments.len(), 0);
    }

    #[test]
    fn push_segment_if_valid_start_past_buffer() {
        let mut segments = Vec::new();
        let samples = vec![0i16; 16000];
        push_segment_if_valid(&mut segments, 20000.0, 25000, &samples, 16000.0);
        assert_eq!(segments.len(), 0);
    }

    #[test]
    fn push_segment_if_valid_end_clamped() {
        let mut segments = Vec::new();
        let samples = vec![0i16; 16000];
        push_segment_if_valid(&mut segments, 8000.0, 20000, &samples, 16000.0);
        assert_eq!(segments.len(), 1);
        assert_eq!(segments[0].clean_sample_count(), 8000);
    }

    #[test]
    fn push_segment_if_valid_empty_buffer() {
        let mut segments = Vec::new();
        let samples: Vec<i16> = Vec::new();
        push_segment_if_valid(&mut segments, 0.0, 100, &samples, 16000.0);
        assert_eq!(segments.len(), 0);
    }

    #[test]
    fn push_segment_if_valid_zero_length_segment() {
        let mut segments = Vec::new();
        let samples = vec![0i16; 16000];
        push_segment_if_valid(&mut segments, 5000.0, 5000, &samples, 16000.0);
        assert_eq!(segments.len(), 0);
    }

    /// **D5 regression**: zero max_speakers should be treated as no-limit,
    /// not collapse all clusters to one. Cluster two distinct embeddings with
    /// max_speakers=Some(0) — should preserve both speakers, not merge to one.
    #[test]
    fn cluster_speakers_zero_max_speakers_treated_as_no_limit() {
        // Two distinct embeddings (orthogonal vectors)
        let embeddings = vec![vec![1.0, 0.0], vec![0.0, 1.0]];
        let threshold = 0.5;

        // With max_speakers=Some(0), should NOT collapse — treat as no-limit
        let ids_zero = cluster_speakers(&embeddings, threshold, Some(0));
        assert_eq!(
            ids_zero.len(),
            2,
            "zero max_speakers should not collapse clusters"
        );
        assert_ne!(
            ids_zero[0], ids_zero[1],
            "distinct embeddings should be distinct speakers"
        );

        // With max_speakers=None (explicit no-limit), same behavior
        let ids_none = cluster_speakers(&embeddings, threshold, None);
        assert_eq!(ids_none.len(), 2);
        assert_ne!(ids_none[0], ids_none[1]);

        // With max_speakers=Some(1), SHOULD collapse to one speaker
        let ids_one = cluster_speakers(&embeddings, threshold, Some(1));
        assert_eq!(ids_one.len(), 2); // still 2 assignments
        assert_eq!(
            ids_one[0], ids_one[1],
            "max_speakers=1 should collapse to one speaker"
        );
    }

    #[test]
    fn sorted_cluster_pairs_and_cluster_speakers_handle_empty_and_singleton() {
        let empty: HashMap<usize, Cluster> = HashMap::new();
        assert!(sorted_cluster_pairs(&empty).is_empty());

        let mut single = HashMap::new();
        single.insert(0, make_cluster(vec![1.0, 0.0], 1, 1.0));
        assert!(sorted_cluster_pairs(&single).is_empty());

        // Empty embeddings (e.g. when every speech segment is shorter than
        // MIN_TURN_S) must return empty assignments without underflow/panic.
        assert!(cluster_speakers(&[], ASSIGN_THRESHOLD, None).is_empty());
        assert!(cluster_speakers(&[], ASSIGN_THRESHOLD, Some(2)).is_empty());
    }

    #[test]
    fn decode_powerset_class_maps_all_seven_classes() {
        assert_eq!(decode_powerset_class(0), [false, false, false]);
        assert_eq!(decode_powerset_class(1), [true, false, false]);
        assert_eq!(decode_powerset_class(2), [false, true, false]);
        assert_eq!(decode_powerset_class(3), [false, false, true]);
        assert_eq!(decode_powerset_class(4), [true, true, false]);
        assert_eq!(decode_powerset_class(5), [true, false, true]);
        assert_eq!(decode_powerset_class(6), [false, true, true]);
        assert_eq!(decode_powerset_class(99), [false, false, false]);
    }

    /// #8-2 regression: overlapping speech (powerset class 4 = S0 + S1) keeps
    /// both speakers' turns active across the overlap while strictly excluding
    /// overlap frames from `clean_ranges` so dual-voice audio never enters CAM++.
    #[test]
    fn sliding_window_excludes_overlap_frames_from_clean_embedding_ranges() {
        let total_samples = 160_000usize;
        let mut classes = vec![0usize; SEGMENTATION_FRAMES];
        // Frames 0..100: S0 solo (class 1)
        for c in &mut classes[0..100] {
            *c = 1;
        }
        // Frames 100..160 (~1.0 s): S0 + S1 overlap (class 4)
        for c in &mut classes[100..160] {
            *c = 4;
        }
        // Frames 160..300: S1 solo (class 2)
        for c in &mut classes[160..300] {
            *c = 2;
        }

        let mut decoder = SlidingWindowDecoder::new(total_samples, 16_000.0);
        let masks: Vec<_> = classes.into_iter().map(decode_powerset_class).collect();
        decoder.push_window(masks, true);
        let mut segs = decoder.finish();
        segs.sort_by(|a, b| a.start.total_cmp(&b.start));

        assert_eq!(segs.len(), 2, "must emit one turn per active speaker");
        // S0 turn spans 0..160, but clean_ranges is strictly 0..100 (overlap excluded!).
        let s0_start = FRAME_START as f64 / 16_000.0;
        let s0_end = (FRAME_START + 160 * FRAME_SIZE) as f64 / 16_000.0;
        assert!((segs[0].start - s0_start).abs() < 1e-9);
        assert!((segs[0].end - s0_end).abs() < 1e-9);
        assert_eq!(
            segs[0].clean_ranges,
            vec![(FRAME_START, FRAME_START + 100 * FRAME_SIZE)],
            "S0 clean ranges must exclude overlap frames 100..160"
        );

        // S1 turn spans 100..300, but clean_ranges is strictly 160..300 (overlap excluded!).
        let s1_start = (FRAME_START + 100 * FRAME_SIZE) as f64 / 16_000.0;
        let s1_end = (FRAME_START + 300 * FRAME_SIZE) as f64 / 16_000.0;
        assert!((segs[1].start - s1_start).abs() < 1e-9);
        assert!((segs[1].end - s1_end).abs() < 1e-9);
        assert_eq!(
            segs[1].clean_ranges,
            vec![(
                FRAME_START + 160 * FRAME_SIZE,
                FRAME_START + 300 * FRAME_SIZE
            )],
            "S1 clean ranges must exclude overlap frames 100..160"
        );
    }

    /// #8-3 regression: sustained silence closes the open turn at its last
    /// active frame (never stretching across a 6 s pause), and isolated 1-frame
    /// flickers separated by silence reset instead of accumulating into a turn.
    #[test]
    fn sliding_window_closes_turn_on_silence_and_does_not_accumulate_flickers() {
        let total_samples = 160_000usize;
        let mut classes = vec![0usize; SEGMENTATION_FRAMES];
        // Speaker 0 speaks frames 0..50 (~0.84 s)
        for c in &mut classes[0..50] {
            *c = 1;
        }
        // 3 isolated 1-frame flickers of Speaker 1 separated by silence — must NOT trigger a turn.
        classes[100] = 2;
        classes[200] = 2;
        classes[300] = 2;
        // Speaker 1 speaks genuinely at frames 400..500 (~1.69 s)
        for c in &mut classes[400..500] {
            *c = 2;
        }

        let mut decoder = SlidingWindowDecoder::new(total_samples, 16_000.0);
        let masks: Vec<_> = classes.into_iter().map(decode_powerset_class).collect();
        decoder.push_window(masks, true);
        let mut segs = decoder.finish();
        segs.sort_by(|a, b| a.start.total_cmp(&b.start));

        assert_eq!(
            segs.len(),
            2,
            "isolated flickers must not spawn turns; got {segs:?}"
        );
        // Speaker 0 closes at frame 50 (NOT frame 400!), with zero silence swallowed.
        let expected_s0_end = (FRAME_START + 50 * FRAME_SIZE) as f64 / 16_000.0;
        assert!((segs[0].start - FRAME_START as f64 / 16_000.0).abs() < 1e-9);
        assert!(
            (segs[0].end - expected_s0_end).abs() < 1e-9,
            "Speaker 0 must close at frame 50 ({expected_s0_end:.3}s), got {:.3}s",
            segs[0].end
        );
        assert_eq!(
            segs[0].clean_ranges,
            vec![(FRAME_START, FRAME_START + 50 * FRAME_SIZE)]
        );
        // Speaker 1 starts at frame 400.
        let expected_s1_start = (FRAME_START + 400 * FRAME_SIZE) as f64 / 16_000.0;
        let expected_s1_end = (FRAME_START + 500 * FRAME_SIZE) as f64 / 16_000.0;
        assert!((segs[1].start - expected_s1_start).abs() < 1e-9);
        assert!((segs[1].end - expected_s1_end).abs() < 1e-9);
    }

    /// #8-5 regression: continuous speech crossing t = 10.0 s (e.g., 9.6–14.0 s)
    /// — even when pyannote permutes local speaker slots between overlapping
    /// windows — must remain ONE unbroken turn with zero 60.6 ms gap and zero
    /// `<0.5 s` boundary sliver drop.
    #[test]
    fn sliding_window_continuous_speech_across_10s_boundary_has_no_gap_or_sliver_drop() {
        // 20 s audio at 16 kHz = 320,000 samples -> 3 overlapping windows:
        //   win 0: chunk_start = 0        (global frames 0..589)
        //   win 1: chunk_start = 79_920   (global frames 296..885)
        //   win 2: chunk_start = 159_840  (global frames 592..1181)
        let total_samples = 320_000usize;
        let turn_start_s = 9.6_f64;
        let turn_end_s = 14.0_f64;
        // Global frame indices corresponding to [9.6 s, 14.0 s].
        let g_start = ((turn_start_s * 16_000.0) as usize - FRAME_START) / FRAME_SIZE;
        let g_end = ((turn_end_s * 16_000.0) as usize - FRAME_START) / FRAME_SIZE;

        // Simulate pyannote permuting the same speaker across windows:
        // win 0 -> local slot 0 (class 1), win 1 -> local slot 2 (class 3), win 2 -> local slot 1 (class 2).
        let slot_per_window = [1usize, 3usize, 2usize];
        let mut decoder = SlidingWindowDecoder::new(total_samples, 16_000.0);
        for (w, &class_id) in slot_per_window.iter().enumerate() {
            let base = w * HOP_FRAMES;
            let mut masks = vec![[false; NUM_LOCAL_SPEAKERS]; SEGMENTATION_FRAMES];
            for (local_i, slot) in masks.iter_mut().enumerate() {
                let g = base + local_i;
                if g >= g_start && g < g_end {
                    *slot = decode_powerset_class(class_id);
                }
            }
            decoder.push_window(masks, w + 1 == slot_per_window.len());
        }
        let segs = decoder.finish();

        assert_eq!(
            segs.len(),
            1,
            "continuous speech 9.6–14.0s across t=10.0s must produce ONE unbroken turn, got {segs:?}"
        );
        let expected_start = (FRAME_START + g_start * FRAME_SIZE) as f64 / 16_000.0;
        let expected_end = (FRAME_START + g_end * FRAME_SIZE) as f64 / 16_000.0;
        assert!(
            (segs[0].start - expected_start).abs() < 1e-6,
            "start mismatch: expected {expected_start:.4}s, got {:.4}s (sliver dropped!)",
            segs[0].start
        );
        assert!(
            (segs[0].end - expected_end).abs() < 1e-6,
            "end mismatch: expected {expected_end:.4}s, got {:.4}s",
            segs[0].end
        );
        // Clean ranges must be a single contiguous range with ZERO gap across t=10.0s!
        assert_eq!(
            segs[0].clean_ranges.len(),
            1,
            "must have zero inter-window gap inside continuous turn: {:?}",
            segs[0].clean_ranges
        );
    }

    #[test]
    fn sliding_window_does_not_fuse_unrelated_speakers_across_silent_seam() {
        let total_samples = 320_000usize;
        // Window 0: Speaker A speaks on slot 0 for global frames 0..50, then silence.
        let mut win0 = vec![[false; NUM_LOCAL_SPEAKERS]; SEGMENTATION_FRAMES];
        for m in &mut win0[0..50] {
            *m = decode_powerset_class(1);
        }
        // Window 1 (base=296): silence throughout overlap; Speaker B happens to land
        // on slot 0 at local frames 200..300 (global frames 496..596).
        let mut win1 = vec![[false; NUM_LOCAL_SPEAKERS]; SEGMENTATION_FRAMES];
        for m in &mut win1[200..300] {
            *m = decode_powerset_class(1);
        }

        let mut decoder = SlidingWindowDecoder::new(total_samples, 16_000.0);
        decoder.push_window(win0, false);
        decoder.push_window(win1, true);
        let mut segs = decoder.finish();
        segs.sort_by(|a, b| a.start.total_cmp(&b.start));

        assert_eq!(
            segs.len(),
            2,
            "unrelated turns across a silent seam must stay separate"
        );
        assert_ne!(
            segs[0].local_group_id, segs[1].local_group_id,
            "unlinked local slots across windows must get distinct group IDs"
        );
    }

    #[test]
    fn sliding_window_detects_in_window_slot_handoff() {
        let total_samples = 160_000usize;
        let mut masks = vec![[false; NUM_LOCAL_SPEAKERS]; 20];
        for m in &mut masks[0..10] {
            *m = decode_powerset_class(1);
        }
        for m in &mut masks[10..20] {
            *m = decode_powerset_class(2);
        }
        let mut decoder = SlidingWindowDecoder::new(total_samples, 16_000.0);
        decoder.push_window(masks, true);
        let mut segs = decoder.finish();
        segs.sort_by(|a, b| a.start.total_cmp(&b.start));

        assert_eq!(segs.len(), 2);
        assert_eq!(
            segs[0].clean_ranges,
            vec![(FRAME_START, FRAME_START + 10 * FRAME_SIZE)]
        );
        assert_eq!(
            segs[1].clean_ranges,
            vec![(FRAME_START + 10 * FRAME_SIZE, FRAME_START + 20 * FRAME_SIZE)]
        );
    }

    /// Brief non-speech dip (< SILENCE_CLOSE_FRAMES) keeps the turn open while
    /// excluding silent frames from `clean_ranges`.
    #[test]
    fn sliding_window_bridges_brief_dip_without_polluting_clean_ranges() {
        let total_samples = 160_000usize;
        let mut classes = vec![0usize; SEGMENTATION_FRAMES];
        for c in &mut classes[0..40] {
            *c = 1;
        }
        // 6-frame (~101 ms) breath pause (< SILENCE_CLOSE_FRAMES = 24)
        for c in &mut classes[46..90] {
            *c = 1;
        }
        let mut decoder = SlidingWindowDecoder::new(total_samples, 16_000.0);
        let masks: Vec<_> = classes.into_iter().map(decode_powerset_class).collect();
        decoder.push_window(masks, true);
        let segs = decoder.finish();

        assert_eq!(segs.len(), 1, "brief dip must keep turn continuous");
        assert_eq!(
            segs[0].clean_ranges,
            vec![
                (FRAME_START, FRAME_START + 40 * FRAME_SIZE),
                (FRAME_START + 46 * FRAME_SIZE, FRAME_START + 90 * FRAME_SIZE),
            ],
            "silent dip frames must be excluded from clean CAM++ ranges"
        );
    }

    /// #8-2 regression: pure-overlap turns inherit their local track's clean
    /// speaker ID when a clean anchor exists, and are dropped when none exists.
    #[test]
    fn assemble_turns_resolves_anchored_overlap_and_drops_unanchored_overlap() {
        let embeddable = vec![SpeechSegment {
            start: 0.0,
            end: 3.0,
            clean_ranges: vec![(0, 48_000)],
            local_group_id: 1,
        }];
        let speaker_ids = vec![0];
        let overlap_only = vec![
            // Same local group 1 (has clean anchor): should inherit speaker 0.
            SpeechSegment {
                start: 4.0,
                end: 5.0,
                clean_ranges: vec![],
                local_group_id: 1,
            },
            // Different local group 2 (never spoke solo): must be dropped.
            SpeechSegment {
                start: 4.0,
                end: 5.0,
                clean_ranges: vec![],
                local_group_id: 2,
            },
        ];

        let turns = assemble_turns(&embeddable, &speaker_ids, &overlap_only, 16_000.0);
        assert_eq!(turns.len(), 2);
        assert_eq!(turns[0].speaker_id, 0);
        assert_eq!(turns[0].start, 0.0);
        assert_eq!(turns[1].speaker_id, 0);
        assert_eq!(turns[1].start, 4.0);
        assert_eq!(turns[1].end, 5.0);
    }
    // ════════════════════════════════════════════════════════════════════
    // REAL-AUDIO SWEEP PROBE (merge_to_limit fix validation): content-free
    // speaker-distribution check on real encrypted recordings, run through
    // the PRODUCTION cluster_speakers path. Sweep-worktree-only provenance;
    // kept here env-gated so Codie can re-verify on the same audio.
    //
    // PRIVACY: clinical audio (PHI). Local-only, content-free: printed
    // output is stage counts and per-speaker duration totals only. No
    // transcript text, no audio content, no segment timestamps.
    //
    // Env:
    //   FERRISCRIBE_SWEEP_AUDIO_DIR     dir containing FE1-encrypted record-*.wav
    //   FERRISCRIBE_SWEEP_MODELS_DIR    dir containing pyannote/*.onnx
    //   FERRISCRIBE_SWEEP_FILES         comma-separated file names
    //   FERRISCRIBE_PROBE_DB_KEY_HEX    32-byte DB key as hex (keychain-free
    //                                   decrypt; avoids the SecurityAgent
    //                                   prompt on freshly-built test binaries)
    // ════════════════════════════════════════════════════════════════════
    #[test]
    fn diar_real_audio_merge_fix_sweep() {
        let Some(audio_dir) = std::env::var_os("FERRISCRIBE_SWEEP_AUDIO_DIR") else {
            eprintln!("skipping: set FERRISCRIBE_SWEEP_AUDIO_DIR");
            return;
        };
        let Some(models_dir) = std::env::var_os("FERRISCRIBE_SWEEP_MODELS_DIR") else {
            eprintln!("skipping: set FERRISCRIBE_SWEEP_MODELS_DIR");
            return;
        };
        let Some(db_key_hex) = std::env::var_os("FERRISCRIBE_PROBE_DB_KEY_HEX") else {
            eprintln!("skipping: set FERRISCRIBE_PROBE_DB_KEY_HEX");
            return;
        };
        let audio_dir = PathBuf::from(&audio_dir);
        let models = PathBuf::from(&models_dir).join("pyannote");
        let segmentation = models.join("segmentation-3.0.onnx");
        let embedding = models.join("wespeaker_en_voxceleb_CAM++.onnx");
        assert!(
            segmentation.exists() && embedding.exists(),
            "models missing"
        );

        let files: Vec<String> = std::env::var("FERRISCRIBE_SWEEP_FILES")
            .unwrap_or_default()
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        assert!(!files.is_empty(), "no files via FERRISCRIBE_SWEEP_FILES");

        let db_key_hex = db_key_hex.to_string_lossy().into_owned();
        let mut db_key = [0u8; 32];
        db_key.copy_from_slice(&hex::decode(db_key_hex.trim()).expect("hex db key"));

        for file in &files {
            let path = audio_dir.join(file);
            assert!(path.exists(), "missing audio file {}", file);
            let file_key = medical_security::file_crypto::derive_file_key(&db_key);
            let bytes = std::fs::read(&path).expect("read recording");
            let plain = medical_security::file_crypto::decrypt_bytes_with_key(&file_key, &bytes)
                .expect("decrypt FE1 recording");
            let cursor = std::io::Cursor::new(&plain);
            let mut reader = hound::WavReader::new(cursor).expect("parse WAV");
            let spec = reader.spec();
            let samples_f32: Vec<f32> = match spec.sample_format {
                hound::SampleFormat::Float => reader.samples::<f32>().map(|s| s.unwrap()).collect(),
                hound::SampleFormat::Int => reader
                    .samples::<i16>()
                    .map(|s| s.unwrap() as f32 / i16::MAX as f32)
                    .collect(),
            };
            let audio = medical_core::types::AudioData {
                samples: samples_f32,
                sample_rate: spec.sample_rate,
                channels: spec.channels,
            };
            let audio_16k = crate::audio_prep::to_16k_mono_f32(&audio);
            let samples = crate::audio_prep::f32_to_i16(&audio_16k);

            // Full production diarize path (max_speakers = 2, same as the app).
            let diarizer = SpeakerDiarizer::new(segmentation.clone(), embedding.clone());
            let turns = diarizer.diarize(&samples, 16000, Some(2)).expect("diarize");

            let mut secs: HashMap<usize, f64> = HashMap::new();
            for t in &turns {
                *secs.entry(t.speaker_id).or_insert(0.0) += t.end - t.start;
            }
            let mut dist: Vec<(usize, f64)> = secs.into_iter().collect();
            dist.sort_by_key(|a| a.0);
            let total: f64 = dist.iter().map(|&(_, s)| s).sum();
            let shares: Vec<String> = dist
                .iter()
                .map(|&(a, s)| format!("{}={:.1}% ({:.1}s)", a, s / total * 100.0, s))
                .collect();
            let alternations = turns
                .windows(2)
                .filter(|w| w[0].speaker_id != w[1].speaker_id)
                .count();
            eprintln!(
                "FIXSWEEP {} turns={} speakers={} dist=[{}] alternations={}",
                file,
                turns.len(),
                dist.len(),
                shares.join(", "),
                alternations
            );
        }
    }

    // ════════════════════════════════════════════════════════════════════
    // P1 Speed Engine + AHC Unit Tests
    // ════════════════════════════════════════════════════════════════════

    #[test]
    fn resolve_worker_count_for_cores_clamps_and_respects_cap() {
        assert_eq!(resolve_worker_count_for_cores(1, None), 1);
        assert_eq!(resolve_worker_count_for_cores(2, None), 2);
        assert_eq!(resolve_worker_count_for_cores(4, None), 2);
        assert_eq!(resolve_worker_count_for_cores(8, None), 4);
        assert_eq!(resolve_worker_count_for_cores(10, None), 5);
        assert_eq!(resolve_worker_count_for_cores(12, None), 6);
        assert_eq!(resolve_worker_count_for_cores(16, None), 8);
        assert_eq!(resolve_worker_count_for_cores(32, None), 8);
        // Caller cap (e.g. Metal concurrent STT cap = 4)
        assert_eq!(resolve_worker_count_for_cores(16, Some(4)), 4);
        assert_eq!(resolve_worker_count_for_cores(4, Some(4)), 2);
        assert_eq!(resolve_worker_count_for_cores(16, Some(0)), 1);
    }

    #[test]
    fn diarizer_session_cache_reuses_grows_evicts_and_never_caches_failures() {
        struct DummyPool(usize);
        let calls = Arc::new(AtomicUsize::new(0));
        let fail = Arc::new(AtomicBool::new(false));
        let now = Arc::new(Mutex::new(Instant::now()));

        let loader: DiarizerPoolLoader<DummyPool> = {
            let calls = Arc::clone(&calls);
            let fail = Arc::clone(&fail);
            Arc::new(move |_seg, _emb, workers| {
                calls.fetch_add(1, AtomicOrdering::SeqCst);
                if fail.load(AtomicOrdering::SeqCst) {
                    Err(AppError::stt_provider("load failed"))
                } else {
                    Ok(Arc::new(DummyPool(workers)))
                }
            })
        };
        let clock: DiarizerCacheClock = {
            let now = Arc::clone(&now);
            Arc::new(move || *now.lock().unwrap())
        };

        let cache = DiarizerSessionCache::with_clock(loader, clock);
        let seg = Path::new("/models/seg.onnx");
        let emb = Path::new("/models/emb.onnx");

        // Empty eviction is a no-op.
        assert!(!cache.evict_if_idle(Duration::from_secs(1800)));

        // Failed load is not cached.
        fail.store(true, AtomicOrdering::SeqCst);
        assert!(cache.get(seg, emb, 4).is_err());
        fail.store(false, AtomicOrdering::SeqCst);

        // Initial load at 4 workers.
        let p4 = cache.get(seg, emb, 4).expect("load 4");
        assert_eq!(p4.0, 4);
        assert_eq!(calls.load(AtomicOrdering::SeqCst), 2);

        // Requesting <= 4 workers reuses the cached pool.
        let p2 = cache.get(seg, emb, 2).expect("reuse 4 for 2");
        assert!(Arc::ptr_eq(&p4, &p2));
        assert_eq!(calls.load(AtomicOrdering::SeqCst), 2);

        // Requesting > 4 workers grows/reloads the pool.
        let p6 = cache.get(seg, emb, 6).expect("grow to 6");
        assert_eq!(p6.0, 6);
        assert!(!Arc::ptr_eq(&p4, &p6));
        assert_eq!(calls.load(AtomicOrdering::SeqCst), 3);

        // While `p6` is still checked out (in-flight, strong_count > 1),
        // `evict_if_idle` must NOT evict it and must refresh `last_used`.
        *now.lock().unwrap() += Duration::from_secs(31 * 60);
        assert!(
            !cache.evict_if_idle(DIARIZER_CACHE_IDLE_TIMEOUT),
            "in-flight pool must not be evicted while held"
        );
        assert_eq!(p6.0, 6);

        // Drop the in-flight handle; since `last_used` was refreshed above,
        // the pool stays cached until a full `DIARIZER_CACHE_IDLE_TIMEOUT`
        // elapses with no active holders.
        drop(p6);
        *now.lock().unwrap() += Duration::from_secs(29 * 60);
        assert!(!cache.evict_if_idle(DIARIZER_CACHE_IDLE_TIMEOUT));
        *now.lock().unwrap() += Duration::from_secs(2 * 60);
        assert!(cache.evict_if_idle(DIARIZER_CACHE_IDLE_TIMEOUT));
        assert!(!cache.evict_if_idle(DIARIZER_CACHE_IDLE_TIMEOUT));

        // Next get reloads.
        let _reloaded = cache.get(seg, emb, 4).expect("reload");
        assert_eq!(calls.load(AtomicOrdering::SeqCst), 4);
    }

    #[test]
    fn diarize_with_cancel_and_f32_bail_immediately_when_pre_cancelled() {
        let diarizer = SpeakerDiarizer::new(
            PathBuf::from("/nonexistent/seg.onnx"),
            PathBuf::from("/nonexistent/emb.onnx"),
        );
        let cancel = CancellationToken::new();
        cancel.cancel();

        let err_i16 = diarizer
            .diarize_with_cancel(&[0i16; 16_000], 16_000, None, &cancel, Some(2))
            .expect_err("pre-cancelled i16 must return Cancelled");
        assert!(matches!(err_i16, AppError::Cancelled));

        let err_f32 = diarizer
            .diarize_f32_with_cancel(&[0.0_f32; 16_000], 16_000, None, &cancel, Some(2))
            .expect_err("pre-cancelled f32 must return Cancelled");
        assert!(matches!(err_f32, AppError::Cancelled));
    }

    #[test]
    fn audio_samples_f32_and_i16_produce_consistent_fbank_and_seg_inputs() {
        let raw_f32 = vec![0.0_f32, 0.5, -0.5, 1.0, -1.0, f32::NAN];
        let raw_i16: Vec<i16> = vec![0, 16_384, -16_384, 32_767, -32_768, 0];

        let mut seg_from_f32 = vec![0.0_f32; 8];
        let mut seg_from_i16 = vec![0.0_f32; 8];
        AudioSamples::F32(&raw_f32).fill_segmentation_window(0, 6, &mut seg_from_f32, true);
        AudioSamples::I16(&raw_i16).fill_segmentation_window(0, 6, &mut seg_from_i16, true);
        for (a, b) in seg_from_f32.iter().zip(seg_from_i16.iter()) {
            assert!((a - b).abs() < 1e-4, "unit-normalized mismatch: {a} vs {b}");
        }
        assert_eq!(seg_from_f32[6], 0.0);
        assert_eq!(seg_from_f32[7], 0.0);

        let mut fbank_f32 = Vec::new();
        let mut fbank_i16 = Vec::new();
        AudioSamples::F32(&raw_f32).gather_fbank_f32(&[(0, 6)], &mut fbank_f32);
        AudioSamples::I16(&raw_i16).gather_fbank_f32(&[(0, 6)], &mut fbank_i16);
        assert_eq!(fbank_f32.len(), 6);
        for (a, b) in fbank_f32.iter().zip(fbank_i16.iter()) {
            assert!((a - b).abs() < 1e-4, "fbank mismatch: {a} vs {b}");
        }
    }

    #[test]
    fn build_cannot_link_pairs_detects_simultaneous_overlap_not_adjacent_handoff() {
        let segs = vec![
            SpeechSegment {
                start: 0.0,
                end: 4.0,
                clean_ranges: vec![(0, 48_000)],
                local_group_id: 0,
            },
            // Overlaps seg 0 by 1.0 s on a different local group -> cannot-link!
            SpeechSegment {
                start: 3.0,
                end: 6.0,
                clean_ranges: vec![(64_000, 96_000)],
                local_group_id: 1,
            },
            // Adjacent handoff starting right at 6.0 s -> NOT a cannot-link!
            SpeechSegment {
                start: 6.0,
                end: 9.0,
                clean_ranges: vec![(96_000, 144_000)],
                local_group_id: 2,
            },
        ];
        let pairs = build_cannot_link_pairs(&segs);
        assert_eq!(pairs, vec![(0, 1)]);
    }

    #[test]
    fn ahc_duration_weighted_merge_normalizes_centroid_and_weights_by_clean_duration() {
        let mut clusters: HashMap<usize, AhcCluster> = HashMap::new();
        clusters.insert(
            0,
            AhcCluster {
                centroid: Array1::from_vec(vec![1.0, 0.0]),
                clean_duration_s: 9.0,
                total_duration_s: 10.0,
                weight: 1,
                members: vec![0],
                cannot_link: HashSet::new(),
            },
        );
        clusters.insert(
            1,
            AhcCluster {
                centroid: Array1::from_vec(vec![0.0, 1.0]),
                clean_duration_s: 1.0,
                total_duration_s: 1.5,
                weight: 1,
                members: vec![1],
                cannot_link: HashSet::new(),
            },
        );

        merge_ahc_clusters(&mut clusters, 0, 1);
        let c = &clusters[&0];
        let norm = c.centroid.dot(&c.centroid).sqrt();
        assert!((norm - 1.0).abs() < 1e-6, "centroid must stay unit L2 norm");
        // Weighted 9:1 -> ratio c[0]/c[1] must be 9.0.
        assert!((c.centroid[0] / c.centroid[1] - 9.0).abs() < 1e-5);
        assert!((c.clean_duration_s - 10.0).abs() < 1e-9);
        assert!((c.total_duration_s - 11.5).abs() < 1e-9);
    }

    #[test]
    fn ahc_cannot_link_prevents_merging_overlapping_speakers() {
        // Two very similar embeddings (cos ~0.95) that overlap simultaneously:
        // cannot-link must keep them in distinct clusters!
        let embeddings = vec![
            vec![1.0, 0.0],
            vec![0.95, 0.31], // cos ≈ 0.95 with seg 0, but overlaps seg 0!
            vec![0.99, 0.02], // belongs to seg 0
        ];
        let durations = vec![3.0, 3.0, 3.0];
        let cannot_link = vec![(0, 1)];
        let ids =
            cluster_speakers_ahc(&embeddings, &durations, &durations, &cannot_link, 0.7, None);
        assert_ne!(
            ids[0], ids[1],
            "simultaneously overlapping turns must never merge"
        );
        assert_eq!(
            ids[0], ids[2],
            "non-overlapping matching turn merges with seg 0"
        );
    }

    #[test]
    fn ahc_deferred_short_turns_assign_against_converged_centroids_with_cannot_link() {
        // Long turns: Speaker 0 [1, 0] (5s), Speaker 1 [0, 1] (5s).
        // Short backchannel (0.4s): noisy embedding slightly closer to Speaker 0
        // [0.75, 0.66], BUT it overlaps Speaker 0 simultaneously! Cannot-link must
        // route the backchannel to Speaker 1 without spawning a 3rd speaker.
        let embeddings = vec![
            vec![1.0, 0.0],
            vec![0.0, 1.0],
            vec![0.75, 0.66],
            vec![0.90, 0.43], // non-overlapping short turn -> Speaker 0
        ];
        let clean_durs = vec![5.0, 5.0, 0.4, 0.4];
        let total_durs = vec![5.0, 5.0, 0.6, 0.4];
        let cannot_link = vec![(0, 2)];

        let ids = cluster_speakers_ahc(
            &embeddings,
            &clean_durs,
            &total_durs,
            &cannot_link,
            0.7,
            None,
        );
        assert_eq!(ids[0], 0);
        assert_eq!(ids[1], 1);
        assert_eq!(
            ids[2], 1,
            "overlapping short backchannel must route to non-conflicting Speaker 1"
        );
        assert_eq!(
            ids[3], 0,
            "non-overlapping short turn must route to closest converged centroid"
        );
    }

    #[test]
    fn ahc_falls_back_to_all_turns_when_none_reach_one_second() {
        let embeddings = vec![vec![1.0, 0.0], vec![0.0, 1.0], vec![0.99, 0.01]];
        let short_durs = vec![0.5, 0.6, 0.4];
        let ids = cluster_speakers_ahc(&embeddings, &short_durs, &short_durs, &[], 0.7, None);
        assert_eq!(ids[0], ids[2]);
        assert_ne!(ids[0], ids[1]);
    }

    #[test]
    fn ahc_max_speakers_respects_cannot_link_and_duration_ranking() {
        // 3 clusters capped to max_speakers=2:
        // Cluster 0 (20s), Cluster 1 (18s), Cluster 2 (3s).
        // Cluster 2 has slightly higher cosine to 0 (0.65) than 1 (0.60),
        // BUT has a cannot-link with 0 -> must absorb into 1!
        let embeddings = vec![
            vec![1.0, 0.0, 0.0],
            vec![0.0, 1.0, 0.0],
            vec![0.65, 0.60, 0.46],
        ];
        let durs = vec![20.0, 18.0, 3.0];
        let cannot_link = vec![(0, 2)];
        let ids = cluster_speakers_ahc(&embeddings, &durs, &durs, &cannot_link, 0.85, Some(2));
        assert_ne!(ids[0], ids[1]);
        assert_eq!(
            ids[2], ids[1],
            "max_speakers absorption should prefer non-conflicting protected speaker"
        );
    }

    #[test]
    fn ahc_deferred_short_backchannel_spawns_second_speaker_under_max_speakers_when_headroom_exists()
     {
        // Clinical edge case: Speaker 0 gives long monologues (>= 1.0s) so AHC
        // converges to 1 cluster, while Speaker 1 only utters short (< 1.0s)
        // overlapping backchannels. Under max_speakers = Some(2), clusters.len() == 1 < 2
        // has room for Speaker 2, so cannot-link must spawn a new cluster rather
        // than folding the overlapping backchannel into Speaker 0.
        let embeddings = vec![
            vec![1.0, 0.0],   // seg 0: Speaker 0 long turn (6.0s)
            vec![0.98, 0.2],  // seg 1: Speaker 0 long turn (5.0s)
            vec![0.4, 0.92],  // seg 2: Speaker 1 short backchannel (0.4s) overlapping seg 0
            vec![0.35, 0.94], // seg 3: Speaker 1 short backchannel (0.45s) overlapping seg 1
        ];
        let clean_durs = vec![6.0, 5.0, 0.4, 0.45];
        let total_durs = vec![6.0, 5.0, 0.5, 0.55];
        let cannot_link = vec![(0, 2), (1, 3)];

        let ids = cluster_speakers_ahc(
            &embeddings,
            &clean_durs,
            &total_durs,
            &cannot_link,
            0.7,
            Some(2),
        );
        assert_eq!(ids[0], ids[1], "Speaker 0 long turns stay together");
        assert_ne!(
            ids[2], ids[0],
            "overlapping short backchannel must spawn Speaker 2 when clusters.len() < max_speakers"
        );
        assert_eq!(
            ids[3], ids[2],
            "second short backchannel joins Speaker 2 without exceeding max_speakers=2"
        );
        let unique: HashSet<usize> = ids.iter().copied().collect();
        assert_eq!(unique.len(), 2);
    }

    /// Empirical P1 A/B benchmark on real local pyannote models against
    /// `tests/diar_eval_ami/ami_en2009c_290-380_sdm.wav` + `tests/diar_eval/`.
    ///
    /// Run with:
    /// `FERRISCRIBE_P1_AB_EVAL=1 CARGO_TARGET_DIR=... cargo test -p medical-stt-providers --lib p1_ab_eval_ami_and_nosilence -- --nocapture`
    #[test]
    fn p1_ab_eval_ami_and_nosilence() {
        if std::env::var_os("FERRISCRIBE_P1_AB_EVAL").is_none() {
            eprintln!("skipping: set FERRISCRIBE_P1_AB_EVAL=1 to run");
            return;
        }
        let home = std::env::var("HOME").expect("HOME set");
        let models_dir = PathBuf::from(&home)
            .join("Library/Application Support/rust-medical-assistant/models/pyannote");
        let seg_path = models_dir.join("segmentation-3.0.onnx");
        let emb_path = models_dir.join("wespeaker_en_voxceleb_CAM++.onnx");
        assert!(
            seg_path.exists() && emb_path.exists(),
            "pyannote models missing at {}",
            models_dir.display()
        );

        let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let ami_wav = manifest_dir.join("tests/diar_eval_ami/ami_en2009c_290-380_sdm.wav");
        let ami_ref = manifest_dir.join("tests/diar_eval_ami/ami_en2009c_290-380_reference.json");
        let nosil_wav = manifest_dir.join("tests/diar_eval/mix_two_speaker_nosilence.wav");
        let nosil_ref = manifest_dir.join("tests/diar_eval/ground_truth.json");

        let load_wav_i16 = |p: &Path| -> Vec<i16> {
            let mut r = hound::WavReader::open(p).expect("open wav");
            r.samples::<i16>().map(|s| s.expect("sample")).collect()
        };

        let ami_samples = load_wav_i16(&ami_wav);
        let nosil_samples = load_wav_i16(&nosil_wav);

        // Parse AMI reference turns by merging adjacent same-speaker words within 0.3s gap.
        let ami_json: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&ami_ref).expect("read ami ref")).unwrap();
        let mut ami_gt_turns: Vec<(usize, f64, f64)> = Vec::new();
        for w in ami_json["words"].as_array().unwrap() {
            let spk = match w["speaker"].as_str().unwrap() {
                "A" => 0usize,
                "B" => 1usize,
                other => panic!("unexpected speaker {other}"),
            };
            let s = w["start"].as_f64().unwrap();
            let e = w["end"].as_f64().unwrap();
            if let Some(last) = ami_gt_turns.iter_mut().rev().find(|(sp, _, _)| *sp == spk)
                && s - last.2 <= 0.3
            {
                last.2 = last.2.max(e);
            } else {
                ami_gt_turns.push((spk, s, e));
            }
        }

        let nosil_json: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&nosil_ref).expect("read nosil ref")).unwrap();
        let nosil_gt_turns: Vec<(usize, f64, f64)> = nosil_json["turns"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| {
                let sp = if t["speaker"].as_str().unwrap() == "spk_A" {
                    0
                } else {
                    1
                };
                (sp, t["start"].as_f64().unwrap(), t["end"].as_f64().unwrap())
            })
            .collect();

        // Multi-speaker DER breakdown (handles overlapping GT and overlapping hyp turns).
        let score_der = |turns: &[SpeakerTurn],
                         gt_turns: &[(usize, f64, f64)],
                         duration_s: f64,
                         collar_s: f64|
         -> (f64, f64, f64, f64) {
            const STEP: f64 = 0.01;
            let hyp_ids: Vec<usize> = {
                let mut v: Vec<usize> = turns.iter().map(|t| t.speaker_id).collect();
                v.sort_unstable();
                v.dedup();
                v
            };
            let gt_ids: Vec<usize> = {
                let mut v: Vec<usize> = gt_turns.iter().map(|&(s, _, _)| s).collect();
                v.sort_unstable();
                v.dedup();
                v
            };
            if hyp_ids.is_empty() {
                return (1.0, 1.0, 0.0, 0.0);
            }
            let boundaries: Vec<f64> = gt_turns
                .iter()
                .flat_map(|&(_, s, e)| [s, e])
                .filter(|&b| b > 0.0 && b < duration_s)
                .collect();

            // Enumerate all injective mappings hyp -> gt (standard NIST/pyannote DER:
            // two distinct hypothesis speakers cannot map to the same GT speaker).
            // Each hyp speaker maps either to a distinct gt_id (0..gt_ids.len()) or
            // to `None` (unmatched, always counts as confusion).
            let n_opts = gt_ids.len() + 1; // last index = unmatched
            let mut choice = vec![0usize; hyp_ids.len()];
            let mut best = (f64::INFINITY, 0.0, 0.0, 0.0);
            loop {
                let mut used_gt = vec![false; gt_ids.len()];
                let mut valid = true;
                for &c in &choice {
                    if c < gt_ids.len() {
                        if used_gt[c] {
                            valid = false;
                            break;
                        }
                        used_gt[c] = true;
                    }
                }
                if valid {
                    let mut miss = 0.0_f64;
                    let mut fa = 0.0_f64;
                    let mut conf = 0.0_f64;
                    let mut total_gt = 0.0_f64;
                    let mut t = 0.0_f64;
                    while t < duration_s {
                        let collared =
                            collar_s > 0.0 && boundaries.iter().any(|&b| (t - b).abs() <= collar_s);
                        if !collared {
                            let mut gt_active: Vec<usize> = Vec::new();
                            for &(sp, s, e) in gt_turns {
                                if t >= s && t < e && !gt_active.contains(&sp) {
                                    gt_active.push(sp);
                                }
                            }
                            let mut hyp_active: Vec<usize> = Vec::new();
                            let mut hyp_unmatched = 0usize;
                            for tr in turns {
                                if t >= tr.start && t < tr.end {
                                    let hi =
                                        hyp_ids.iter().position(|&h| h == tr.speaker_id).unwrap();
                                    let c = choice[hi];
                                    if c < gt_ids.len() {
                                        let mapped = gt_ids[c];
                                        if !hyp_active.contains(&mapped) {
                                            hyp_active.push(mapped);
                                        }
                                    } else {
                                        hyp_unmatched += 1;
                                    }
                                }
                            }
                            let n_ref = gt_active.len();
                            let n_hyp = hyp_active.len() + hyp_unmatched;
                            let n_match =
                                gt_active.iter().filter(|g| hyp_active.contains(g)).count();
                            total_gt += (n_ref as f64) * STEP;
                            if n_ref > n_hyp {
                                miss += ((n_ref - n_hyp) as f64) * STEP;
                            } else if n_hyp > n_ref {
                                fa += ((n_hyp - n_ref) as f64) * STEP;
                            }
                            conf += ((n_ref.min(n_hyp) - n_match) as f64) * STEP;
                        }
                        t += STEP;
                    }
                    if total_gt > 0.0 {
                        let der = (miss + fa + conf) / total_gt;
                        if der < best.0 {
                            best = (der, miss / total_gt, fa / total_gt, conf / total_gt);
                        }
                    }
                }
                let mut i = choice.len();
                loop {
                    if i == 0 {
                        return best;
                    }
                    i -= 1;
                    choice[i] += 1;
                    if choice[i] < n_opts {
                        break;
                    }
                    choice[i] = 0;
                }
            }
        };

        // 0) Verify B=4 batched segmentation matches B=1 unbatched segmentation
        //    AND inspect raw vs unit-normalized segmentation frame differences!
        {
            let env = ort_environment().unwrap();
            let mut s_seg = Session::builder(env)
                .unwrap()
                .with_optimization_level(GraphOptimizationLevel::Level3)
                .unwrap()
                .with_intra_threads(1)
                .unwrap()
                .commit_from_file(&seg_path)
                .unwrap();
            let win_sz = 160_000usize;
            for (scale_name, norm) in [("RAW_i16", false), ("UNIT_f32", true)] {
                let mut b4_buf = vec![0.0_f32; 4 * win_sz];
                for k in 0..4 {
                    let st = k * HOP_SAMPLES;
                    let en = (st + win_sz).min(ami_samples.len());
                    AudioSamples::I16(&ami_samples).fill_segmentation_window(
                        st,
                        en,
                        &mut b4_buf[k * win_sz..(k + 1) * win_sz],
                        norm,
                    );
                }
                let inp4 = TensorRef::from_array_view(([4_usize, 1, win_sz], &*b4_buf)).unwrap();
                let d4_vec = {
                    let out4 = s_seg.run(ort::inputs![inp4]).unwrap();
                    let (_, o4) = out4.iter().next().unwrap();
                    let (_, d4) = o4.try_extract_tensor::<f32>().unwrap();
                    d4.to_vec()
                };

                let mut max_diff = 0.0_f32;
                let mut class_diffs = 0usize;
                for k in 0..4 {
                    let inp1 = TensorRef::from_array_view((
                        [1_usize, 1, win_sz],
                        &b4_buf[k * win_sz..(k + 1) * win_sz],
                    ))
                    .unwrap();
                    let d1_vec = {
                        let out1 = s_seg.run(ort::inputs![inp1]).unwrap();
                        let (_, o1) = out1.iter().next().unwrap();
                        let (_, d1) = o1.try_extract_tensor::<f32>().unwrap();
                        d1.to_vec()
                    };
                    let base = k * SEGMENTATION_FRAMES * SEGMENTATION_CHANNELS;
                    for f in 0..SEGMENTATION_FRAMES {
                        let off = f * SEGMENTATION_CHANNELS;
                        let mut a4 = 0;
                        let mut a1 = 0;
                        for c in 0..SEGMENTATION_CHANNELS {
                            let v4 = d4_vec[base + off + c];
                            let v1 = d1_vec[off + c];
                            max_diff = max_diff.max((v4 - v1).abs());
                            if v4 > d4_vec[base + off + a4] {
                                a4 = c;
                            }
                            if v1 > d1_vec[off + a1] {
                                a1 = c;
                            }
                        }
                        if a4 != a1 {
                            class_diffs += 1;
                        }
                    }
                }
                eprintln!(
                    "SEG B=4 vs B=1 ({scale_name}): max_logit_diff={max_diff:.6}, argmax_class_diffs={class_diffs}/{}",
                    4 * SEGMENTATION_FRAMES
                );
            }
        }

        // 1) Verify CAM++ GraphOptimizationLevel::Disable vs Level3 cosine == 1.0
        {
            let env = ort_environment().unwrap();
            let mut s_dis = Session::builder(env)
                .unwrap()
                .with_optimization_level(GraphOptimizationLevel::Disable)
                .unwrap()
                .with_intra_threads(1)
                .unwrap()
                .commit_from_file(&emb_path)
                .unwrap();
            let mut s_l3 = Session::builder(env)
                .unwrap()
                .with_optimization_level(GraphOptimizationLevel::Level3)
                .unwrap()
                .with_intra_threads(1)
                .unwrap()
                .commit_from_file(&emb_path)
                .unwrap();
            let mut f32_slice = vec![0.0_f32; 48_000];
            knf_rs::convert_integer_to_float_audio(&ami_samples[0..48_000], &mut f32_slice);
            let feats = knf_rs::compute_fbank(&f32_slice).unwrap();
            let shape = feats.shape().to_vec();
            let raw = feats.into_raw_vec_and_offset().0;
            let t1 = Tensor::from_array((
                [1_usize, shape[0], shape[1]],
                raw.clone().into_boxed_slice(),
            ))
            .unwrap();
            let t2 = Tensor::from_array(([1_usize, shape[0], shape[1]], raw.into_boxed_slice()))
                .unwrap();
            let o1 = s_dis.run(ort::inputs!["feats" => t1]).unwrap();
            let o2 = s_l3.run(ort::inputs!["feats" => t2]).unwrap();
            let e1 = Array1::from_vec(
                l2_normalize(
                    o1.get("embs")
                        .unwrap()
                        .try_extract_tensor::<f32>()
                        .unwrap()
                        .1,
                )
                .unwrap(),
            );
            let e2 = Array1::from_vec(
                l2_normalize(
                    o2.get("embs")
                        .unwrap()
                        .try_extract_tensor::<f32>()
                        .unwrap()
                        .1,
                )
                .unwrap(),
            );
            let cos = cosine_similarity(&e1, &e2);
            eprintln!("CAM++ Disable vs Level3 cosine = {:.8}", cos);
            assert!(cos >= 0.999999, "CAM++ Level3 diverged: cos={cos}");
        }

        // 2) A/B matrix on AMI SDM (90s, max_speakers=2) + NoSilence (22s, max_speakers=None)
        let diarizer = SpeakerDiarizer::new(seg_path.clone(), emb_path.clone());
        let cancel = CancellationToken::new();

        // Cold run (builds pool)
        global_diarizer_cache().clear();
        let t0 = Instant::now();
        let ami_norm_cold = diarizer
            .diarize_samples_inner(
                AudioSamples::I16(&ami_samples),
                16_000,
                Some(2),
                &cancel,
                None,
                true,
                0.5,
                0.7,
            )
            .expect("ami norm cold");
        let cold_ms = t0.elapsed().as_millis();

        // Warm runs for all A/B cells
        for (label, norm_seg, min_turn_s, ahc_thresh) in [
            ("RAW_i16  min=0.50 thr=0.70", false, 0.50, 0.70),
            ("UNIT_f32 min=0.50 thr=0.70", true, 0.50, 0.70),
            ("UNIT_f32 min=0.25 thr=0.70", true, 0.25, 0.70),
            ("RAW_i16  min=0.25 thr=0.70", false, 0.25, 0.70),
            ("UNIT_f32 min=0.50 thr=0.60", true, 0.50, 0.60),
            ("UNIT_f32 min=0.25 thr=0.60", true, 0.25, 0.60),
        ] {
            let t_ami = Instant::now();
            let ami_turns = diarizer
                .diarize_samples_inner(
                    AudioSamples::I16(&ami_samples),
                    16_000,
                    Some(2),
                    &cancel,
                    None,
                    norm_seg,
                    min_turn_s,
                    ahc_thresh,
                )
                .expect("ami");
            let ami_ms = t_ami.elapsed().as_millis();
            let (d25, m25, f25, c25) = score_der(&ami_turns, &ami_gt_turns, 90.0, 0.25);
            let (d0, m0, f0, c0) = score_der(&ami_turns, &ami_gt_turns, 90.0, 0.0);

            let t_ns = Instant::now();
            let ns_turns = diarizer
                .diarize_samples_inner(
                    AudioSamples::I16(&nosil_samples),
                    16_000,
                    None,
                    &cancel,
                    None,
                    norm_seg,
                    min_turn_s,
                    ahc_thresh,
                )
                .expect("nosil");
            let ns_ms = t_ns.elapsed().as_millis();
            let (nd25, nm25, nf25, nc25) = score_der(&ns_turns, &nosil_gt_turns, 22.0, 0.25);

            eprintln!(
                "[{label}] AMI(90s, {ami_ms}ms, turns={}): DER25={:.2}% (Miss={:.2}% FA={:.2}% Conf={:.2}%) | DER0={:.2}% (Miss={:.2}% FA={:.2}% Conf={:.2}%) || NoSil(22s, {ns_ms}ms, turns={}): DER25={:.2}% (Miss={:.2}% FA={:.2}% Conf={:.2}%)",
                ami_turns.len(),
                d25 * 100.0,
                m25 * 100.0,
                f25 * 100.0,
                c25 * 100.0,
                d0 * 100.0,
                m0 * 100.0,
                f0 * 100.0,
                c0 * 100.0,
                ns_turns.len(),
                nd25 * 100.0,
                nm25 * 100.0,
                nf25 * 100.0,
                nc25 * 100.0,
            );
        }
        eprintln!(
            "Cold AMI run (incl. session pool build): {cold_ms}ms, turns={}",
            ami_norm_cold.len()
        );
        for (i, t) in ami_norm_cold.iter().take(15).enumerate() {
            eprintln!(
                "  AMI hyp turn[{i}]: spk={} {:.2}..{:.2} ({:.2}s)",
                t.speaker_id,
                t.start,
                t.end,
                t.end - t.start
            );
        }
        // Check legacy single-worker B=1 Disable-opt baseline timing on AMI (90s)
        {
            let env = ort_environment().unwrap();
            let t_base = Instant::now();
            let mut s_seg = Session::builder(env)
                .unwrap()
                .with_intra_threads(1)
                .unwrap()
                .commit_from_file(&seg_path)
                .unwrap();
            let mut s_emb = Session::builder(env)
                .unwrap()
                .with_optimization_level(GraphOptimizationLevel::Disable)
                .unwrap()
                .with_intra_threads(1)
                .unwrap()
                .commit_from_file(&emb_path)
                .unwrap();
            let win_sz = 160_000usize;
            let mut starts = vec![0usize];
            let mut ns = 0usize;
            while ns + win_sz < ami_samples.len() {
                ns += HOP_SAMPLES;
                starts.push(ns);
            }
            let mut win_buf = vec![0.0_f32; win_sz];
            let mut dec = SlidingWindowDecoder::new(ami_samples.len(), 16_000.0);
            for (wi, &cs) in starts.iter().enumerate() {
                let ce = (cs + win_sz).min(ami_samples.len());
                AudioSamples::I16(&ami_samples).fill_segmentation_window(
                    cs,
                    ce,
                    &mut win_buf,
                    false,
                );
                let inp = TensorRef::from_array_view(([1_usize, 1, win_sz], &*win_buf)).unwrap();
                let out = s_seg.run(ort::inputs![inp]).unwrap();
                let (_, o_val) = out.iter().next().unwrap();
                let (sh, da) = o_val.try_extract_tensor::<f32>().unwrap();
                let sh_u: Vec<usize> = sh.iter().map(|&d| d as usize).collect();
                let vw = ArrayViewD::<f32>::from_shape(IxDyn(&sh_u), da).unwrap();
                let fr = vw.outer_iter().next().unwrap();
                let mut masks = Vec::with_capacity(SEGMENTATION_FRAMES);
                for f in fr.axis_iter(ndarray::Axis(0)) {
                    let mi = f
                        .iter()
                        .enumerate()
                        .max_by(|a, b| a.1.total_cmp(b.1).then_with(|| b.0.cmp(&a.0)))
                        .map(|(i, _)| i)
                        .unwrap_or(0);
                    masks.push(decode_powerset_class(mi));
                }
                dec.push_window(masks, wi + 1 == starts.len());
            }
            let segs: Vec<SpeechSegment> = dec
                .finish()
                .into_iter()
                .filter(|s| s.duration_s() >= 0.5 && s.clean_duration_s(16_000.0) >= 0.25)
                .collect();
            let mut f32_buf = Vec::new();
            for s in &segs {
                AudioSamples::I16(&ami_samples).gather_fbank_f32(&s.clean_ranges, &mut f32_buf);
                let fb = knf_rs::compute_fbank(&f32_buf).unwrap();
                let sh = fb.shape().to_vec();
                let raw = fb.into_raw_vec_and_offset().0;
                let inp =
                    Tensor::from_array(([1_usize, sh[0], sh[1]], raw.into_boxed_slice())).unwrap();
                let _ = s_emb.run(ort::inputs!["feats" => inp]).unwrap();
            }
            let base_ms = t_base.elapsed().as_millis();
            eprintln!(
                "Legacy baseline AMI (90s, cold reload, B=1, W=1, Disable CAM++): {base_ms}ms, segs={}",
                segs.len()
            );
        }

        // 3) Measure single-worker (W=1) warm time for speedup ratio comparison
        let t_w1 = Instant::now();
        let _ = diarizer
            .diarize_samples_inner(
                AudioSamples::I16(&ami_samples),
                16_000,
                Some(2),
                &cancel,
                Some(1),
                true,
                0.50,
                0.70,
            )
            .expect("ami w1");
        let w1_ms = t_w1.elapsed().as_millis();
        eprintln!(
            "Warm AMI W=1 (batched B=4, Level3): {w1_ms}ms | default W={}",
            resolve_diarizer_worker_count(None)
        );
    }

    #[test]
    fn diarize_best_available_pre_cancelled_returns_cancelled_error() {
        let dir = tempfile::tempdir().unwrap();
        let cancel = CancellationToken::new();
        cancel.cancel();
        let err = diarize_best_available(
            dir.path(),
            &[0.1_f32; 1600],
            16_000,
            Some(2),
            None,
            Some(&cancel),
        )
        .unwrap_err();
        assert!(matches!(err, AppError::Cancelled));
    }

    #[test]
    fn diarize_best_available_empty_audio_falls_back_to_pyannote30_when_c1_absent() {
        let dir = tempfile::tempdir().unwrap();
        let out = diarize_best_available(dir.path(), &[], 16_000, Some(2), None, None).unwrap();
        assert_eq!(out.engine, ENGINE_PYANNOTE30);
        assert!(out.turns.is_empty());
        assert!(out.exclusive_turns.is_none());
    }

    #[test]
    fn diarize_best_available_selects_community1_when_all_four_artifacts_exist() {
        let dir = tempfile::tempdir().unwrap();
        let c1_dir = crate::models::community1_dir(dir.path());
        std::fs::create_dir_all(&c1_dir).unwrap();
        for entry in crate::models::COMMUNITY1_CATALOG {
            let file = std::fs::File::create(c1_dir.join(entry.filename)).unwrap();
            file.set_len(entry.size_bytes).unwrap();
        }
        // Accepts both app_data_dir and {app_data_dir}/models
        assert_eq!(
            resolve_community1_app_data_dir(dir.path()).as_deref(),
            Some(dir.path())
        );
        assert_eq!(
            resolve_community1_app_data_dir(&dir.path().join("models")).as_deref(),
            Some(dir.path())
        );

        // Empty audio short-circuits inside Community1Diarizer and returns engine = "community-1"
        let out = diarize_best_available(dir.path(), &[], 16_000, Some(2), None, None).unwrap();
        assert_eq!(out.engine, ENGINE_COMMUNITY1);
        assert!(out.turns.is_empty());
        assert_eq!(out.exclusive_turns, Some(vec![]));
    }

    #[test]
    fn infer_app_data_dir_handles_standard_and_flat_paths() {
        let std_seg = Path::new("/tmp/app/models/pyannote/segmentation-3.0.onnx");
        assert_eq!(
            infer_app_data_dir_from_pyannote_path(std_seg),
            Some(PathBuf::from("/tmp/app"))
        );
        let flat_seg = Path::new("/tmp/segmentation-3.0.onnx");
        assert_eq!(infer_app_data_dir_from_pyannote_path(flat_seg), None);
    }

    #[test]
    fn precomputed_diarization_round_trip_preserves_turns_exclusive_and_engine() {
        let orig = DiarizationOutput {
            turns: vec![SpeakerTurn {
                speaker_id: 0,
                start: 0.5,
                end: 2.0,
            }],
            exclusive_turns: Some(vec![SpeakerTurn {
                speaker_id: 0,
                start: 0.5,
                end: 1.9,
            }]),
            engine: ENGINE_COMMUNITY1,
        };
        let pre = orig.to_precomputed();
        let back = DiarizationOutput::from_precomputed(&pre);
        assert_eq!(back, orig);
    }

    #[test]
    fn ort_environment_points_to_shared_environment_and_evict_forwards_to_community1() {
        let src = include_str!("diarization.rs");
        assert!(
            src.contains("crate::shared_ort_environment()"),
            "diarization::ort_environment must delegate to crate::shared_ort_environment()"
        );
        assert!(
            src.contains("crate::community1::set_exit_rearm_hook(hook)"),
            "set_exit_rearm_hook must forward to community1"
        );
        assert!(
            src.contains("crate::community1::evict_idle_sessions(max_idle)"),
            "evict_diarizer_cache_if_idle must forward to community1"
        );
        // Safe to call when caches are empty (no panic).
        let _ = evict_diarizer_cache_if_idle(Duration::from_secs(60));
    }

    #[test]
    fn argmax_powerset_logits_ignores_nan_and_inf_and_falls_back_to_silence() {
        // +NaN in channel 6 ({S1, S2}) must NEVER win over finite channel 1 ({S0}).
        assert_eq!(
            argmax_powerset_logits([-5.0, -0.2, -4.0, -4.0, -4.0, -4.0, f32::NAN]),
            1
        );
        // All non-finite logits must fall back to class 0 (silence).
        assert_eq!(argmax_powerset_logits([f32::NAN; 7]), 0);
        assert_eq!(argmax_powerset_logits([f32::INFINITY; 7]), 0);
        assert_eq!(argmax_powerset_logits([f32::NEG_INFINITY; 7]), 0);
        // Ties break deterministically to lowest index.
        assert_eq!(argmax_powerset_logits([-1.0, -1.0, -2.0]), 0);
    }

    #[test]
    fn diarizer_session_cache_invalidates_on_file_change_and_loads_outside_lock() {
        use std::sync::Barrier;

        struct DummyPool(usize);
        let dir = tempfile::tempdir().unwrap();
        let seg = dir.path().join("seg.onnx");
        let emb = dir.path().join("emb.onnx");
        std::fs::write(&seg, b"v1-seg").unwrap();
        std::fs::write(&emb, b"v1-emb").unwrap();

        let loads = Arc::new(AtomicUsize::new(0));
        let loader: DiarizerPoolLoader<DummyPool> = {
            let loads = Arc::clone(&loads);
            Arc::new(move |_, _, workers| {
                let id = loads.fetch_add(1, AtomicOrdering::SeqCst) + 1;
                Ok(Arc::new(DummyPool(id * 10 + workers)))
            })
        };
        let cache = DiarizerSessionCache::new(loader);

        let p1 = cache.get(&seg, &emb, 2).unwrap();
        let p2 = cache.get(&seg, &emb, 2).unwrap();
        assert!(Arc::ptr_eq(&p1, &p2));
        assert_eq!(loads.load(AtomicOrdering::SeqCst), 1);

        // Replacing model file on disk (different length) must invalidate cache!
        std::fs::write(&seg, b"v2-seg-updated-bytes").unwrap();
        let p3 = cache.get(&seg, &emb, 2).unwrap();
        assert!(!Arc::ptr_eq(&p1, &p3));
        assert_eq!(loads.load(AtomicOrdering::SeqCst), 2);

        // Out-of-lock loading: `evict_if_idle` on another thread must NOT block
        // while `loader` is in progress!
        let entered = Arc::new(Barrier::new(2));
        let release = Arc::new(Barrier::new(2));
        let slow_loader: DiarizerPoolLoader<DummyPool> = {
            let entered = Arc::clone(&entered);
            let release = Arc::clone(&release);
            Arc::new(move |_, _, _| {
                entered.wait();
                release.wait();
                Ok(Arc::new(DummyPool(99)))
            })
        };
        let slow_cache = Arc::new(DiarizerSessionCache::new(slow_loader));
        let c_bg = Arc::clone(&slow_cache);
        let seg_bg = seg.clone();
        let emb_bg = emb.clone();
        let t = std::thread::spawn(move || c_bg.get(&seg_bg, &emb_bg, 1).unwrap());

        entered.wait();
        // Cache lock MUST be free while `slow_loader` is blocked on `release`.
        assert!(!slow_cache.evict_if_idle(Duration::from_secs(0)));
        release.wait();
        assert_eq!(t.join().unwrap().0, 99);
    }

    #[test]
    fn diarize_best_available_falls_back_to_pyannote30_when_community1_fails_to_load() {
        let dir = tempfile::tempdir().unwrap();
        // Seed corrupt (zero-filled) community-1 catalog files so
        // `resolve_community1_app_data_dir` selects community-1, which then
        // fails to load `xvec_transform.npz`.
        let c1_dir = crate::models::community1_dir(dir.path());
        std::fs::create_dir_all(&c1_dir).unwrap();
        for entry in crate::models::COMMUNITY1_CATALOG {
            let f = std::fs::File::create(c1_dir.join(entry.filename)).unwrap();
            f.set_len(entry.size_bytes).unwrap();
        }
        // Seed legacy pyannote-3.0 placeholder files so fallback is attempted.
        for model in crate::models::available_pyannote_models(dir.path()) {
            let path = crate::models::pyannote_model_path(dir.path(), &model.filename);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            let f = std::fs::File::create(&path).unwrap();
            f.set_len(model.size_bytes).unwrap();
        }

        // Calling with non-empty audio: community-1 fails on `.npz` load,
        // falls back to pyannote-3.0, which then fails loading the fake ONNX
        // ("Failed to load segmentation model") — proving fallback fired!
        let err = diarize_best_available(dir.path(), &[0.1_f32; 1600], 16_000, None, None, None)
            .unwrap_err();
        assert!(
            err.to_string()
                .contains("Failed to load segmentation model"),
            "expected fallback to pyannote-3.0 loader error, got: {err}"
        );
    }

    #[test]
    fn diarizer_session_cache_try_clear_for_delete_rejects_when_busy_and_clears_when_idle() {
        struct DummyPool(usize);
        let loads = Arc::new(AtomicUsize::new(0));
        let loader: DiarizerPoolLoader<DummyPool> = {
            let loads = Arc::clone(&loads);
            Arc::new(move |_, _, workers| {
                let id = loads.fetch_add(1, AtomicOrdering::SeqCst) + 1;
                Ok(Arc::new(DummyPool(id * 10 + workers)))
            })
        };
        let cache = DiarizerSessionCache::new(loader);
        let seg = Path::new("/models/seg.onnx");
        let emb = Path::new("/models/emb.onnx");

        // Empty cache allows deletion cleanly.
        assert!(cache.try_clear_for_delete());

        // While a caller holds an `Arc` (`strong_count > 1`), deletion must be
        // rejected and the cached entry must remain intact.
        let held = cache.get(seg, emb, 2).expect("initial load");
        assert_eq!(loads.load(AtomicOrdering::SeqCst), 1);
        assert!(
            !cache.try_clear_for_delete(),
            "active diarizer pool holder must block cache clear for delete"
        );
        let reused = cache.get(seg, emb, 2).expect("cache hit while busy");
        assert!(Arc::ptr_eq(&held, &reused));
        assert_eq!(loads.load(AtomicOrdering::SeqCst), 1);

        // Once all callers drop their handles, clearing succeeds and drops the pool.
        drop(reused);
        drop(held);
        assert!(
            cache.try_clear_for_delete(),
            "idle cached pool must clear for delete"
        );
        let reloaded = cache.get(seg, emb, 2).expect("reload after delete clear");
        assert_eq!(loads.load(AtomicOrdering::SeqCst), 2);
        assert_eq!(reloaded.0, 22);
    }

    #[test]
    fn diarizer_session_cache_try_clear_for_delete_bumps_generation_on_empty_cache() {
        use std::sync::Barrier;

        struct DummyPool(usize);
        let loads = Arc::new(AtomicUsize::new(0));
        let entered = Arc::new(Barrier::new(2));
        let release = Arc::new(Barrier::new(2));
        let loader: DiarizerPoolLoader<DummyPool> = {
            let loads = Arc::clone(&loads);
            let entered = Arc::clone(&entered);
            let release = Arc::clone(&release);
            Arc::new(move |_, _, _| {
                let id = loads.fetch_add(1, AtomicOrdering::SeqCst) + 1;
                if id == 1 {
                    entered.wait();
                    release.wait();
                }
                Ok(Arc::new(DummyPool(id)))
            })
        };

        let cache = Arc::new(DiarizerSessionCache::new(loader));
        let seg = PathBuf::from("/models/seg.onnx");
        let emb = PathBuf::from("/models/emb.onnx");

        let c_bg = Arc::clone(&cache);
        let seg_bg = seg.clone();
        let emb_bg = emb.clone();
        let handle = std::thread::spawn(move || c_bg.get(&seg_bg, &emb_bg, 1).unwrap());

        // Wait until the cold load is executing outside the cache lock (`entry == None`).
        entered.wait();
        assert!(
            cache.try_clear_for_delete(),
            "try_clear_for_delete must succeed on empty cache and bump generation"
        );
        release.wait();

        let stale = handle.join().unwrap();
        assert_eq!(stale.0, 1);
        drop(stale);

        // Because `try_clear_for_delete` bumped `generation` even though `entry`
        // was `None`, the in-flight load must NOT have populated the cache.
        let fresh = cache.get(&seg, &emb, 1).unwrap();
        assert_eq!(
            fresh.0, 2,
            "subsequent get must reload instead of returning stale pre-delete pool"
        );
        assert_eq!(loads.load(AtomicOrdering::SeqCst), 2);
    }
}
