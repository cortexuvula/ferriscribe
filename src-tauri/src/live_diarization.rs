//! Phase P4 — Background Live Streaming Diarization Worker & Bounded Cache.
//!
//! Coordinates an optional background OS thread running
//! [`medical_stt_providers::streaming_diar::LiveDiarizationSession`] during
//! active medical recordings (`config.diarize && config.diarization_streaming`).
//!
//! # Privacy & Resource Guarantees (HIPAA)
//!
//! - **In-RAM only, zero disk writes**: raw PCM chunks arrive via a bounded
//!   `sync_channel(64)` tap from `medical_audio::capture::CaptureHandle`, are
//!   fed straight to `LiveDiarizationSession::push_samples`, and each chunk
//!   buffer is immediately zeroized after consumption.
//! - **Immediate zeroize on cancel / quit / drop**: `cancel()` signals the
//!   worker's cancellation token, joins the thread (within ≤50 ms even if a
//!   sender is still alive), and invokes `LiveDiarizationSession::cancel()` so
//!   all ring/scratch PCM buffers are overwritten with zeros immediately.
//! - **Bounded result cache**: finished [`PrecomputedDiarization`] outputs
//!   (PHI-free numeric speaker IDs + timestamps + engine name) are retained in
//!   memory up to [`MAX_CACHED_RESULTS`] entries with a [`CACHE_TTL`] expiry
//!   and consumed one-shot by transcription.
//! - **Zero PHI in logs**: tracing lines emit recording IDs, counts, engine
//!   identifiers, static fallback reason strings, and bounded error kinds only.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread;
use std::time::{Duration, Instant};

use medical_core::types::PrecomputedDiarization;
use medical_stt_providers::models as stt_models;
use medical_stt_providers::streaming_diar::{LiveDiarizationSession, StreamingDiarizationOutcome};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
use zeroize::Zeroize;

/// Maximum number of completed `PrecomputedDiarization` results kept in RAM.
pub const MAX_CACHED_RESULTS: usize = 4;

/// Maximum age of a cached `PrecomputedDiarization` result before eviction.
pub const CACHE_TTL: Duration = Duration::from_secs(10 * 60);

/// Bounded PCM audio-tap channel capacity (chunks of ~50 ms → ~3.2 s cushion).
const TAP_CHANNEL_CAPACITY: usize = 64;

/// Poll interval for checking cancellation while waiting on the tap channel.
const WORKER_RECV_POLL: Duration = Duration::from_millis(50);

struct ActiveWorker {
    cancel: CancellationToken,
    handle: thread::JoinHandle<Option<LiveDiarizationSession>>,
}

enum WorkerState {
    Idle,
    Running(ActiveWorker),
    Finishing {
        generation: u64,
        cancel: CancellationToken,
    },
}

struct ManagerState {
    worker: WorkerState,
    generation: u64,
}

struct CachedResult {
    recording_id: Uuid,
    precomputed: PrecomputedDiarization,
    inserted_at: Instant,
}

struct CacheState {
    entries: VecDeque<CachedResult>,
    shut_down: bool,
}

/// Drop guard that transitions `WorkerState::Finishing` back to `Idle` on every
/// exit path from `finish_and_store` (success, early return, error, or panic),
/// matched by `generation` so it never clobbers a newer worker.
struct FinishStateGuard<'a> {
    state: &'a Mutex<ManagerState>,
    generation: u64,
}

impl Drop for FinishStateGuard<'_> {
    fn drop(&mut self) {
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if matches!(
            guard.worker,
            WorkerState::Finishing { generation, .. } if generation == self.generation
        ) {
            guard.worker = WorkerState::Idle;
        }
    }
}

/// Manages the single live streaming diarization background worker and a
/// bounded, TTL-expiring cache of precomputed results keyed by recording UUID.
pub struct LiveDiarizationManager {
    state: Mutex<ManagerState>,
    cache: Mutex<CacheState>,
    ttl: Duration,
}

impl Default for LiveDiarizationManager {
    fn default() -> Self {
        Self::new()
    }
}

impl LiveDiarizationManager {
    /// Create a manager with the production TTL ([`CACHE_TTL`]).
    pub fn new() -> Self {
        Self::with_ttl(CACHE_TTL)
    }

    /// Create a manager with a custom cache TTL (used by unit tests).
    pub(crate) fn with_ttl(ttl: Duration) -> Self {
        Self {
            state: Mutex::new(ManagerState {
                worker: WorkerState::Idle,
                generation: 0,
            }),
            cache: Mutex::new(CacheState {
                entries: VecDeque::with_capacity(MAX_CACHED_RESULTS),
                shut_down: false,
            }),
            ttl,
        }
    }

    /// Start a background streaming diarization worker for a live recording.
    ///
    /// Returns `Some(SyncSender<Vec<f32>>)` to attach to
    /// `CaptureHandle::set_audio_tap`, or `None` cleanly if the manager has
    /// shut down, no diarization models are installed, or session initialization
    /// fails. Never fails or blocks recording startup.
    pub fn start(
        &self,
        sample_rate: u32,
        channels: u16,
        models_dir: PathBuf,
        max_speakers: Option<usize>,
    ) -> Option<mpsc::SyncSender<Vec<f32>>> {
        if self
            .cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .shut_down
        {
            return None;
        }

        // Defensive hygiene: cancel and join any lingering previous worker so
        // at most one streaming diarization thread ever exists.
        self.cancel();

        if !has_diarization_models(&models_dir) {
            tracing::debug!("Live diarization skipped: no diarization models installed");
            return None;
        }

        let session =
            match LiveDiarizationSession::new(sample_rate, channels, models_dir, max_speakers) {
                Ok(session) => session,
                Err(e) => {
                    tracing::debug!(
                        error_kind = crate::phi_safe_log::app_error_kind(&e),
                        sample_rate,
                        channels,
                        "Live diarization session init failed; falling back to offline"
                    );
                    return None;
                }
            };

        let engine = session.engine();
        let (tx, rx) = mpsc::sync_channel::<Vec<f32>>(TAP_CHANNEL_CAPACITY);
        let cancel = CancellationToken::new();
        let worker_cancel = cancel.clone();

        let spawn_res = thread::Builder::new()
            .name("live-diarization".to_string())
            .spawn(move || run_worker_loop(session, rx, worker_cancel));

        match spawn_res {
            Ok(handle) => {
                // Re-check shutdown after spawn so a concurrent quit cancels
                // the freshly spawned worker immediately.
                if self
                    .cache
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .shut_down
                {
                    cancel.cancel();
                    if let Ok(Some(mut s)) = handle.join() {
                        s.cancel();
                    }
                    return None;
                }
                let mut state = self
                    .state
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                state.generation = state.generation.wrapping_add(1);
                state.worker = WorkerState::Running(ActiveWorker { cancel, handle });
                tracing::debug!(
                    engine,
                    sample_rate,
                    channels,
                    "Live streaming diarization worker started"
                );
                Some(tx)
            }
            Err(e) => {
                tracing::debug!(
                    io_kind = crate::phi_safe_log::io_error_kind(&e),
                    "Failed to spawn live diarization worker thread; falling back to offline"
                );
                None
            }
        }
    }

    /// Join the active worker after capture stops (tap sender dropped), run
    /// final clustering, and cache the resulting [`PrecomputedDiarization`]
    /// under `recording_id`.
    ///
    /// Keeps the worker's [`CancellationToken`] registered under
    /// [`WorkerState::Finishing`] so a concurrent `cancel()` or `shutdown()`
    /// aborts in-flight finalization and prevents post-shutdown cache insertion.
    /// When `dropped_chunks > 0`, cancels the worker *before* joining so queued
    /// PCM chunks are immediately drained and zeroized without running ONNX.
    ///
    /// Intended to be called from `tokio::task::spawn_blocking`.
    pub fn finish_and_store(&self, recording_id: Uuid, dropped_chunks: usize) {
        let (worker, generation) = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let prev = std::mem::replace(&mut state.worker, WorkerState::Idle);
            match prev {
                WorkerState::Running(worker) => {
                    state.generation = state.generation.wrapping_add(1);
                    let generation = state.generation;
                    state.worker = WorkerState::Finishing {
                        generation,
                        cancel: worker.cancel.clone(),
                    };
                    (worker, generation)
                }
                other => {
                    state.worker = other;
                    return;
                }
            }
        };

        let _finish_guard = FinishStateGuard {
            state: &self.state,
            generation,
        };

        // Fast-path discard: if capture dropped audio-tap chunks, cancel the
        // worker BEFORE joining so up to 64 queued PCM chunks are immediately
        // drained and zeroized without burning ONNX inference.
        if dropped_chunks > 0 {
            worker.cancel.cancel();
            if let Ok(Some(mut session)) = worker.handle.join() {
                session.cancel();
            }
            tracing::debug!(
                %recording_id,
                dropped_chunks,
                "Live diarization cancelled before join due to dropped chunks; falling back to offline"
            );
            return;
        }

        let session = match worker.handle.join() {
            Ok(Some(session)) => session,
            Ok(None) => return,
            Err(_) => {
                tracing::warn!(
                    %recording_id,
                    "Live diarization worker thread panicked; falling back to offline"
                );
                return;
            }
        };

        if worker.cancel.is_cancelled() {
            let mut session = session;
            session.cancel();
            return;
        }

        match session.finish(Some(&worker.cancel)) {
            Ok(StreamingDiarizationOutcome::Ready(out)) => {
                if worker.cancel.is_cancelled() {
                    return;
                }
                let engine = out.engine;
                let turns_count = out.turns.len();
                let precomputed = out.to_precomputed();
                if self.insert_cached(recording_id, precomputed) {
                    tracing::debug!(
                        %recording_id,
                        engine,
                        turns = turns_count,
                        "Live diarization precomputed result cached"
                    );
                }
            }
            Ok(StreamingDiarizationOutcome::FallbackNeeded(reason)) => {
                tracing::debug!(
                    %recording_id,
                    reason,
                    "Live diarization requested offline fallback; discarding streaming state"
                );
            }
            Err(e) => {
                tracing::debug!(
                    %recording_id,
                    error_kind = crate::phi_safe_log::app_error_kind(&e),
                    "Live diarization finish failed; falling back to offline"
                );
            }
        }
    }

    /// Cancel any active or finishing worker, wait for a running worker to
    /// exit, and zeroize its in-RAM PCM buffers immediately.
    pub fn cancel(&self) {
        let taken = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            match std::mem::replace(&mut state.worker, WorkerState::Idle) {
                WorkerState::Idle => None,
                WorkerState::Running(worker) => Some(worker),
                WorkerState::Finishing { generation, cancel } => {
                    cancel.cancel();
                    // Keep `Finishing` registered until `FinishStateGuard`
                    // drops so repeated `cancel()` calls remain idempotent.
                    state.worker = WorkerState::Finishing { generation, cancel };
                    None
                }
            }
        };

        if let Some(worker) = taken {
            worker.cancel.cancel();
            if let Ok(Some(mut session)) = worker.handle.join() {
                session.cancel();
            }
            tracing::debug!("Live diarization worker cancelled and buffers zeroized");
        }
    }

    /// Mark the manager shut down, clear all cached results (preventing any
    /// subsequent post-shutdown cache insertion), and cancel any running or
    /// finishing worker (used on app quit / drop).
    pub fn shutdown(&self) {
        {
            let mut cache = self
                .cache
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            cache.shut_down = true;
            cache.entries.clear();
        }
        self.cancel();
    }

    /// Clear the `shut_down` latch so live streaming diarization can start and
    /// cache results again after a refused quit/close or aborted external
    /// update install (`ClosingLease::resume`). Idempotent when not shut down.
    pub fn resume(&self) {
        let mut cache = self
            .cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if cache.shut_down {
            cache.shut_down = false;
            tracing::info!("Live diarization manager resumed after aborted shutdown");
        }
    }

    /// Consume and remove a cached [`PrecomputedDiarization`] for
    /// `recording_id`, pruning any expired entries first.
    pub fn take_precomputed(&self, recording_id: &Uuid) -> Option<PrecomputedDiarization> {
        let now = Instant::now();
        let mut cache = self
            .cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        prune_expired(&mut cache.entries, now, self.ttl);
        let pos = cache
            .entries
            .iter()
            .position(|e| &e.recording_id == recording_id)?;
        cache.entries.remove(pos).map(|e| e.precomputed)
    }

    /// Insert a precomputed result into the bounded cache, evicting expired
    /// entries and (if still at capacity) the oldest entry. Returns `false`
    /// without inserting if [`Self::shutdown`] has already been called.
    pub(crate) fn insert_cached(
        &self,
        recording_id: Uuid,
        precomputed: PrecomputedDiarization,
    ) -> bool {
        let now = Instant::now();
        let mut cache = self
            .cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if cache.shut_down {
            return false;
        }
        prune_expired(&mut cache.entries, now, self.ttl);
        if let Some(pos) = cache
            .entries
            .iter()
            .position(|e| e.recording_id == recording_id)
        {
            cache.entries.remove(pos);
        }
        while cache.entries.len() >= MAX_CACHED_RESULTS {
            cache.entries.pop_front();
        }
        cache.entries.push_back(CachedResult {
            recording_id,
            precomputed,
            inserted_at: now,
        });
        true
    }

    #[cfg(test)]
    fn cache_len(&self) -> usize {
        self.cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .entries
            .len()
    }

    #[cfg(test)]
    fn has_active_worker(&self) -> bool {
        !matches!(
            self.state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .worker,
            WorkerState::Idle
        )
    }
}

impl Drop for LiveDiarizationManager {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn prune_expired(cache: &mut VecDeque<CachedResult>, now: Instant, ttl: Duration) {
    cache.retain(|entry| now.saturating_duration_since(entry.inserted_at) <= ttl);
}

fn drain_and_zeroize_rx(rx: &mpsc::Receiver<Vec<f32>>) -> usize {
    let mut drained = 0usize;
    while let Ok(mut chunk) = rx.try_recv() {
        chunk.zeroize();
        drained += 1;
    }
    drained
}

fn run_worker_loop(
    mut session: LiveDiarizationSession,
    rx: mpsc::Receiver<Vec<f32>>,
    cancel: CancellationToken,
) -> Option<LiveDiarizationSession> {
    loop {
        if cancel.is_cancelled() {
            let _ = drain_and_zeroize_rx(&rx);
            session.cancel();
            return None;
        }
        match rx.recv_timeout(WORKER_RECV_POLL) {
            Ok(mut chunk) => {
                if cancel.is_cancelled() {
                    chunk.zeroize();
                    let _ = drain_and_zeroize_rx(&rx);
                    session.cancel();
                    return None;
                }
                let push_res = session.push_samples(&chunk);
                chunk.zeroize();
                if let Err(e) = push_res {
                    tracing::debug!(
                        error_kind = crate::phi_safe_log::app_error_kind(&e),
                        "Live diarization push failed; aborting worker"
                    );
                    let _ = drain_and_zeroize_rx(&rx);
                    session.cancel();
                    return None;
                }
            }
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => {
                if cancel.is_cancelled() {
                    let _ = drain_and_zeroize_rx(&rx);
                    session.cancel();
                    return None;
                }
                return Some(session);
            }
        }
    }
}

/// True iff either the full `pyannote/community-1` pack or the legacy
/// `pyannote-3.0` (`segmentation-3.0 + CAM++`) pack is installed under
/// `models_dir` (accepting either `app_data_dir` or `{app_data_dir}/models`).
fn has_diarization_models(models_dir: &Path) -> bool {
    let check_root = |root: &Path| -> bool {
        if stt_models::is_community1_downloaded(root) {
            return true;
        }
        let legacy = stt_models::available_pyannote_models(root);
        !legacy.is_empty() && legacy.iter().all(|m| m.downloaded)
    };

    if check_root(models_dir) {
        return true;
    }
    if models_dir.file_name().is_some_and(|n| n == "models")
        && let Some(parent) = models_dir.parent()
    {
        return check_root(parent);
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use medical_core::types::PrecomputedSpeakerTurn;

    fn sample_precomputed(engine: &str, speaker_id: usize) -> PrecomputedDiarization {
        PrecomputedDiarization {
            turns: vec![PrecomputedSpeakerTurn {
                speaker_id,
                start: 0.0,
                end: 2.5,
            }],
            exclusive_turns: None,
            engine: engine.to_string(),
        }
    }

    #[test]
    fn take_precomputed_is_one_shot() {
        let mgr = LiveDiarizationManager::new();
        let id = Uuid::new_v4();
        let pre = sample_precomputed("community-1", 0);
        mgr.insert_cached(id, pre.clone());

        assert_eq!(mgr.take_precomputed(&id), Some(pre));
        assert_eq!(mgr.take_precomputed(&id), None);
        assert_eq!(mgr.cache_len(), 0);
    }

    #[test]
    fn bounded_cache_evicts_oldest_above_cap() {
        let mgr = LiveDiarizationManager::new();
        let ids: Vec<Uuid> = (0..6).map(|_| Uuid::new_v4()).collect();

        for (idx, &id) in ids.iter().enumerate() {
            mgr.insert_cached(id, sample_precomputed("community-1", idx));
        }

        assert_eq!(mgr.cache_len(), MAX_CACHED_RESULTS);
        // Oldest two (ids[0], ids[1]) must have been evicted.
        assert!(mgr.take_precomputed(&ids[0]).is_none());
        assert!(mgr.take_precomputed(&ids[1]).is_none());
        // Most recent four survive.
        for (offset, &id) in ids[2..].iter().enumerate() {
            let taken = mgr
                .take_precomputed(&id)
                .expect("recent entry should still be cached");
            assert_eq!(taken.turns[0].speaker_id, offset + 2);
        }
        assert_eq!(mgr.cache_len(), 0);
    }

    #[test]
    fn duplicate_insert_replaces_without_growing_cache() {
        let mgr = LiveDiarizationManager::new();
        let id = Uuid::new_v4();
        mgr.insert_cached(id, sample_precomputed("pyannote-3.0", 0));
        mgr.insert_cached(id, sample_precomputed("community-1", 1));

        assert_eq!(mgr.cache_len(), 1);
        let taken = mgr.take_precomputed(&id).unwrap();
        assert_eq!(taken.engine, "community-1");
        assert_eq!(taken.turns[0].speaker_id, 1);
    }

    #[test]
    fn ttl_expiry_drops_stale_entries() {
        let mgr = LiveDiarizationManager::with_ttl(Duration::from_millis(25));
        let id = Uuid::new_v4();
        mgr.insert_cached(id, sample_precomputed("community-1", 0));

        thread::sleep(Duration::from_millis(45));
        assert!(
            mgr.take_precomputed(&id).is_none(),
            "expired entry must not be returned"
        );
        assert_eq!(mgr.cache_len(), 0);
    }

    #[test]
    fn start_returns_none_when_no_models_installed() {
        let tmp = tempfile::tempdir().unwrap();
        let mgr = LiveDiarizationManager::new();
        let tx = mgr.start(16_000, 1, tmp.path().to_path_buf(), None);
        assert!(tx.is_none());
        assert!(!mgr.has_active_worker());
    }

    #[test]
    fn cancel_and_shutdown_stop_worker_even_while_sender_is_held() {
        let tmp = tempfile::tempdir().unwrap();
        // Seed exact-size placeholder files for the legacy pyannote catalog so
        // `has_diarization_models` returns true; ONNX is loaded lazily at 10 s
        // so short chunks never invoke ORT.
        for model in stt_models::available_pyannote_models(tmp.path()) {
            let path = stt_models::pyannote_model_path(tmp.path(), &model.filename);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            let f = std::fs::File::create(&path).unwrap();
            f.set_len(model.size_bytes).unwrap();
        }

        let mgr = LiveDiarizationManager::new();
        let tx = mgr
            .start(16_000, 1, tmp.path().to_path_buf(), Some(2))
            .expect("worker should start when models are present");
        assert!(mgr.has_active_worker());

        // Push a tiny chunk (<10 s, never triggers ONNX) and keep `tx` alive.
        tx.send(vec![0.1_f32; 320]).unwrap();

        // Cancel must terminate promptly and cleanly even with `tx` still held.
        mgr.cancel();
        assert!(!mgr.has_active_worker());
        // Downstream receiver was dropped, so further sends fail immediately.
        assert!(tx.try_send(vec![0.0_f32; 16]).is_err());

        // Shutdown also clears cached results.
        let id = Uuid::new_v4();
        mgr.insert_cached(id, sample_precomputed("pyannote-3.0", 0));
        mgr.shutdown();
        assert_eq!(mgr.cache_len(), 0);
    }

    #[test]
    fn finish_with_dropped_chunks_discards_without_caching() {
        let tmp = tempfile::tempdir().unwrap();
        for model in stt_models::available_pyannote_models(tmp.path()) {
            let path = stt_models::pyannote_model_path(tmp.path(), &model.filename);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            let f = std::fs::File::create(&path).unwrap();
            f.set_len(model.size_bytes).unwrap();
        }

        let mgr = LiveDiarizationManager::new();
        let tx = mgr
            .start(16_000, 1, tmp.path().to_path_buf(), None)
            .expect("worker should start");
        tx.send(vec![0.05_f32; 320]).unwrap();
        drop(tx); // simulate capture stop

        let id = Uuid::new_v4();
        mgr.finish_and_store(id, 1);
        assert!(
            mgr.take_precomputed(&id).is_none(),
            "dropped chunks must trigger FallbackNeeded and not cache"
        );
    }

    #[test]
    fn drain_and_zeroize_rx_empties_queued_pcm_chunks() {
        let (tx, rx) = mpsc::sync_channel::<Vec<f32>>(8);
        for i in 1..=5 {
            tx.send(vec![i as f32 * 0.1; 128]).unwrap();
        }
        assert_eq!(drain_and_zeroize_rx(&rx), 5);
        assert!(rx.try_recv().is_err(), "channel must be completely drained");
        drop(tx);
    }

    #[test]
    fn shutdown_cancels_in_flight_finishing_token_and_blocks_post_shutdown_cache_inserts() {
        let mgr = LiveDiarizationManager::new();
        let token = CancellationToken::new();
        {
            let mut state = mgr.state.lock().unwrap();
            state.generation = 1;
            state.worker = WorkerState::Finishing {
                generation: 1,
                cancel: token.clone(),
            };
        }
        assert!(mgr.has_active_worker());
        assert!(!token.is_cancelled());

        // Calling `cancel()` during `Finishing` must fire the in-flight token.
        mgr.cancel();
        assert!(
            token.is_cancelled(),
            "cancel() must cancel in-flight Finishing token"
        );

        // Calling `shutdown()` must clear cache and block any subsequent `insert_cached`.
        let id = Uuid::new_v4();
        assert!(mgr.insert_cached(id, sample_precomputed("community-1", 0)));
        assert_eq!(mgr.cache_len(), 1);

        mgr.shutdown();
        assert_eq!(mgr.cache_len(), 0);
        assert!(
            !mgr.insert_cached(Uuid::new_v4(), sample_precomputed("community-1", 1)),
            "insert_cached must reject entries after shutdown()"
        );
        assert_eq!(mgr.cache_len(), 0);
    }

    #[test]
    fn finish_with_dropped_chunks_cancels_worker_before_join_even_while_sender_is_held() {
        let tmp = tempfile::tempdir().unwrap();
        for model in stt_models::available_pyannote_models(tmp.path()) {
            let path = stt_models::pyannote_model_path(tmp.path(), &model.filename);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            let f = std::fs::File::create(&path).unwrap();
            f.set_len(model.size_bytes).unwrap();
        }

        let mgr = LiveDiarizationManager::new();
        let tx = mgr
            .start(16_000, 1, tmp.path().to_path_buf(), None)
            .expect("worker should start");
        tx.send(vec![0.05_f32; 320]).unwrap();
        // Deliberately keep `tx` alive! If `finish_and_store` joined BEFORE
        // cancelling `worker.cancel`, it would deadlock waiting on `tx` to drop
        // (and drain queued chunks through ONNX). Cancelling before join returns
        // promptly and drops the receiver.
        let id = Uuid::new_v4();
        mgr.finish_and_store(id, 3);
        assert!(!mgr.has_active_worker());
        assert!(mgr.take_precomputed(&id).is_none());
        assert!(
            tx.try_send(vec![0.0_f32; 16]).is_err(),
            "worker must have exited and dropped rx after pre-join cancel"
        );
    }

    #[test]
    fn resume_clears_shutdown_latch_and_restores_start_and_caching() {
        let tmp = tempfile::tempdir().unwrap();
        for model in stt_models::available_pyannote_models(tmp.path()) {
            let path = stt_models::pyannote_model_path(tmp.path(), &model.filename);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            let f = std::fs::File::create(&path).unwrap();
            f.set_len(model.size_bytes).unwrap();
        }

        let mgr = LiveDiarizationManager::new();
        mgr.shutdown();

        // While shut down, both `start()` and `insert_cached()` refuse.
        assert!(
            mgr.start(16_000, 1, tmp.path().to_path_buf(), None)
                .is_none(),
            "start() must return None while shut down"
        );
        assert!(
            !mgr.insert_cached(Uuid::new_v4(), sample_precomputed("community-1", 0)),
            "insert_cached() must reject entries while shut down"
        );

        // Resuming clears the shutdown latch so both caching and new workers work again.
        mgr.resume();
        mgr.resume(); // idempotent

        let id = Uuid::new_v4();
        let pre = sample_precomputed("community-1", 2);
        assert!(
            mgr.insert_cached(id, pre.clone()),
            "insert_cached() must succeed after resume()"
        );
        assert_eq!(mgr.take_precomputed(&id), Some(pre));

        let tx = mgr
            .start(16_000, 1, tmp.path().to_path_buf(), Some(2))
            .expect("start() must spawn worker again after resume()");
        assert!(mgr.has_active_worker());
        drop(tx);
        mgr.cancel();
        assert!(!mgr.has_active_worker());
    }
}
