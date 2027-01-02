use std::sync::Arc;
use std::time::{Duration, Instant};

use serde::Serialize;
use tauri::Emitter;
use tracing::{info, instrument, warn};
use uuid::Uuid;

use medical_audio::capture::{CaptureConfig, CaptureHealth, CaptureHealthSnapshot};
use medical_audio::device::{AudioDevice, get_input_device, list_input_devices};
use medical_core::error::{AppError, AppResult};
use medical_core::types::recording::{ProcessingStatus, Recording};
use medical_db::audio_artifacts::{
    AudioArtifactsRepo, AudioObligation, AudioPlacement, EvidenceCategory, VerifiedAeadEvidence,
};
use medical_db::ownership::{ArtifactAccess, try_acquire_artifact_guard};
use medical_db::recordings::RecordingsRepo;

use super::resolve_recordings_dir;
use crate::state::{AppState, CurrentRecording, SendCaptureHandle};

/// Health snapshot forwarded verbatim to the frontend (`audio-health`
/// event, ~1 Hz). Mirrors `CaptureHealthSnapshot`; numbers only — no
/// audio content, so it is PHI-safe to emit and log.
#[derive(Debug, Clone, Serialize)]
pub struct AudioHealthEvent {
    pub paused: bool,
    pub elapsed_secs: f64,
    pub duration_secs: f64,
    pub signal_secs: Option<f64>,
    pub peak: f32,
    pub rms: f32,
    pub total_samples: u64,
    pub has_signal: bool,
    pub secs_since_last_data: Option<f64>,
    pub secs_since_last_sound: Option<f64>,
    pub stream_error: Option<String>,
    pub write_error: Option<String>,
    pub overrun_samples: usize,
}

impl From<CaptureHealthSnapshot> for AudioHealthEvent {
    fn from(s: CaptureHealthSnapshot) -> Self {
        Self {
            paused: s.paused,
            elapsed_secs: s.elapsed_secs,
            duration_secs: s.duration_secs,
            signal_secs: s.signal_secs,
            peak: s.peak,
            rms: s.rms,
            total_samples: s.total_samples,
            has_signal: s.has_signal,
            secs_since_last_data: s.secs_since_last_data,
            secs_since_last_sound: s.secs_since_last_sound,
            stream_error: s.stream_error,
            write_error: s.write_error,
            overrun_samples: s.overrun_samples,
        }
    }
}

// ──────────────────────────────────────────────────────────────────────────────
// 1. list_audio_devices
// ──────────────────────────────────────────────────────────────────────────────

/// Capture WAV filename for `now` and `recording_id`:
/// `Recording_%Y-%m-%d_%H-%M-%S_mmm_<8-hex-uuid>`.
///
/// Both the millisecond suffix and the 8-char UUID v4 suffix eliminate filename
/// collisions — including across same-second restarts, autumn DST fall-back,
/// and system clock step-backs — which is required by `O_CREAT | O_EXCL`.
fn capture_wav_filename(now: chrono::DateTime<chrono::Local>, recording_id: Uuid) -> String {
    let short_id = &recording_id.simple().to_string()[..8];
    format!(
        "{}_{short_id}",
        now.format("Recording_%Y-%m-%d_%H-%M-%S_%3f")
    )
}

/// RAII safety guard that ensures `AppState::recording_active` is released on
/// every exit path (normal return, error, panic, or future cancellation).
///
/// Prefer [`release`](Self::release) so the flag clears deterministically
/// before the command returns; [`Drop`] serves as a last-resort safety net for
/// task cancellation or unwinds.
struct RecordingSlotGuard {
    recording_active: Arc<tokio::sync::Mutex<bool>>,
    released: bool,
}

impl RecordingSlotGuard {
    fn new(recording_active: Arc<tokio::sync::Mutex<bool>>) -> Self {
        Self {
            recording_active,
            released: false,
        }
    }

    fn disarm(&mut self) {
        self.released = true;
    }

    async fn release(mut self) {
        *self.recording_active.lock().await = false;
        self.released = true;
    }
}

impl Drop for RecordingSlotGuard {
    fn drop(&mut self) {
        if self.released {
            return;
        }
        if let Ok(mut active) = self.recording_active.try_lock() {
            *active = false;
            self.released = true;
        } else {
            let flag = Arc::clone(&self.recording_active);
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn(async move {
                    *flag.lock().await = false;
                });
            }
        }
    }
}

/// List available audio input devices.
///
/// Returns device metadata (name, channels, sample rate) for the audio
/// device picker in the settings UI.
#[tauri::command]
pub async fn list_audio_devices() -> AppResult<Vec<AudioDevice>> {
    // cpal enumeration can block on busy/virtual hardware (the same reason
    // the audio device tests are env-gated) — never run it on the main
    // thread or an async worker.
    tokio::task::spawn_blocking(list_input_devices)
        .await
        .map_err(super::join_err)?
        .map_err(|e| AppError::audio_with_source(e.to_string(), e))
}

// ──────────────────────────────────────────────────────────────────────────────
// 2. start_recording
// ──────────────────────────────────────────────────────────────────────────────

/// Active microphone-probe ownership tokens keyed by `state.recording_active`'s
/// `Arc` pointer address (keeping independent test `AppState` instances isolated
/// while production has a single `AppState`).
///
/// Tracks whether `recording_active` is currently held by `run_microphone_probe`
/// rather than a medical recording or Translate capture, so
/// `take_capture_handle_for_stop` never times out and resets `recording_active`
/// under a live probe, and an unblocked probe can never clear `recording_active`
/// unless it still owns its unique token.
static ACTIVE_PROBES: std::sync::LazyLock<std::sync::Mutex<std::collections::HashMap<usize, u64>>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashMap::new()));
static NEXT_PROBE_TOKEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

fn probe_state_key(recording_active: &Arc<tokio::sync::Mutex<bool>>) -> usize {
    Arc::as_ptr(recording_active) as usize
}

fn is_probe_active(state: &AppState) -> bool {
    let key = probe_state_key(&state.recording_active);
    ACTIVE_PROBES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .contains_key(&key)
}

/// Ownership-checked RAII guard for `run_microphone_probe`.
///
/// Releases `recording_active` ONLY while `ACTIVE_PROBES[key] == Some(token)`,
/// so future cancellation/drop never leaks `recording_active` AND a late probe
/// can never clear `recording_active` out from under a live recording.
struct ProbeSlotGuard {
    recording_active: Arc<tokio::sync::Mutex<bool>>,
    key: usize,
    token: u64,
    released: bool,
}

impl ProbeSlotGuard {
    async fn release(mut self) {
        self.released = true;
        let mut active = self.recording_active.lock().await;
        let owned = {
            let mut map = ACTIVE_PROBES.lock().unwrap_or_else(|e| e.into_inner());
            if map.get(&self.key) == Some(&self.token) {
                map.remove(&self.key);
                true
            } else {
                false
            }
        };
        if owned {
            *active = false;
        }
    }
}

impl Drop for ProbeSlotGuard {
    fn drop(&mut self) {
        if self.released {
            return;
        }
        self.released = true;
        let flag = Arc::clone(&self.recording_active);
        let key = self.key;
        let token = self.token;
        if let Ok(mut active) = flag.try_lock() {
            let owned = {
                let mut map = ACTIVE_PROBES.lock().unwrap_or_else(|e| e.into_inner());
                if map.get(&key) == Some(&token) {
                    map.remove(&key);
                    true
                } else {
                    false
                }
            };
            if owned {
                *active = false;
            }
        } else if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                let mut active = flag.lock().await;
                let owned = {
                    let mut map = ACTIVE_PROBES.lock().unwrap_or_else(|e| e.into_inner());
                    if map.get(&key) == Some(&token) {
                        map.remove(&key);
                        true
                    } else {
                        false
                    }
                };
                if owned {
                    *active = false;
                }
            });
        } else {
            let mut map = ACTIVE_PROBES.lock().unwrap_or_else(|e| e.into_inner());
            if map.get(&key) == Some(&token) {
                map.remove(&key);
            }
        }
    }
}

/// Ownership-aware RAII drop guard armed after `register_starting_recording`
/// until `publish_or_abort_started_capture` takes over. If `start_recording` is
/// cancelled/dropped while awaiting device init, cleans up our own
/// `current_recording`, live diarization worker, partial WAV, and
/// `recording_active` without touching any newer take that superseded us.
struct RegisteredStartGuard {
    recording_active: Arc<tokio::sync::Mutex<bool>>,
    capture_handle: Arc<std::sync::Mutex<SendCaptureHandle>>,
    current_recording: Arc<std::sync::Mutex<Option<CurrentRecording>>>,
    live_diarization: Arc<crate::live_diarization::LiveDiarizationManager>,
    db: Arc<medical_db::Database>,
    data_dir: std::path::PathBuf,
    recording_id: String,
    wav_path: std::path::PathBuf,
    armed: bool,
}

impl RegisteredStartGuard {
    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for RegisteredStartGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        self.armed = false;
        let recording_active = Arc::clone(&self.recording_active);
        let capture_handle = Arc::clone(&self.capture_handle);
        let current_recording = Arc::clone(&self.current_recording);
        let live_diarization = Arc::clone(&self.live_diarization);
        let db = Arc::clone(&self.db);
        let data_dir = self.data_dir.clone();
        let recording_id = self.recording_id.clone();
        let wav_path = self.wav_path.clone();
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                let owned_by_us = {
                    let active = recording_active.lock().await;
                    let has_handle = capture_handle
                        .lock()
                        .map(|h| h.0.is_some())
                        .unwrap_or(false);
                    let owned = if !has_handle {
                        match current_recording.lock() {
                            Ok(mut rec_lock) => {
                                if rec_lock.as_ref().is_some_and(|r| r.id == recording_id) {
                                    *rec_lock = None;
                                    *active
                                } else {
                                    false
                                }
                            }
                            Err(_) => false,
                        }
                    } else {
                        false
                    };
                    drop(active);
                    owned
                };
                if owned_by_us {
                    let _ = tokio::task::spawn_blocking(move || live_diarization.cancel()).await;
                }
                let rec_id = recording_id.clone();
                let _ = tokio::task::spawn_blocking(move || {
                    shred_or_enqueue_discarded_wav(&db, &data_dir, &rec_id, &wav_path);
                })
                .await;
                if owned_by_us {
                    *recording_active.lock().await = false;
                }
            });
        }
    }
}

/// Atomically re-check `exit_committed()` while holding `recording_active`
/// and claim the capture slot, running `on_claimed` inside the same lock
/// critical section.
async fn claim_recording_slot_with<R>(
    state: &AppState,
    already_active_msg: &str,
    on_claimed: impl FnOnce() -> R,
) -> AppResult<R> {
    let mut active = state.recording_active.lock().await;
    if crate::commands::restart::exit_committed() {
        warn!("Refusing to start recording: app exit is in progress");
        return Err(AppError::audio(
            "The app is restarting or quitting — try again in a moment".to_string(),
        ));
    }
    if *active {
        warn!("Attempted to start recording while another is in progress");
        return Err(AppError::audio(already_active_msg.to_string()));
    }
    *active = true;
    Ok(on_claimed())
}

/// Atomically re-check `exit_committed()` while holding `recording_active`
/// and claim the capture slot. Serializing the exit-gate check under the
/// same mutex that coordinated quit/restart checks prevents a TOCTOU race
/// where a take starts after `try_mark_quitting()` sets `QUITTING`.
pub(crate) async fn claim_recording_slot(
    state: &AppState,
    already_active_msg: &str,
) -> AppResult<()> {
    claim_recording_slot_with(state, already_active_msg, || {}).await
}

/// Atomically claim the shared capture slot for a microphone probe (respecting
/// `exit_committed()`) and register a unique ownership token in `ACTIVE_PROBES`.
async fn claim_probe_slot(state: &AppState) -> AppResult<ProbeSlotGuard> {
    let key = probe_state_key(&state.recording_active);
    let token = claim_recording_slot_with(
        state,
        "Stop the recording before testing the microphone",
        || {
            let token = NEXT_PROBE_TOKEN.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            ACTIVE_PROBES
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(key, token);
            token
        },
    )
    .await?;
    Ok(ProbeSlotGuard {
        recording_active: Arc::clone(&state.recording_active),
        key,
        token,
        released: false,
    })
}

/// Start an audio recording session.
///
/// Opens the configured audio device, creates a WAV file in the recordings
/// directory, and begins capturing. Returns the new recording's UUID.
/// Fails if a recording is already in progress.
#[tauri::command]
#[instrument(skip(app, state), name = "audio::start_recording")]
pub async fn start_recording(
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
) -> AppResult<String> {
    info!("Starting audio recording");

    // Exit TOCTOU guard (Codie review, 2026-09-09; widened 2026-09-23 to
    // cover the coordinated-quit path): fail fast before locking, then
    // re-check inside `claim_recording_slot` while holding
    // `recording_active` so a concurrent quit/restart cannot race between
    // the check and `*active = true`.
    if crate::commands::restart::exit_committed() {
        warn!("Refusing to start recording: app exit is in progress");
        return Err(AppError::audio(
            "The app is restarting or quitting — try again in a moment".to_string(),
        ));
    }

    // Atomically re-check the exit gate and claim the recording slot under
    // `recording_active` so coordinated shutdown and capture start serialize.
    claim_recording_slot(&state, "A recording is already in progress").await?;

    // Guard releases `recording_active` on every pre-init failure or task
    // cancellation until ownership transfers to `current_recording` +
    // `publish_or_abort_started_capture`.
    let mut slot_guard = RecordingSlotGuard::new(Arc::clone(&state.recording_active));

    // Resolve recordings directory from settings off the async worker
    // (loads settings from SQLite + runs filesystem canonicalization/mkdir).
    let recordings_dir = {
        let db = Arc::clone(&state.db);
        let data_dir = state.data_dir.clone();
        match tokio::task::spawn_blocking(move || resolve_recordings_dir(&db, &data_dir))
            .await
            .map_err(crate::commands::join_err)
            .and_then(|r| r)
        {
            Ok(dir) => dir,
            Err(e) => {
                release_pre_init_slot_if_unclaimed(&state, slot_guard).await;
                return Err(e);
            }
        }
    };

    // Generate UUID and non-colliding human-readable filename.
    let recording_id = Uuid::new_v4();
    let recording_id_str = recording_id.to_string();
    let now = chrono::Local::now();
    let friendly_name = capture_wav_filename(now, recording_id);
    let wav_path = recordings_dir.join(format!("{}.wav", friendly_name));

    // Read the configured input device, sample rate, and live-diarization flags
    // from settings.
    let (input_device_name, sample_rate, live_diar_enabled, live_diar_max_speakers) =
        match crate::commands::load_app_config(&state.db, "audio").await {
            Ok(config) => (
                config.input_device.filter(|s| !s.is_empty()),
                config.sample_rate,
                config.diarize && config.diarization_streaming,
                config.max_speakers.map(|m| m as usize),
            ),
            Err(e) => {
                release_pre_init_slot_if_unclaimed(&state, slot_guard).await;
                return Err(e);
            }
        };

    // Register `current_recording` BEFORE spawning device init so this start
    // holds a unique ownership token (`recording_id_str`). Refuses to clobber
    // an already-occupied slot (e.g., if dir/config resolution stalled >15 s,
    // `take_capture_handle_for_stop` cleared the flag, and a newer capture
    // claimed the slot). Disarms `slot_guard` on all outcomes because from here
    // on slot release is gated strictly on owning `recording_id_str`.
    register_starting_recording(
        &state,
        recording_id_str.clone(),
        wav_path.clone(),
        &mut slot_guard,
    )
    .await?;

    let mut registered_guard = RegisteredStartGuard {
        recording_active: Arc::clone(&state.recording_active),
        capture_handle: Arc::clone(&state.capture_handle),
        current_recording: Arc::clone(&state.current_recording),
        live_diarization: Arc::clone(&state.live_diarization),
        db: Arc::clone(&state.db),
        data_dir: state.data_dir.clone(),
        recording_id: recording_id_str.clone(),
        wav_path: wav_path.clone(),
        armed: true,
    };

    let live_diar_mgr = Arc::clone(&state.live_diarization);
    let live_diar_data_dir = state.data_dir.clone();
    let current_recording_for_tap = Arc::clone(&state.current_recording);
    let recording_id_for_tap = recording_id_str.clone();

    // Capture values for logging before they move into closures.
    // Never log full directory paths (custom recordings dirs may carry PHI).
    let device_name_for_log = input_device_name
        .clone()
        .unwrap_or_else(|| "default".to_string());
    let wav_file_name_for_log = format!("{friendly_name}.wav");

    // Start capture on a dedicated std::thread so the !Send CaptureHandle
    // never crosses a thread boundary via tokio::spawn_blocking.  We wrap it
    // in SendCaptureHandle (which has an unsafe Send impl) and send it
    // back through a oneshot channel. The capture's health accumulator
    // comes back too (Arc, genuinely Send) so the event-emitter task and
    // the eventual stop can both read the watchdog.
    let wav_path_clone = wav_path.clone();
    let (tx, rx) = std::sync::mpsc::channel::<
        Result<
            (
                SendCaptureHandle,
                std::sync::mpsc::Receiver<Vec<f32>>,
                Arc<CaptureHealth>,
            ),
            AppError,
        >,
    >();

    std::thread::spawn(move || {
        let result = (|| {
            let device = get_input_device(input_device_name.as_deref())
                .map_err(|e| AppError::audio_with_source(e.to_string(), e))?;
            let config = CaptureConfig {
                sample_rate,
                ..CaptureConfig::default()
            };
            // Phase P4: attach live streaming diarization tap BEFORE the drain
            // thread starts (using the actual negotiated sample rate & channel
            // count) so frame 0 aligns 1:1 with the WAV file with zero missed
            // initial chunks or mutex contention. Returns None cleanly when
            // diarization models are absent or this start was already
            // superseded/cancelled while device init was in flight.
            let (handle, waveform_rx) = medical_audio::capture::start_capture_with_tap_factory(
                &device,
                config,
                &wav_path_clone,
                move |actual_rate, actual_channels| {
                    let still_owner = current_recording_for_tap
                        .lock()
                        .ok()
                        .is_some_and(|g| g.as_ref().is_some_and(|r| r.id == recording_id_for_tap));
                    if live_diar_enabled
                        && still_owner
                        && !crate::commands::restart::exit_committed()
                    {
                        live_diar_mgr.start(
                            actual_rate,
                            actual_channels,
                            live_diar_data_dir,
                            live_diar_max_speakers,
                        )
                    } else {
                        None
                    }
                },
            )
            .map_err(|e| AppError::audio_with_source(e.to_string(), e))?;
            let health = handle.health();
            Ok((
                SendCaptureHandle(Some(handle), Some(Arc::clone(&health))),
                waveform_rx,
                health,
            ))
        })();
        let _ = tx.send(result);
    });

    // Receive the capture result on a blocking thread so we don't stall
    // the Tokio async runtime worker while waiting for audio device init.
    let init_result = tokio::task::spawn_blocking(move || {
        rx.recv()
            .map_err(|_| AppError::audio("Audio capture thread panicked".to_string()))
            .and_then(|r| r)
    })
    .await
    .map_err(|e| AppError::audio(format!("capture join: {e}")))
    .and_then(|r| r);

    // Atomically re-verify `recording_active`, `!exit_committed()`, and our
    // ownership token under the `recording_active` lock before publishing
    // `capture_handle`. If device init took >15 s and was timed out, or if
    // exit committed mid-init, drop the live handle on `spawn_blocking`,
    // cancel live diarization if owned, and shred/enqueue the WAV.
    registered_guard.disarm();
    let (waveform_rx, capture_health) =
        publish_or_abort_started_capture(&state, &recording_id_str, &wav_path, init_result).await?;

    info!(
        recording_id = %recording_id,
        file_name = %wav_file_name_for_log,
        device = %device_name_for_log,
        sample_rate,
        "Audio recording started"
    );

    // Spawn a blocking task to consume waveform data and emit Tauri events,
    // plus a ~1 Hz `audio-health` watchdog snapshot.
    //
    // Lifecycle: this task exits when the waveform channel closes (every
    // sender dropped), which happens when the capture drain thread exits —
    // i.e. when `CaptureHandle` is dropped by stop/cancel. See the longer
    // comment previously attached here; that invariant is unchanged.
    //
    // The loop uses recv_timeout rather than a blocking recv so that a
    // device delivering NOTHING (dead stream, wrong device, revoked
    // permission) still produces health events — the watchdog's
    // `secs_since_last_data` then grows and the UI can alert while the
    // recording is still salvageable, instead of at transcription time.
    let app_clone = app.clone();
    tokio::task::spawn_blocking(move || {
        let mut last_health_emit: Option<Instant> = None;
        loop {
            match waveform_rx.recv_timeout(Duration::from_millis(250)) {
                Ok(data) => {
                    let _ = app_clone.emit("waveform-data", &data);
                }
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
            }
            if last_health_emit.is_none_or(|t| t.elapsed() >= Duration::from_secs(1)) {
                last_health_emit = Some(Instant::now());
                let event = AudioHealthEvent::from(capture_health.snapshot(Instant::now()));
                let _ = app_clone.emit("audio-health", &event);
            }
        }
    });

    Ok(recording_id_str)
}

/// Release `recording_active` on a pre-registration error (`resolve_recordings_dir`
/// or `load_app_config` failure) ONLY if no newer medical recording or
/// translation capture has claimed the slot after a >15 s startup timeout.
async fn release_pre_init_slot_if_unclaimed(state: &AppState, mut slot_guard: RecordingSlotGuard) {
    let mut active = state.recording_active.lock().await;
    let translation_holds_slot = state
        .translation
        .lock()
        .await
        .capture
        .holds_recording_slot();
    let medical_unclaimed = {
        let handle_empty = state
            .capture_handle
            .lock()
            .map(|h| h.0.is_none())
            .unwrap_or(true);
        let rec_empty = state
            .current_recording
            .lock()
            .map(|r| r.is_none())
            .unwrap_or(true);
        handle_empty && rec_empty
    };
    if !translation_holds_slot && medical_unclaimed && !is_probe_active(state) {
        *active = false;
    }
    slot_guard.disarm();
}

/// Atomically register `current_recording` as the unique ownership token for an
/// in-flight `start_recording` under `recording_active`.
///
/// Refuses without mutating `*active` or `*current_recording` if the startup
/// slot was already cleared (`!*active`) or claimed by a newer medical or
/// translation capture (e.g. after a >15 s timeout during `resolve_recordings_dir`
/// or `load_app_config`), and distinguishes `exit_committed()` from `!*active`.
async fn register_starting_recording(
    state: &AppState,
    recording_id: String,
    wav_path: std::path::PathBuf,
    slot_guard: &mut RecordingSlotGuard,
) -> AppResult<()> {
    let mut active = state.recording_active.lock().await;
    let translation_holds_slot = state
        .translation
        .lock()
        .await
        .capture
        .holds_recording_slot();
    let exiting = crate::commands::restart::exit_committed();

    // Lock order: `recording_active` -> `translation` -> `capture_handle` -> `current_recording`.
    // Both std::sync locks are released before returning.
    let res = match (state.capture_handle.lock(), state.current_recording.lock()) {
        (Ok(handle_lock), Ok(mut rec_lock)) => {
            let slot_occupied = translation_holds_slot
                || is_probe_active(state)
                || handle_lock.0.is_some()
                || rec_lock.is_some();
            if exiting {
                if !slot_occupied {
                    *active = false;
                }
                Err(AppError::audio(
                    "The app is restarting or quitting — try again in a moment".to_string(),
                ))
            } else if !*active || slot_occupied {
                // Either timed out (`!*active`) or superseded by a newer capture
                // (`slot_occupied`) — never clobber `*active` or `*rec_lock`.
                Err(AppError::audio(
                    "Recording startup was cancelled before the audio device became ready"
                        .to_string(),
                ))
            } else {
                *rec_lock = Some(CurrentRecording {
                    id: recording_id,
                    wav_path,
                    started_at: Instant::now(),
                    paused_at: None,
                    accumulated_pause: std::time::Duration::ZERO,
                });
                Ok(())
            }
        }
        (Err(e), _) => {
            *active = false;
            Err(AppError::MutexPoisoned(format!("capture_handle: {e}")))
        }
        (_, Err(e)) => {
            *active = false;
            Err(AppError::MutexPoisoned(format!("current_recording: {e}")))
        }
    };

    slot_guard.disarm();
    res
}

/// Atomically publish a freshly initialized capture handle into `AppState`
/// under `recording_active`, or tear it down safely if startup was cancelled,
/// timed out by `take_capture_handle_for_stop`, superseded by a newer capture,
/// or preempted by app exit (`exit_committed()`).
///
/// All `std::sync::MutexGuard`s (which wrap `!Send` cpal handles on macOS) are
/// scoped strictly inside synchronous blocks and dropped before any `.await`.
async fn publish_or_abort_started_capture<H>(
    state: &AppState,
    recording_id: &str,
    wav_path: &std::path::Path,
    init_result: AppResult<(SendCaptureHandle, std::sync::mpsc::Receiver<Vec<f32>>, H)>,
) -> AppResult<(std::sync::mpsc::Receiver<Vec<f32>>, H)> {
    match init_result {
        Err(init_err) => {
            let owned_by_us = {
                let active = state.recording_active.lock().await;
                let owned = match state.current_recording.lock() {
                    Ok(mut rec_lock) => {
                        if rec_lock.as_ref().is_some_and(|r| r.id == recording_id) {
                            *rec_lock = None;
                            *active
                        } else {
                            false
                        }
                    }
                    Err(_) => false,
                };
                drop(active);
                owned
            };
            if owned_by_us {
                let live_diar = Arc::clone(&state.live_diarization);
                let _ = tokio::task::spawn_blocking(move || live_diar.cancel()).await;
            }
            let db = Arc::clone(&state.db);
            let data_dir = state.data_dir.clone();
            let rec_id = recording_id.to_string();
            let path = wav_path.to_path_buf();
            let _ = tokio::task::spawn_blocking(move || {
                shred_or_enqueue_discarded_wav(&db, &data_dir, &rec_id, &path);
            })
            .await;
            if owned_by_us {
                *state.recording_active.lock().await = false;
            }
            Err(init_err)
        }
        Ok((send_handle, waveform_rx, capture_health)) => {
            // Lock order: `recording_active` (async) -> `capture_handle` -> `current_recording`.
            // Both std::sync locks are released before any `.await`.
            enum PublishDecision {
                Published,
                Abort {
                    owned_by_us: bool,
                    send_handle: SendCaptureHandle,
                    err: AppError,
                },
            }

            let decision = {
                let active = state.recording_active.lock().await;
                let exiting = crate::commands::restart::exit_committed();
                match (state.capture_handle.lock(), state.current_recording.lock()) {
                    (Ok(mut handle_lock), Ok(mut rec_lock)) => {
                        let owned_by_us = rec_lock.as_ref().is_some_and(|r| r.id == recording_id);
                        if *active && !exiting && owned_by_us && handle_lock.0.is_none() {
                            if let Some(rec) = rec_lock.as_mut() {
                                // Duration clock begins once capture is actually live.
                                rec.started_at = Instant::now();
                            }
                            *handle_lock = send_handle;
                            PublishDecision::Published
                        } else {
                            let release_slot = owned_by_us && *active;
                            if owned_by_us {
                                *rec_lock = None;
                            }
                            let err = if exiting {
                                AppError::audio(
                                    "The app is restarting or quitting — try again in a moment"
                                        .to_string(),
                                )
                            } else {
                                AppError::audio(
                                    "Recording startup was cancelled before the audio device became ready"
                                        .to_string(),
                                )
                            };
                            PublishDecision::Abort {
                                owned_by_us: release_slot,
                                send_handle,
                                err,
                            }
                        }
                    }
                    (Err(e), Ok(mut rec_lock)) => {
                        let owned_by_us = rec_lock.as_ref().is_some_and(|r| r.id == recording_id);
                        let release_slot = owned_by_us && *active;
                        if owned_by_us {
                            *rec_lock = None;
                        }
                        PublishDecision::Abort {
                            owned_by_us: release_slot,
                            send_handle,
                            err: AppError::MutexPoisoned(format!("capture_handle: {e}")),
                        }
                    }
                    (_, Err(e)) => PublishDecision::Abort {
                        owned_by_us: *active,
                        send_handle,
                        err: AppError::MutexPoisoned(format!("current_recording: {e}")),
                    },
                }
            };

            match decision {
                PublishDecision::Published => Ok((waveform_rx, capture_health)),
                PublishDecision::Abort {
                    owned_by_us,
                    send_handle,
                    err,
                } => {
                    warn!(
                        recording_id = %recording_id,
                        owned_by_us,
                        "Aborting newly initialized capture before publication"
                    );
                    // Stop the stream and join the drain thread off the async runtime.
                    let _ = tokio::task::spawn_blocking(move || drop(send_handle)).await;
                    if owned_by_us {
                        let live_diar = Arc::clone(&state.live_diarization);
                        let _ = tokio::task::spawn_blocking(move || live_diar.cancel()).await;
                    }
                    let db = Arc::clone(&state.db);
                    let data_dir = state.data_dir.clone();
                    let rec_id = recording_id.to_string();
                    let path = wav_path.to_path_buf();
                    let _ = tokio::task::spawn_blocking(move || {
                        shred_or_enqueue_discarded_wav(&db, &data_dir, &rec_id, &path);
                    })
                    .await;
                    if owned_by_us {
                        *state.recording_active.lock().await = false;
                    }
                    Err(err)
                }
            }
        }
    }
}

// ──────────────────────────────────────────────────────────────────────────────
// 3. stop_recording
// ──────────────────────────────────────────────────────────────────────────────

/// Take the capture handle for stop/cancel, waiting out an in-flight
/// `start_recording`.
///
/// `start_recording` publishes `recording_active = true` before the capture
/// handle exists (device init can take seconds). A stop/cancel arriving in
/// that window used to read the missing handle as "nothing running", clear
/// the flag, and error — after which start finished with a live capture but
/// `active == false`, and the next start overwrote `capture_handle`,
/// dropping a `CaptureHandle` on an async worker and orphaning the WAV.
///
/// Instead: while the flag is set but the handle hasn't landed, a start is
/// in flight — poll until it resolves.
///
/// Returns `Ok(None)` when nothing is running (flag false, no handle), or
/// `Err` if startup is still unresolved after `MAX_WAIT` (cleared flag +
/// retry-later error, so a wedged start can't lock the user out forever —
/// same anti-lockout tradeoff the old immediate-clear made, just 15 s
/// later).
async fn take_capture_handle_for_stop(state: &AppState) -> AppResult<Option<SendCaptureHandle>> {
    const POLL_MS: u64 = 25;
    const MAX_WAIT_SECS: u64 = 15;
    let deadline = Instant::now() + std::time::Duration::from_secs(MAX_WAIT_SECS);
    loop {
        // Wrap the taken handle immediately: the bare Option<CaptureHandle>
        // is !Send and must never live across the awaits below.
        let wrapper = {
            let mut handle_lock = state
                .capture_handle
                .lock()
                .map_err(|e| AppError::MutexPoisoned(format!("capture_handle: {e}")))?;
            SendCaptureHandle(handle_lock.0.take(), handle_lock.1.take())
        };
        if wrapper.0.is_some() {
            return Ok(Some(wrapper));
        }
        // A Translate-tab capture shares `recording_active` ONLY while its mic
        // slot is live (`Starting`, `Active`, or brief `Processing { mic_stopping: true }`),
        // not while post-mic `Processing` or `StoppedPendingRetry` runs.
        // Return `Ok(None)` immediately without waiting out the startup window
        // or clearing the shared flag while a translation capture holds the mic (P2-19).
        if state
            .translation
            .lock()
            .await
            .capture
            .holds_recording_slot()
        {
            return Ok(None);
        }
        // A microphone probe also shares `recording_active` without populating
        // `state.capture_handle`. Return `Ok(None)` immediately so stop/cancel
        // cannot wait out the 15 s window and reset `recording_active` out from
        // under an active probe.
        if is_probe_active(state) {
            return Ok(None);
        }
        // No handle: nothing running at all, or a start still in flight?
        if !*state.recording_active.lock().await {
            return Ok(None);
        }
        if Instant::now() >= deadline {
            warn!(
                "stop/cancel waited out the startup window with no capture handle; clearing the flag"
            );
            // Under `recording_active`, re-check `capture_handle` atomically so
            // a handle published right at the deadline is returned cleanly.
            // Otherwise clear `current_recording`, cancel any live diarization
            // worker while `recording_active` is still true, and then clear the
            // flag so any late `start_recording` aborts on its post-init check.
            let late_wrapper = {
                let _active = state.recording_active.lock().await;
                if state
                    .translation
                    .lock()
                    .await
                    .capture
                    .holds_recording_slot()
                    || is_probe_active(state)
                {
                    return Ok(None);
                }
                let wrapper = {
                    let mut handle_lock = state
                        .capture_handle
                        .lock()
                        .map_err(|e| AppError::MutexPoisoned(format!("capture_handle: {e}")))?;
                    SendCaptureHandle(handle_lock.0.take(), handle_lock.1.take())
                };
                if wrapper.0.is_none()
                    && let Ok(mut rec_lock) = state.current_recording.lock()
                {
                    *rec_lock = None;
                }
                wrapper
            };
            if late_wrapper.0.is_some() {
                return Ok(Some(late_wrapper));
            }
            let live_diar = Arc::clone(&state.live_diarization);
            let _ = tokio::task::spawn_blocking(move || live_diar.cancel()).await;
            *state.recording_active.lock().await = false;
            return Err(AppError::audio(
                "Recording startup is taking unusually long; try stopping again".to_string(),
            ));
        }
        tokio::time::sleep(std::time::Duration::from_millis(POLL_MS)).await;
    }
}

/// Structured result of `stop_recording`: the recording ID plus the
/// capture watchdog's verdict, so the UI can warn with actionable detail
/// ("0:00 of signal in a 3:12 recording") without re-reading the WAV.
#[derive(Debug, Clone, Serialize)]
pub struct StopRecordingResult {
    pub recording_id: String,
    /// Peak absolute sample over the whole capture (0.0–1.0).
    pub peak: f32,
    /// RMS level over the whole capture.
    pub rms: f32,
    /// Wall-clock duration excluding pauses.
    pub duration_secs: f64,
    /// Span between the first and last detected signal, if any.
    pub signal_secs: Option<f64>,
    /// True when the capture was effectively silent — the same threshold
    /// as `check_recording_audio_levels` (rms < 0.001) plus the
    /// zero-samples case.
    pub is_silent: bool,
    /// First OS-level stream error reported during the capture, if any.
    pub stream_error: Option<String>,
    /// First WAV-file write failure (disk full, unwritable recordings
    /// folder). The file on disk is empty or truncated — not usable.
    pub write_error: Option<String>,
}

/// Stop the active recording and finalize the WAV file.
///
/// Drains the audio buffer, closes the capture stream, and updates the
/// recording's DB row with the final file size and duration. Returns the
/// recording ID plus the watchdog's signal-health verdict.
#[tauri::command]
#[instrument(skip(state), name = "audio::stop_recording")]
pub async fn stop_recording(state: tauri::State<'_, AppState>) -> AppResult<StopRecordingResult> {
    // Take the CaptureHandle out of AppState as a SendCaptureHandle (which is
    // Send+Sync).  We must NOT hold a bare CaptureHandle across an .await
    // because CaptureHandle is !Send.
    let wrapper = match take_capture_handle_for_stop(&state).await? {
        Some(wrapper) => wrapper,
        None => return Err(AppError::audio("No active recording to stop".to_string())),
    };
    stop_recording_with_wrapper(&state, wrapper).await
}

/// Core stop teardown once the live `SendCaptureHandle` has been taken out of
/// `AppState`.
///
/// Keeps `recording_active = true` through `CaptureHandle::drop`,
/// `live_diarization.finish_and_store`, the DB insert + `encryption_pending` +
/// `AudioArtifactsRepo::reserve` transaction, and `publish_binding`, and
/// unconditionally releases `recording_active` via [`RecordingSlotGuard`] on
/// every exit path (including `spawn_blocking` `JoinError`, DB failure, or task
/// cancellation).
async fn stop_recording_with_wrapper(
    state: &AppState,
    wrapper: SendCaptureHandle,
) -> AppResult<StopRecordingResult> {
    let slot_guard = RecordingSlotGuard::new(Arc::clone(&state.recording_active));
    // Keep the health accumulator past the drop: the drain thread folds its
    // final samples in as it joins, and this Arc stays readable after.
    let capture_health = wrapper.1.clone();

    // Drop the wrapper on a blocking worker so CaptureHandle::drop (which
    // joins the drain thread and drops any live-diarization audio tap sender)
    // doesn't block the async runtime. Capture tap drop count right before
    // dropping so `LiveDiarizationManager::finish_and_store` knows whether any
    // tap chunks were lost to backpressure.
    let drop_res = tokio::task::spawn_blocking(move || {
        let dropped = wrapper
            .0
            .as_ref()
            .map(|h| h.tap_dropped_chunks())
            .unwrap_or(0);
        drop(wrapper);
        dropped
    })
    .await
    .map_err(|e| AppError::Other(format!("Stop task panicked: {e}")));

    let res = finalize_stopped_recording_after_drop(state, capture_health, drop_res).await;
    slot_guard.release().await;
    res
}

/// Finalize a stopped recording after `CaptureHandle::drop` has completed (or
/// returned a `JoinError`). Runs entirely while `recording_active` is held by
/// the caller's [`RecordingSlotGuard`] so quit/restart and a new recording
/// cannot race `finish_and_store`, DB insert, reservation, or publication.
async fn finalize_stopped_recording_after_drop(
    state: &AppState,
    capture_health: Option<Arc<CaptureHealth>>,
    drop_res: AppResult<usize>,
) -> AppResult<StopRecordingResult> {
    // Always consume `current_recording` even if dropping the capture handle
    // panicked, so no stale slot ever survives into a later take.
    let current_res = state
        .current_recording
        .lock()
        .map_err(|e| AppError::MutexPoisoned(format!("current_recording: {e}")))
        .map(|mut rec_lock| rec_lock.take());

    let tap_dropped_chunks = match drop_res {
        Ok(dropped) => dropped,
        Err(e) => {
            let live_diar = Arc::clone(&state.live_diarization);
            let _ = tokio::task::spawn_blocking(move || live_diar.cancel()).await;
            return Err(e);
        }
    };

    // Final watchdog snapshot — post-join, so all drain-thread writes are in.
    let health_snap = capture_health
        .as_ref()
        .map(|h| h.snapshot(Instant::now()))
        .unwrap_or_default();

    let current = match current_res {
        Ok(Some(c)) => c,
        Ok(None) => {
            let live_diar = Arc::clone(&state.live_diarization);
            let _ = tokio::task::spawn_blocking(move || live_diar.cancel()).await;
            return Err(AppError::audio(
                "No current recording info found".to_string(),
            ));
        }
        Err(e) => {
            let live_diar = Arc::clone(&state.live_diarization);
            let _ = tokio::task::spawn_blocking(move || live_diar.cancel()).await;
            return Err(e);
        }
    };

    // Compute duration excluding paused time.
    let total_pause = current.accumulated_pause
        + current
            .paused_at
            .map(|p| p.elapsed())
            .unwrap_or(std::time::Duration::ZERO);
    let duration_secs = current
        .started_at
        .elapsed()
        .saturating_sub(total_pause)
        .as_secs_f64();

    // Get file size of the WAV file. Log recording_id and IO kind only
    // (never full directory paths, which may contain PHI).
    let file_size = match std::fs::metadata(&current.wav_path) {
        Ok(m) => m.len(),
        Err(e) => {
            tracing::warn!(
                recording_id = %current.id,
                io_kind = crate::phi_safe_log::io_error_kind(&e),
                "Could not read WAV file metadata"
            );
            0
        }
    };
    if file_size == 0 {
        tracing::warn!(
            recording_id = %current.id,
            "WAV file is empty — audio may not have been captured"
        );
    }

    let recording_uuid = match Uuid::parse_str(&current.id) {
        Ok(id) => id,
        Err(e) => {
            let live_diar = Arc::clone(&state.live_diarization);
            let _ = tokio::task::spawn_blocking(move || live_diar.cancel()).await;
            return Err(AppError::Other(format!("invalid recording id: {e}")));
        }
    };

    // Phase P4: finalize any active live streaming diarization worker (off the
    // async runtime) now that CaptureHandle has dropped and closed the PCM tap.
    // Fast (~<50 ms clustering); caches PrecomputedDiarization under
    // `recording_uuid` for immediate consumption by transcription.
    // Runs BEFORE `recording_active` clears so a new take cannot overwrite
    // `live_diarization.active` or cause cross-recording speaker mixups.
    {
        let live_diar = Arc::clone(&state.live_diarization);
        let finish_id = recording_uuid;
        let _ = tokio::task::spawn_blocking(move || {
            live_diar.finish_and_store(finish_id, tap_dropped_chunks);
        })
        .await;
    }

    // Build the Recording struct.
    let filename = current
        .wav_path
        .file_name()
        .map(|f| f.to_string_lossy().into_owned())
        .unwrap_or_else(|| format!("{}.wav", current.id));

    let mut recording = Recording::new(filename, current.wav_path.clone());
    // Override the auto-generated id with our known UUID.
    recording.id = recording_uuid;
    recording.duration_seconds = Some(duration_secs);
    recording.file_size_bytes = Some(file_size);
    recording.status = ProcessingStatus::Pending;

    // Insert into DB and mark encryption_pending in a single spawn_blocking
    // task so both SQLite writes happen on the same blocking worker thread
    // (never on the Tokio async runtime).
    //
    // Marking encryption_pending BEFORE spawning the background encryption
    // task is load-bearing: if we spawned first, the task could finish and
    // call set_encryption_done on a not-yet-inserted row (a no-op), then
    // this UPDATE would wrongly re-flag an already-encrypted recording as
    // pending — the startup sweep would then re-encrypt ciphertext and
    // corrupt it. Doing insert + flag atomically here closes that race.
    //
    // The insert + UPDATE run inside a single transaction so that if the
    // UPDATE fails (e.g. SQLite busy/disk error) the row insert is rolled
    // back — otherwise we'd have committed a row whose encryption_pending
    // flag is stuck at 0 and the startup sweep would miss it, leaving
    // plaintext on disk.
    let mut reservation_generation: Option<String> = None;
    if file_size > 0 {
        let db = Arc::clone(&state.db);
        // Stage02 B1a: reserve the durable capture reservation in the SAME
        // transaction as insert + encryption_pending. The reservation is
        // committed atomically with the row, so a crash between here and
        // publication leaves enumerable pending-capture work — never an
        // invisible in-flight capture.
        reservation_generation = Some(
            tokio::task::spawn_blocking(move || -> AppResult<String> {
                let conn = db.conn()?;
                // IMMEDIATE transaction with RAII rollback on drop: prevents
                // SQLITE_BUSY_SNAPSHOT under WAL concurrency and ensures a
                // commit failure or panic can never return a pooled r2d2
                // connection with an open transaction.
                let tx = medical_db::unchecked_transaction_immediate(&conn)?;
                RecordingsRepo::insert(&tx, &recording)?;
                tx.execute(
                    "UPDATE recordings SET encryption_pending = 1 WHERE id = ?1",
                    [&recording_uuid.to_string()],
                )
                .map_err(medical_db::DbError::from)?;
                let reservation = AudioArtifactsRepo::reserve(
                    &tx,
                    &recording_uuid,
                    AudioObligation::Required,
                    AudioPlacement::RequiredHere,
                    EvidenceCategory::LocalCapture,
                    None,
                )?;
                tx.commit().map_err(medical_db::DbError::from)?;
                Ok(reservation.generation)
            })
            .await
            .map_err(crate::commands::join_err)??,
        );
    } else {
        // No file (empty recording): still insert the row, but skip the
        // encryption_pending flag since there's nothing to encrypt.
        let db = Arc::clone(&state.db);
        tokio::task::spawn_blocking(move || -> AppResult<()> {
            let conn = db.conn()?;
            RecordingsRepo::insert(&conn, &recording)?;
            Ok(())
        })
        .await
        .map_err(crate::commands::join_err)??;
    }

    state.notify_content_changed(&recording_uuid.to_string());

    // Spawn background encryption — don't block stop_recording.
    // The reader handles both plaintext and encrypted files (checks FE1 magic),
    // so transcription works regardless. The atomic rename guarantees the reader
    // never sees a half-encrypted file.
    //
    // Stage02 B1a: publish the location+state binding SYNCHRONOUSLY at the
    // stop boundary (atomic transaction, consumes the reservation) so a
    // coherent pending-encryption state exists before this command returns;
    // the background task then only encrypts + finalizes evidence.
    let mut binding_generation: Option<String> = None;
    if file_size > 0 {
        let db = Arc::clone(&state.db);
        let enc_path = current.wav_path.clone();
        let rec_id = recording_uuid;
        let size = file_size;
        let reservation =
            reservation_generation.expect("nonzero file implies a reservation generation");
        let generation = tokio::task::spawn_blocking(move || -> AppResult<String> {
            let conn = db.conn()?;
            match AudioArtifactsRepo::publish_binding(
                &conn,
                &rec_id,
                &enc_path,
                Some(size as u64),
                &reservation,
                EvidenceCategory::LocalCapture,
                None,
            ) {
                Ok(g) => Ok(g),
                Err(e) => {
                    // Publication refused (row trashed mid-stop / stale
                    // generation): release only OUR reservation so a retry
                    // stays possible, and surface the failure honestly.
                    let _ = AudioArtifactsRepo::cancel_reservation(&conn, &reservation);
                    Err(AppError::from(e))
                }
            }
        })
        .await
        .map_err(crate::commands::join_err)??;
        binding_generation = Some(generation);
    }

    if let Some(generation) = binding_generation {
        let enc_path = current.wav_path.clone();
        let rec_id = recording_uuid;
        let db_for_enc = Arc::clone(&state.db);
        let data_dir = state.data_dir.clone();
        tokio::task::spawn_blocking(move || {
            encrypt_stopped_recording(&db_for_enc, rec_id, &enc_path, &generation, &data_dir);
        });
        // NOT awaited — fire and forget.
    }

    info!(
        recording_id = %current.id,
        duration_secs = %format!("{:.1}", duration_secs),
        file_size_bytes = file_size,
        peak = %format!("{:.6}", health_snap.peak),
        rms = %format!("{:.6}", health_snap.rms),
        signal_secs = ?health_snap.signal_secs,
        stream_error = ?health_snap.stream_error,
        overrun_samples = health_snap.overrun_samples,
        "Recording stopped and saved"
    );

    Ok(StopRecordingResult {
        recording_id: current.id,
        peak: health_snap.peak,
        rms: health_snap.rms,
        duration_secs,
        signal_secs: health_snap.signal_secs,
        is_silent: verdict_is_silent(&health_snap, duration_secs),
        stream_error: health_snap.stream_error,
        write_error: health_snap.write_error,
    })
}

/// Full-AEAD verification + evidence finalization for one local artifact.
///
/// Returns `true` only when the on-disk ciphertext passed COMPLETE AES-GCM
/// authentication and the verified evidence was recorded against
/// `binding_generation` (or was already recorded idempotently). An FE1
/// magic prefix alone can never satisfy this — the bytes are actually
/// decrypted with the real key.
pub(crate) fn verify_and_finalize_local(
    conn: &rusqlite::Connection,
    rec_id: Uuid,
    path: &std::path::Path,
    binding_generation: &str,
    evidence_category: EvidenceCategory,
) -> bool {
    let ciphertext = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(e) => {
            tracing::error!(
                io_kind = crate::phi_safe_log::io_error_kind(&e),
                "cannot read artifact for full AEAD verification"
            );
            return false;
        }
    };
    match medical_security::file_crypto::decrypt_bytes(&ciphertext) {
        Ok(plaintext) => drop(zeroize::Zeroizing::new(plaintext)),
        Err(e) => {
            tracing::error!(
                error_kind = crate::phi_safe_log::file_crypto_error_kind(&e),
                io_kind = crate::phi_safe_log::file_crypto_io_kind(&e),
                "full AEAD verification failed; NOT finalizing and NOT clearing encryption_pending"
            );
            return false;
        }
    }
    let evidence = VerifiedAeadEvidence::from_fully_authenticated_ciphertext(&ciphertext);
    match AudioArtifactsRepo::finalize(
        conn,
        &rec_id,
        binding_generation,
        &evidence,
        evidence_category,
    ) {
        Ok(_) => true,
        Err(e) => {
            tracing::warn!(
                error_kind = crate::phi_safe_log::db_error_kind(&e),
                sqlite_extended_code = crate::phi_safe_log::db_error_sqlite_code(&e),
                "audio evidence finalize refused"
            );
            false
        }
    }
}

/// Background at-rest encryption for a freshly stopped recording — the
/// stop-path twin of `sweeps::encryption_pending_sweep`.
///
/// Stage02 B1a semantics:
/// - The in-place encryption (a file replacement) and the evidence finalize
///   run under the EXCLUSIVE artifact guard for the canonical data
///   directory. `Busy` defers: `encryption_pending` stays set and the boot
///   sweep retries — the guard is never awaited while holding anything.
/// - The old FE1-magic "already encrypted" shortcut is GONE: the pending
///   flag is cleared only after the existing ciphertext passes FULL AEAD
///   verification, and the verified evidence is recorded at the same time.
///   Magic alone never certified anything.
/// - After a successful in-place encryption the new ciphertext is verified
///   and finalized the same way; verification failure keeps the pending
///   flag for the sweep to re-examine. `pub(crate)` so the Stage03 G3
///   capture-contention integration test can drive the REAL replacement
///   producer from another module's tests.
pub(crate) fn encrypt_stopped_recording(
    db: &medical_db::Database,
    rec_id: Uuid,
    path: &std::path::Path,
    binding_generation: &str,
    data_dir: &std::path::Path,
) {
    // Guard BEFORE any file mutation; a Busy/failed acquisition defers to
    // the boot sweep instead of blocking.
    let _guard = match try_acquire_artifact_guard(data_dir, ArtifactAccess::Mutation) {
        Ok(guard) => guard,
        Err(e) => {
            tracing::info!(
                error_kind = crate::phi_safe_log::artifact_guard_error_kind(&e),
                io_kind = crate::phi_safe_log::artifact_guard_io_kind(&e),
                recording_id = %rec_id,
                "artifact guard unavailable; deferring background encryption to the boot sweep"
            );
            return;
        }
    };
    // Guard against the encrypt-landed-but-flag-still-set window (e.g. the
    // boot sweep raced us to this file): re-encrypting ciphertext would
    // corrupt it — but only FULL AEAD verification clears the flag now.
    if medical_security::file_crypto::is_encrypted(path) {
        if let Ok(conn) = db.conn() {
            if verify_and_finalize_local(
                &conn,
                rec_id,
                path,
                binding_generation,
                EvidenceCategory::LocalCapture,
            ) {
                let _ = RecordingsRepo::set_encryption_done(&conn, &rec_id);
                tracing::debug!(
                    recording_id = %rec_id,
                    "Stopped recording verified by full AEAD; evidence finalized and pending flag cleared"
                );
            } else {
                tracing::warn!(
                    recording_id = %rec_id,
                    "Already-encrypted file failed full AEAD verification; keeping encryption_pending"
                );
            }
        }
        return;
    }
    match medical_security::file_crypto::encrypt_file_in_place(path) {
        Ok(()) => {
            tracing::debug!(
                recording_id = %rec_id,
                "Recording encrypted at rest (background)"
            );
            if let Ok(conn) = db.conn() {
                if verify_and_finalize_local(
                    &conn,
                    rec_id,
                    path,
                    binding_generation,
                    EvidenceCategory::LocalCapture,
                ) {
                    let _ = RecordingsRepo::set_encryption_done(&conn, &rec_id);
                } else {
                    // Encryption succeeded but the just-written ciphertext
                    // did not verify — deeply abnormal; leave the pending
                    // flag for the boot sweep to re-examine honestly.
                    tracing::warn!(
                        recording_id = %rec_id,
                        "fresh ciphertext failed full AEAD verification; keeping encryption_pending"
                    );
                }
            }
        }
        Err(e) => {
            // Leave `encryption_pending` SET so the boot sweep
            // retries on next launch — matching the sweep's own
            // failure semantics (sweeps.rs). Clearing it here
            // would strand the plaintext WAV outside the sweep's
            // view forever after a transient keychain/IO failure.
            tracing::warn!(
                recording_id = %rec_id,
                error_kind = crate::phi_safe_log::file_crypto_error_kind(&e),
                io_kind = crate::phi_safe_log::file_crypto_io_kind(&e),
                "Could not encrypt recording; keeping encryption_pending for the boot sweep to retry"
            );
        }
    }
}

/// The stop-time "is this recording effectively silent" verdict.
///
/// Silent when ANY of:
/// - the WAV file could not be written (disk full, unwritable recordings
///   folder, failed finalize) — the file is empty or truncated regardless
///   of what the microphone delivered;
/// - no samples were captured at all (dead stream / empty WAV);
/// - the whole-file RMS is below the Whisper-hallucination floor
///   (~-60 dBFS) — the same threshold `check_recording_audio_levels`
///   uses;
/// - the watchdog never saw a speech-qualifying chunk (a constant low
///   hum can pass the RMS floor while containing nothing transcribable);
/// - a long recording (≥30 s) whose detected signal spans <5% of its
///   duration — e.g. 2 s of speech diluted into 12 minutes of silence,
///   which passes the RMS floor but will not produce a usable transcript.
///
/// A `stream_error` alone does NOT force the verdict: the OS error may
/// have struck after minutes of good audio, and the live banner already
/// warned the user — the stop dialog stays reserved for recordings that
/// cannot transcribe.
fn verdict_is_silent(snap: &CaptureHealthSnapshot, duration_secs: f64) -> bool {
    if snap.write_error.is_some() {
        return true;
    }
    if snap.total_samples == 0 || !snap.rms.is_finite() || snap.rms < 0.001 {
        return true;
    }
    let Some(signal_secs) = snap.signal_secs else {
        return true;
    };
    duration_secs >= 30.0 && signal_secs < duration_secs * 0.05
}

// ──────────────────────────────────────────────────────────────────────────────
// 4. cancel_recording
// ──────────────────────────────────────────────────────────────────────────────

/// Cancel the current recording, discarding the audio file without saving.
#[tauri::command]
pub async fn cancel_recording(state: tauri::State<'_, AppState>) -> AppResult<()> {
    // Take the CaptureHandle out of AppState (waiting out an in-flight
    // start — see take_capture_handle_for_stop).
    let wrapper = match take_capture_handle_for_stop(&state).await? {
        Some(wrapper) => wrapper,
        None => {
            // Nothing running — only clear stale `current_recording` /
            // `live_diarization` when `recording_active` is STILL `false` under
            // the lock so a concurrent `start_recording` that just registered
            // its pre-init token cannot have its token wiped or diarization
            // worker cancelled.
            cleanup_stale_slot_if_inactive(&state).await?;
            return Err(AppError::audio("No active recording to cancel".to_string()));
        }
    };

    cancel_recording_with_wrapper(&state, wrapper).await
}

/// Best-effort cleanup of stale `current_recording` and `live_diarization`
/// state ONLY while holding `recording_active` and observing `*active == false`.
/// Returns `Ok(true)` if cleanup ran, or `Ok(false)` if a capture is active and
/// was left untouched.
async fn cleanup_stale_slot_if_inactive(state: &AppState) -> AppResult<bool> {
    let active = state.recording_active.lock().await;
    if *active {
        return Ok(false);
    }
    // Clear `current_recording` in its own synchronous block so the
    // `std::sync::MutexGuard` drops before `.await` while `recording_active`
    // remains locked across `live_diar.cancel()`.
    {
        let mut rec_lock = state
            .current_recording
            .lock()
            .map_err(|e| AppError::MutexPoisoned(format!("current_recording: {e}")))?;
        *rec_lock = None;
    }
    let live_diar = Arc::clone(&state.live_diarization);
    let _ = tokio::task::spawn_blocking(move || live_diar.cancel()).await;
    drop(active);
    Ok(true)
}

/// Core cancel teardown once the live `SendCaptureHandle` has been taken out
/// of `AppState`: drops the handle on `spawn_blocking` and ALWAYS runs
/// [`discard_cancelled_recording`] (even if `drop(wrapper)` panics) so
/// `current_recording`, `live_diarization`, the discarded WAV, and
/// `recording_active` are never leaked.
async fn cancel_recording_with_wrapper(
    state: &AppState,
    wrapper: SendCaptureHandle,
) -> AppResult<()> {
    let mut slot_guard = RecordingSlotGuard::new(Arc::clone(&state.recording_active));
    let drop_res = tokio::task::spawn_blocking(move || drop(wrapper))
        .await
        .map_err(|e| AppError::Other(format!("Cancel task panicked: {e}")));

    // Hand off `recording_active` release to `discard_cancelled_recording`,
    // which holds the slot across `live_diar.cancel()` and WAV shred/enqueue.
    slot_guard.disarm();
    let discard_res = discard_cancelled_recording(state).await;
    drop_res?;
    discard_res?;
    Ok(())
}

/// Bind a qualified `CleanupTarget::File` intent for a discarded capture WAV
/// and merge it into `pending_file_removals` so `pending_file_removals_sweep`
/// deterministically shreds and unlinks it (and `orphaned_wav_sweep` skips it).
///
/// PHI-safe: logs recording ID and static error/IO kinds only — never paths or
/// raw error messages.
fn enqueue_discarded_wav_cleanup(
    db: &medical_db::Database,
    rec_id: &str,
    wav_path: &std::path::Path,
) {
    let mut pinned = match medical_db::file_identity::PinnedFile::open(wav_path) {
        Ok(p) => p,
        Err(medical_db::file_identity::PinError::NotFound) => return,
        Err(e) => {
            tracing::warn!(
                recording_id = %rec_id,
                error_kind = crate::phi_safe_log::pin_error_kind(&e),
                io_kind = crate::phi_safe_log::pin_error_io_kind(&e),
                "cancel: could not pin discarded capture for deferred cleanup"
            );
            return;
        }
    };
    let identity = match pinned.identity() {
        Ok(id) => id,
        Err(e) => {
            tracing::warn!(
                recording_id = %rec_id,
                io_kind = crate::phi_safe_log::io_error_kind(&e),
                "cancel: could not inspect discarded capture identity for deferred cleanup"
            );
            return;
        }
    };
    let (sha, len, class) = match pinned.hash_and_classify() {
        Ok(v) => v,
        Err(e) => {
            tracing::warn!(
                recording_id = %rec_id,
                io_kind = crate::phi_safe_log::io_error_kind(&e),
                "cancel: could not hash discarded capture for deferred cleanup"
            );
            return;
        }
    };
    let crypto_kind = match class {
        medical_db::file_identity::ByteClass::Plaintext => {
            medical_db::cleanup_intent::CryptoKind::LegacyPlaintext
        }
        medical_db::file_identity::ByteClass::AeadCiphertext => {
            // Discarded captures are plaintext by construction; never classify
            // as FinalizedAead without full AEAD authentication.
            match pinned.read_all().ok().and_then(|bytes| {
                medical_security::file_crypto::decrypt_bytes(&bytes)
                    .ok()
                    .map(zeroize::Zeroizing::new)
            }) {
                Some(_scrub) => medical_db::cleanup_intent::CryptoKind::FinalizedAead,
                None => {
                    tracing::warn!(
                        recording_id = %rec_id,
                        "cancel: discarded capture has unverified FE1 prefix; refusing deferred cleanup intent"
                    );
                    return;
                }
            }
        }
    };
    let canonical_parent = pinned.canonical_parent().to_string_lossy().into_owned();
    let entry_name = pinned.entry_name().to_string();
    drop(pinned);

    let intent = medical_db::cleanup_intent::CleanupIntent {
        intent_id: medical_db::cleanup_intent::CleanupIntent::mint_intent_id(),
        recording_id: Uuid::parse_str(rec_id).ok(),
        path: wav_path.to_string_lossy().into_owned(),
        generation: None,
        target: medical_db::cleanup_intent::CleanupTarget::File(
            medical_db::cleanup_intent::FileTarget {
                canonical_parent,
                entry_name,
                platform: medical_db::cleanup_intent::FilePlatform::current(),
                volume_id: identity.volume_id,
                file_id: identity.file_id,
                content_sha256: sha,
                content_len: len,
                crypto_kind,
            },
        ),
        authorized_evidence: None,
    };

    let conn = match db.conn() {
        Ok(c) => c,
        Err(e) => {
            tracing::warn!(
                recording_id = %rec_id,
                error_kind = crate::phi_safe_log::db_error_kind(&e),
                sqlite_extended_code = crate::phi_safe_log::db_error_sqlite_code(&e),
                "cancel: DB unavailable while enqueueing discarded capture cleanup"
            );
            return;
        }
    };
    if let Err(e) = medical_db::ContentSyncRepo::update_pending_file_removals(&conn, |queue| {
        medical_db::cleanup_intent::merge_intents(queue, vec![intent]);
        Ok(())
    }) {
        tracing::warn!(
            recording_id = %rec_id,
            error_kind = crate::phi_safe_log::db_error_kind(&e),
            sqlite_extended_code = crate::phi_safe_log::db_error_sqlite_code(&e),
            "cancel: failed to enqueue discarded capture in pending_file_removals"
        );
    }
}

/// Immediately shred and unlink a discarded capture WAV under
/// `ArtifactAccess::Mutation`, or enqueue a qualified `pending_file_removals`
/// cleanup intent if the guard is busy or shredding fails with a
/// non-`NotFound` error. Never abandons cancelled plaintext PHI to
/// `orphaned_wav_sweep`.
///
/// MUST run on a blocking worker (`spawn_blocking`). PHI-safe logging only.
fn shred_or_enqueue_discarded_wav(
    db: &medical_db::Database,
    data_dir: &std::path::Path,
    rec_id: &str,
    wav_path: &std::path::Path,
) {
    match std::fs::symlink_metadata(wav_path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
        Err(e) => {
            tracing::warn!(
                recording_id = %rec_id,
                io_kind = crate::phi_safe_log::io_error_kind(&e),
                "cancel: could not stat discarded capture"
            );
            enqueue_discarded_wav_cleanup(db, rec_id, wav_path);
            return;
        }
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_file() {
                tracing::warn!(
                    recording_id = %rec_id,
                    "cancel: refusing to shred symlink or non-regular discarded capture"
                );
                return;
            }
        }
    }

    match try_acquire_artifact_guard(data_dir, ArtifactAccess::Mutation) {
        Ok(_guard) => match medical_security::file_crypto::shred_and_unlink(wav_path) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                tracing::warn!(
                    recording_id = %rec_id,
                    io_kind = crate::phi_safe_log::io_error_kind(&e),
                    "cancel: shred/unlink of discarded capture failed; enqueueing in pending_file_removals"
                );
                enqueue_discarded_wav_cleanup(db, rec_id, wav_path);
            }
        },
        Err(e) => {
            tracing::warn!(
                recording_id = %rec_id,
                error_kind = crate::phi_safe_log::artifact_guard_error_kind(&e),
                io_kind = crate::phi_safe_log::artifact_guard_io_kind(&e),
                "cancel: artifact guard busy; enqueueing discarded capture in pending_file_removals"
            );
            enqueue_discarded_wav_cleanup(db, rec_id, wav_path);
        }
    }
}

/// Cancel-side teardown after the capture handle is dropped: consumes
/// `current_recording`, cancels any active `live_diarization` worker, shreds
/// (or enqueues in `pending_file_removals`) the discarded plaintext capture
/// WAV on the blocking pool, and ONLY THEN releases `recording_active` via
/// [`RecordingSlotGuard`].
///
/// Keeping `recording_active = true` through `live_diar.cancel()` prevents a
/// newly started take from having its live diarization worker killed by a
/// cancelling take, and holding it across the shred/enqueue ensures
/// coordinated quit/restart cannot exit mid-cleanup.
async fn discard_cancelled_recording(state: &AppState) -> AppResult<Option<CurrentRecording>> {
    let slot_guard = RecordingSlotGuard::new(Arc::clone(&state.recording_active));
    let taken_res = state
        .current_recording
        .lock()
        .map_err(|e| AppError::MutexPoisoned(format!("current_recording: {e}")))
        .map(|mut rec_lock| rec_lock.take());

    // Immediately cancel any active live-diarization worker and zeroize its
    // in-RAM PCM buffers BEFORE releasing `recording_active`.
    {
        let live_diar = Arc::clone(&state.live_diarization);
        let _ = tokio::task::spawn_blocking(move || live_diar.cancel()).await;
    }

    let taken = match taken_res {
        Ok(t) => t,
        Err(e) => {
            slot_guard.release().await;
            return Err(e);
        }
    };

    if let Some(current) = &taken {
        // Offload the artifact guard + full-file overwrite/fsync shred (or
        // qualified `pending_file_removals` enqueue on Busy/IO error) onto
        // the blocking pool so cancelling a long take never stalls the Tokio
        // async runtime.
        let db = Arc::clone(&state.db);
        let wav_path = current.wav_path.clone();
        let rec_id = current.id.clone();
        let data_dir = state.data_dir.clone();
        let _ = tokio::task::spawn_blocking(move || {
            shred_or_enqueue_discarded_wav(&db, &data_dir, &rec_id, &wav_path);
        })
        .await;
    }

    slot_guard.release().await;
    Ok(taken)
}

// ──────────────────────────────────────────────────────────────────────────────
// 5. pause_recording
// ──────────────────────────────────────────────────────────────────────────────

/// Pause the active recording (stop writing audio samples to disk).
///
/// The capture stream remains open but audio data is discarded until
/// `resume_recording` is called.
#[tauri::command]
pub fn pause_recording(state: tauri::State<'_, AppState>) -> AppResult<()> {
    let handle_lock = state
        .capture_handle
        .lock()
        .map_err(|e| AppError::MutexPoisoned(format!("capture_handle: {e}")))?;
    if handle_lock.0.is_none() {
        return Err(AppError::audio("No active recording to pause".to_string()));
    }
    if let Some(handle) = &handle_lock.0 {
        handle.pause();
    }
    // Record the pause start time so we can subtract it from duration.
    if let Ok(mut rec_lock) = state.current_recording.lock()
        && let Some(rec) = rec_lock.as_mut()
        && rec.paused_at.is_none()
    {
        rec.paused_at = Some(Instant::now());
    }
    Ok(())
}

// ──────────────────────────────────────────────────────────────────────────────
// 6. resume_recording
// ──────────────────────────────────────────────────────────────────────────────

/// Resume a previously paused recording.
#[tauri::command]
pub fn resume_recording(state: tauri::State<'_, AppState>) -> AppResult<()> {
    let handle_lock = state
        .capture_handle
        .lock()
        .map_err(|e| AppError::MutexPoisoned(format!("capture_handle: {e}")))?;
    if handle_lock.0.is_none() {
        return Err(AppError::audio("No active recording to resume".to_string()));
    }
    if let Some(handle) = &handle_lock.0 {
        handle.resume();
    }
    // Accumulate the pause duration so stop_recording can subtract it.
    if let Ok(mut rec_lock) = state.current_recording.lock()
        && let Some(rec) = rec_lock.as_mut()
        && let Some(paused_at) = rec.paused_at.take()
    {
        rec.accumulated_pause += paused_at.elapsed();
    }
    Ok(())
}

// ──────────────────────────────────────────────────────────────────────────────
// 7. get_recording_state
// ──────────────────────────────────────────────────────────────────────────────

/// Snapshot of the current recording status, used by the frontend on boot to
/// recover from a webview reload that left an orphan capture running.
#[derive(Debug, Clone, Serialize)]
pub struct RecordingStateSnapshot {
    pub active: bool,
    pub recording_id: Option<String>,
    /// Elapsed recording time EXCLUDING paused intervals, so the recovered
    /// timer doesn't drift from the duration that stop_recording will
    /// persist (which subtracts pause time).
    pub elapsed_secs: Option<f64>,
    /// True while the orphan capture is paused — the frontend restores the
    /// paused button state instead of showing a running timer.
    pub paused: bool,
}

/// Get the current recording state for the frontend's boot recovery.
///
/// Returns whether a recording is active, its ID, pause-aware elapsed time,
/// and whether it is currently paused, so the frontend can recover from a
/// webview reload that left an orphan capture running.
#[tauri::command]
pub async fn get_recording_state(
    state: tauri::State<'_, AppState>,
) -> AppResult<RecordingStateSnapshot> {
    let active = *state.recording_active.lock().await && !is_probe_active(&state);
    let current = {
        let guard = state
            .current_recording
            .lock()
            .map_err(|e| AppError::MutexPoisoned(format!("current_recording: {e}")))?;
        guard.as_ref().map(|c| {
            // Mirror stop_recording's duration math: wall clock minus every
            // pause interval, including one still in progress.
            let total_pause = c.accumulated_pause
                + c.paused_at
                    .map(|p| p.elapsed())
                    .unwrap_or(std::time::Duration::ZERO);
            let elapsed = c.started_at.elapsed().saturating_sub(total_pause);
            (c.id.clone(), c.paused_at.is_some(), elapsed.as_secs_f64())
        })
    };
    let (recording_id, paused, elapsed_secs) = match current {
        Some((id, paused, elapsed)) => (Some(id), paused, Some(elapsed)),
        None => (None, false, None),
    };
    Ok(RecordingStateSnapshot {
        active,
        recording_id,
        elapsed_secs,
        paused,
    })
}

// ──────────────────────────────────────────────────────────────────────────────
// 8. check_recording_audio_levels
// ──────────────────────────────────────────────────────────────────────────────

/// Stats reported by `check_recording_audio_levels`.
///
/// `peak` is the maximum absolute sample value (0.0–1.0 for float PCM).
/// `rms` is the root-mean-square level across all samples.
/// `is_silent` is true when rms < 0.001 (about -60 dBFS) — a threshold at which
/// Whisper tends to hallucinate rather than transcribe real content — or when
/// the file contains no samples at all (empty/corrupt import).
#[derive(Debug, Clone, Serialize)]
pub struct RecordingAudioLevels {
    pub peak: f32,
    pub rms: f32,
    pub is_silent: bool,
}

/// Analyze the audio levels of a finished recording.
///
/// Returns peak, RMS, and a silence flag. Used by the frontend to warn when
/// a recording is too quiet (Whisper tends to hallucinate on silent audio).
#[tauri::command]
pub async fn check_recording_audio_levels(
    state: tauri::State<'_, AppState>,
    recording_id: String,
) -> AppResult<RecordingAudioLevels> {
    let uuid = Uuid::parse_str(&recording_id)
        .map_err(|e| AppError::Other(format!("invalid recording id: {e}")))?;

    let db = Arc::clone(&state.db);
    let data_dir = state.data_dir.clone();
    let levels = tokio::task::spawn_blocking(move || {
        check_recording_audio_levels_inner(&db, &data_dir, &uuid)
    })
    .await
    .map_err(crate::commands::join_err)??;

    if levels.is_silent {
        warn!(
            recording_id = %recording_id,
            peak = %format!("{:.6}", levels.peak),
            rms = %format!("{:.6}", levels.rms),
            "Recording flagged as silent by check_recording_audio_levels"
        );
    }
    Ok(levels)
}

/// Blocking core of [`check_recording_audio_levels`]: holds
/// `ArtifactAccess::Capture` across the active-row check and WAV decode so
/// audio reads never race with `shred_and_unlink`, and rejects trashed
/// recordings via `get_by_id_active` (#6-LOW-11).
pub(crate) fn check_recording_audio_levels_inner(
    db: &Arc<medical_db::Database>,
    data_dir: &std::path::Path,
    uuid: &Uuid,
) -> AppResult<RecordingAudioLevels> {
    let _capture_guard =
        try_acquire_artifact_guard(data_dir, ArtifactAccess::Capture).map_err(|e| match e {
            medical_db::ownership::ArtifactGuardError::Busy => AppError::audio(
                "Audio files are temporarily busy with maintenance — please try again in a moment."
                    .to_string(),
            ),
            other => AppError::audio(format!("Cannot guard audio read: {other}")),
        })?;
    let conn = db.conn()?;
    let recording = RecordingsRepo::get_by_id_active(&conn, uuid).map_err(AppError::from)?;
    compute_audio_levels(&recording.audio_path)
}

/// Int-PCM full-scale for a WAV's `bits_per_sample`. The sibling of
/// `transcription::helpers::compute_int_max_val`: a crafted imported WAV
/// claiming `bits_per_sample` 0 or > 32 must be rejected with an error, not
/// shifted — `1u64 << (bps - 1)` underflows at 0 (garbage peak/rms) and
/// overflows the u64 shift at 65+, a debug-build panic.
fn compute_int_max_val(bits_per_sample: u16) -> AppResult<f32> {
    if bits_per_sample == 0 || bits_per_sample > 32 {
        return Err(AppError::processing(format!(
            "Corrupt WAV: bits_per_sample is {bits_per_sample} (must be 1-32)"
        )));
    }
    Ok((1u64 << (bits_per_sample - 1)) as f32)
}

fn compute_audio_levels(path: &std::path::Path) -> AppResult<RecordingAudioLevels> {
    // Decrypt-then-open: handles encrypted recordings AND legacy plaintext.
    let reader = crate::commands::transcription::helpers::open_recording_wav(path)?;
    let spec = reader.spec();

    let (peak, sum_sq, count) = match spec.sample_format {
        hound::SampleFormat::Float => {
            let mut peak = 0.0f32;
            let mut sum_sq = 0.0f64;
            let mut count: u64 = 0;
            for sample in reader.into_samples::<f32>() {
                let raw =
                    sample.map_err(|e| AppError::processing(format!("Corrupt WAV sample: {e}")))?;
                let s = if raw.is_finite() { raw } else { 0.0 };
                let abs = s.abs();
                if abs > peak {
                    peak = abs;
                }
                sum_sq += (s as f64) * (s as f64);
                count += 1;
            }
            (peak, sum_sq, count)
        }
        hound::SampleFormat::Int => {
            let max_val = compute_int_max_val(spec.bits_per_sample)?;
            let mut peak = 0.0f32;
            let mut sum_sq = 0.0f64;
            let mut count: u64 = 0;
            for sample in reader.into_samples::<i32>() {
                let raw =
                    sample.map_err(|e| AppError::processing(format!("Corrupt WAV sample: {e}")))?;
                let s = raw as f32 / max_val;
                let abs = s.abs();
                if abs > peak {
                    peak = abs;
                }
                sum_sq += (s as f64) * (s as f64);
                count += 1;
            }
            (peak, sum_sq, count)
        }
    };

    let rms = if count == 0 {
        0.0f32
    } else {
        (sum_sq / count as f64).sqrt() as f32
    };

    Ok(RecordingAudioLevels {
        peak,
        rms,
        // Zero samples (empty/corrupt import) must count as silent — the
        // old `count > 0 &&` guard let an empty WAV report NOT silent,
        // skipping the silence dialog and failing later at transcription
        // with a dead-end error. rms is 0.0 when count is 0.
        is_silent: rms < 0.001,
    })
}

// ──────────────────────────────────────────────────────────────────────────────
// 9. run_microphone_probe
// ──────────────────────────────────────────────────────────────────────────────

/// Result of the Settings → Audio "Test microphone" probe.
#[derive(Debug, Clone, Serialize)]
pub struct MicrophoneProbeResult {
    pub peak: f32,
    pub rms: f32,
    /// True when the probe captured effectively no signal — a muted or
    /// misrouted mic. (A probe that captures NOTHING at all errors out
    /// instead: that means the device never delivered samples.)
    pub is_silent: bool,
    pub sample_rate: u32,
    pub channels: u16,
    pub samples: usize,
}

/// Maximum overhead beyond the requested probe duration before timing out a
/// wedged cpal device open/probe thread. Kept strictly below
/// `take_capture_handle_for_stop`'s 15 s window.
const PROBE_TIMEOUT_OVERHEAD: Duration = Duration::from_secs(8);

/// Testable core of [`run_microphone_probe`]: claims the shared capture slot
/// via [`claim_probe_slot`] (which enforces `exit_committed()` and registers a
/// unique probe token), guards release with an ownership-checked RAII
/// [`ProbeSlotGuard`], and bounds the wait on the dedicated probe thread with
/// `probe_timeout`.
async fn run_microphone_probe_with<F>(
    state: &AppState,
    probe_timeout: Duration,
    probe_fn: F,
) -> AppResult<MicrophoneProbeResult>
where
    F: FnOnce() -> AppResult<medical_audio::capture::DeviceProbe> + Send + 'static,
{
    let slot_guard = claim_probe_slot(state).await?;

    // cpal streams are !Send — execute on a dedicated std::thread (same
    // pattern as start_recording's capture thread).
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(probe_fn());
    });

    // Bound the wait so a wedged audio driver cannot pin `recording_active`
    // indefinitely. `ProbeSlotGuard` guarantees ownership-checked cleanup on
    // normal return, error, timeout, panic, or future cancellation/drop.
    let probe_res = tokio::task::spawn_blocking(move || match rx.recv_timeout(probe_timeout) {
        Ok(res) => res,
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => Err(AppError::audio(
            "Microphone test timed out — the audio device did not respond in time".to_string(),
        )),
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => Err(AppError::audio(
            "Microphone probe thread panicked".to_string(),
        )),
    })
    .await
    .map_err(super::join_err)
    .and_then(|r| r);

    slot_guard.release().await;

    let probe = probe_res?;
    let peak = if probe.peak.is_finite() {
        probe.peak
    } else {
        0.0
    };
    let rms = if probe.rms.is_finite() {
        probe.rms as f32
    } else {
        0.0
    };
    Ok(MicrophoneProbeResult {
        is_silent: !rms.is_finite() || rms < 0.001,
        peak,
        rms,
        sample_rate: probe.sample_rate,
        channels: probe.channels,
        samples: probe.samples,
    })
}

/// Capture ~1.2 s from the given (or default) input device and report its
/// level stats — the pre-flight "is this mic actually capturing" check so
/// a dead input can be caught before clinic starts, not at transcription
/// time. Refuses to run while a recording is in progress or during app exit.
#[tauri::command]
pub async fn run_microphone_probe(
    state: tauri::State<'_, AppState>,
    device: Option<String>,
    duration_ms: Option<u64>,
) -> AppResult<MicrophoneProbeResult> {
    let duration = Duration::from_millis(duration_ms.unwrap_or(1_200).clamp(300, 3_000));
    let probe_timeout = duration + PROBE_TIMEOUT_OVERHEAD;
    run_microphone_probe_with(&state, probe_timeout, move || {
        get_input_device(device.as_deref())
            .map_err(|e| AppError::audio_with_source(e.to_string(), e))
            .and_then(|dev| {
                medical_audio::capture::probe_device(&dev, duration)
                    .map_err(|e| AppError::audio_with_source(e.to_string(), e))
            })
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verdict_silent_for_empty_or_below_floor() {
        // Dead stream: zero samples.
        let empty = CaptureHealthSnapshot::default();
        assert!(verdict_is_silent(&empty, 0.0));

        // Samples but digital/very quiet silence (rms below the -60 dBFS floor).
        let quiet = CaptureHealthSnapshot {
            total_samples: 480_000,
            rms: 0.0004,
            ..Default::default()
        };
        assert!(verdict_is_silent(&quiet, 30.0));
    }

    #[test]
    fn verdict_silent_when_wav_write_failed_even_with_healthy_signal() {
        // Disk-full / unwritable-folder case: the microphone delivered
        // perfectly healthy signal, but nothing usable reached the file.
        let unwritten = CaptureHealthSnapshot {
            total_samples: 480_000 * 3,
            rms: 0.05,
            signal_secs: Some(170.0),
            write_error: Some("audio file write failed: disk full".to_string()),
            ..Default::default()
        };
        assert!(verdict_is_silent(&unwritten, 180.0));
    }

    #[test]
    fn verdict_stream_error_alone_does_not_force_silent() {
        // An OS stream error may strike after minutes of good audio — the
        // live banner warned; the stop dialog stays for unusable files.
        let truncated = CaptureHealthSnapshot {
            total_samples: 480_000 * 3,
            rms: 0.05,
            signal_secs: Some(170.0),
            stream_error: Some("device disconnected".to_string()),
            ..Default::default()
        };
        assert!(!verdict_is_silent(&truncated, 180.0));
    }

    #[test]
    fn verdict_silent_when_no_speech_chunk_ever_detected() {
        // A constant low hum passes the RMS floor but never qualified as a
        // speech chunk (signal_secs None) — nothing transcribable.
        let hum = CaptureHealthSnapshot {
            total_samples: 960_000,
            rms: 0.002,
            signal_secs: None,
            ..Default::default()
        };
        assert!(verdict_is_silent(&hum, 60.0));
    }

    #[test]
    fn verdict_silent_when_signal_diluted_in_long_recording() {
        // 2 s of speech in a 12-minute recording: rms ≈ 0.0026 passes the
        // floor, but <5% signal span on a ≥30 s recording is not usable.
        let dilute = CaptureHealthSnapshot {
            total_samples: 480_000 * 12,
            rms: 0.0026,
            signal_secs: Some(2.0),
            ..Default::default()
        };
        assert!(verdict_is_silent(&dilute, 720.0));

        // The same 2 s span in a SHORT recording is fine (ratio gate only
        // applies to ≥30 s — a brief consult snippet with real speech).
        let short = CaptureHealthSnapshot { ..dilute };
        assert!(!verdict_is_silent(&short, 10.0));
    }

    #[test]
    fn verdict_healthy_for_normal_speech() {
        let healthy = CaptureHealthSnapshot {
            total_samples: 480_000 * 3,
            rms: 0.05,
            signal_secs: Some(170.0),
            ..Default::default()
        };
        assert!(!verdict_is_silent(&healthy, 180.0));
    }

    /// Quiet-but-valid consult: true RMS 0.02 sits inside the "conversational
    /// speech" band (0.02–0.3) with detected signal — it must NOT be flagged
    /// silent. Pins the sqrt in `CaptureHealthSnapshot::rms`: when the
    /// snapshot carried a mean square instead, 0.02² = 0.0004 fell below the
    /// 0.001 floor and every quiet recording tripped the silence dialog.
    #[test]
    fn verdict_not_silent_for_quiet_real_speech() {
        let quiet = CaptureHealthSnapshot {
            total_samples: 480_000 * 3,
            rms: 0.02,
            signal_secs: Some(170.0),
            ..Default::default()
        };
        assert!(!verdict_is_silent(&quiet, 180.0));

        // The floor itself stays a true-RMS -60 dBFS threshold: below it is
        // still silent.
        let below_floor = CaptureHealthSnapshot {
            total_samples: 480_000 * 3,
            rms: 0.0009,
            signal_secs: Some(170.0),
            ..Default::default()
        };
        assert!(verdict_is_silent(&below_floor, 180.0));
    }

    /// Simulates a poisoned `std::sync::Mutex` and verifies the lock attempt
    /// produces an `AppError::MutexPoisoned` rather than panicking.
    #[test]
    fn poisoned_mutex_propagates_as_app_error() {
        use std::sync::{Arc, Mutex};

        let mutex: Arc<Mutex<u32>> = Arc::new(Mutex::new(0));
        let mutex_clone = Arc::clone(&mutex);

        // Poison the mutex by panicking while holding the lock.
        let handle = std::thread::spawn(move || {
            let _guard = mutex_clone.lock().unwrap();
            panic!("poison the lock");
        });
        // Swallow the panic from the spawned thread.
        let _ = handle.join();

        // Attempt to lock the now-poisoned mutex using the same pattern as
        // the production code.
        let result: AppResult<u32> = (|| {
            let guard = mutex
                .lock()
                .map_err(|e| AppError::MutexPoisoned(format!("capture_handle: {e}")))?;
            Ok(*guard)
        })();

        match result {
            Err(AppError::MutexPoisoned(msg)) => {
                assert!(
                    msg.contains("capture_handle"),
                    "error message should include the lock name, got: {msg}"
                );
            }
            other => panic!(
                "expected Err(AppError::MutexPoisoned), got: {:?}",
                other.map(|_| "Ok")
            ),
        }
    }

    /// Same-second stop → restart and DST fall-back / clock step-backs must
    /// never collide on the WAV filename (which would fail `O_CREAT | O_EXCL`
    /// or truncate an existing patient's WAV). Both the millisecond suffix and
    /// the 8-hex UUID suffix disambiguate every take.
    #[test]
    fn wav_filenames_within_the_same_second_differ() {
        use chrono::TimeZone;
        let base = chrono::Local
            .with_ymd_and_hms(2026, 10, 8, 12, 0, 0)
            .unwrap();
        let id_a = Uuid::parse_str("12345678-1111-4111-8111-111111111111").unwrap();
        let id_b = Uuid::parse_str("abcdef01-2222-4222-8222-222222222222").unwrap();

        let a = capture_wav_filename(base, id_a);
        // Same second, next millisecond — different name.
        let b = capture_wav_filename(base + chrono::TimeDelta::milliseconds(1), id_a);
        assert_ne!(a, b, "captures one millisecond apart must not share a name");
        // Identical local timestamp (e.g. DST fall-back) with different UUID — different name.
        let dst_dup = capture_wav_filename(base, id_b);
        assert_ne!(
            a, dst_dup,
            "captures at identical local timestamp must be disambiguated by UUID suffix"
        );
        // Same instant + same UUID — deterministic naming.
        assert_eq!(a, capture_wav_filename(base, id_a));
        assert_eq!(a, "Recording_2026-10-08_12-00-00_000_12345678");
        assert_eq!(b, "Recording_2026-10-08_12-00-00_001_12345678");
        assert_eq!(dst_dup, "Recording_2026-10-08_12-00-00_000_abcdef01");
    }

    /// Stop-path twin of the boot sweep's already-encrypted guard
    /// (`encryption_sweep_clears_flag_when_file_already_encrypted`): a file
    /// Already carrying the FE1 magic: never re-encrypted — and since
    /// Stage02 B1a the flag only clears after FULL AEAD verification, a
    /// magic-only unauthenticated file keeps the pending flag.
    #[test]
    fn encrypt_stopped_recording_magic_only_ciphertext_cannot_clear_pending() {
        let _mock = crate::testutil::KeychainMockGuard::fixed_db_key([0xCCu8; 32]);
        let tmp = tempfile::tempdir().expect("tempdir");
        // FE1 magic + junk: `is_encrypted` only inspects the prefix, but
        // Stage02 B1a requires FULL AEAD verification before the pending
        // flag clears — magic alone must NOT certify the artifact.
        let audio_path = tmp.path().join("already-enc.wav");
        let original = b"FE1\x00\x01\x02ciphertext-bytes".to_vec();
        std::fs::write(&audio_path, &original).expect("write fake enc");

        let db = medical_db::Database::open_in_memory().expect("db");
        let rec_id = Uuid::new_v4();
        let generation = {
            let conn = db.conn().expect("conn");
            let mut rec = Recording::new("already-enc.wav", audio_path.clone());
            rec.id = rec_id;
            RecordingsRepo::insert(&conn, &rec).expect("insert");
            conn.execute(
                "UPDATE recordings SET encryption_pending = 1 WHERE id = ?1",
                [&rec_id.to_string()],
            )
            .expect("flag pending");
            let reservation = AudioArtifactsRepo::reserve(
                &conn,
                &rec_id,
                AudioObligation::Required,
                AudioPlacement::RequiredHere,
                EvidenceCategory::LocalCapture,
                None,
            )
            .expect("reserve");
            AudioArtifactsRepo::publish_binding(
                &conn,
                &rec_id,
                &audio_path,
                Some(original.len() as u64),
                &reservation.generation,
                EvidenceCategory::LocalCapture,
                None,
            )
            .expect("publish")
        };

        encrypt_stopped_recording(&db, rec_id, &audio_path, &generation, tmp.path());

        assert_eq!(
            std::fs::read(&audio_path).expect("read back"),
            original,
            "already-encrypted file must not be re-encrypted (ciphertext-in corrupts)"
        );
        let conn = db.conn().expect("conn");
        let pending = RecordingsRepo::list_encryption_pending(&conn).expect("list pending");
        assert_eq!(
            pending.len(),
            1,
            "magic-only ciphertext failed full AEAD verification; the pending flag MUST stay set"
        );
        let state = AudioArtifactsRepo::state(&conn, &rec_id)
            .expect("state")
            .expect("state row");
        assert_ne!(
            state.lifecycle,
            medical_db::audio_artifacts::AudioLifecycle::Finalized,
            "unauthenticated ciphertext can never finalize"
        );
    }

    /// The plaintext path still encrypts and clears the flag (the happy
    /// path of the same helper, under the synthetic-key mock).
    #[test]
    fn encrypt_stopped_recording_encrypts_plaintext_and_clears_flag() {
        let _mock = crate::testutil::KeychainMockGuard::fixed_db_key([0xCCu8; 32]);
        let tmp = tempfile::tempdir().expect("tempdir");
        let audio_path = tmp.path().join("plaintext.wav");
        std::fs::write(&audio_path, b"RIFF fake plaintext wav bytes").expect("write wav");

        let db = medical_db::Database::open_in_memory().expect("db");
        let rec_id = Uuid::new_v4();
        let generation = {
            let conn = db.conn().expect("conn");
            let mut rec = Recording::new("plaintext.wav", audio_path.clone());
            rec.id = rec_id;
            RecordingsRepo::insert(&conn, &rec).expect("insert");
            conn.execute(
                "UPDATE recordings SET encryption_pending = 1 WHERE id = ?1",
                [&rec_id.to_string()],
            )
            .expect("flag pending");
            // Stage02 B1a: mirror the stop path — durable reservation then
            // guarded publication — so finalize can bind the evidence.
            let reservation = AudioArtifactsRepo::reserve(
                &conn,
                &rec_id,
                AudioObligation::Required,
                AudioPlacement::RequiredHere,
                EvidenceCategory::LocalCapture,
                None,
            )
            .expect("reserve");
            AudioArtifactsRepo::publish_binding(
                &conn,
                &rec_id,
                &audio_path,
                Some(28),
                &reservation.generation,
                EvidenceCategory::LocalCapture,
                None,
            )
            .expect("publish")
        };

        encrypt_stopped_recording(&db, rec_id, &audio_path, &generation, tmp.path());

        assert!(
            medical_security::file_crypto::is_encrypted(&audio_path),
            "plaintext stopped recording encrypted at rest"
        );
        let conn = db.conn().expect("conn");
        let pending = RecordingsRepo::list_encryption_pending(&conn).expect("list pending");
        assert!(pending.is_empty(), "flag cleared after verified encryption");
        let state = AudioArtifactsRepo::state(&conn, &rec_id)
            .expect("state")
            .expect("state row");
        assert_eq!(
            state.lifecycle,
            medical_db::audio_artifacts::AudioLifecycle::Finalized,
            "full AEAD verification finalizes the evidence"
        );
        assert!(
            state.ciphertext_sha256.is_some() && state.ciphertext_len.is_some(),
            "finalized state carries ciphertext identity"
        );
    }

    /// The bps bound its transcription-side sibling
    /// (`compute_int_max_val` in transcription/helpers.rs) already has: 0
    /// and out-of-range depths are rejected as errors, never shifted (a
    /// crafted import claiming bps 0/33 panicked debug builds at
    /// `1u64 << (bps - 1)`).
    #[test]
    fn compute_int_max_val_rejects_zero_and_out_of_range_bits() {
        let err = compute_int_max_val(0).unwrap_err();
        let msg = format!("{err}");
        assert!(
            msg.to_lowercase().contains("bits_per_sample"),
            "expected helpful error mentioning bits_per_sample, got: {msg}"
        );
        assert!(compute_int_max_val(33).is_err(), "bps > 32 rejected");
        // In-range depths keep their full-scale values.
        assert_eq!(compute_int_max_val(16).unwrap(), 32768.0);
        assert_eq!(compute_int_max_val(32).unwrap(), 2147483648.0);
    }

    /// Cancel-side teardown: the stored CurrentRecording slot is consumed,
    /// the shared capture flag released, and the plaintext capture WAV
    /// shredded off disk. (The flag/slot interleaving itself is not
    /// race-testable here — this pins the teardown contract the reorder
    /// serves.)
    #[tokio::test]
    async fn discard_cancelled_recording_clears_slot_flag_and_shreds_wav() {
        use crate::commands::generation::test_helpers::MockCompletionProvider;
        use medical_core::types::settings::AppConfig;

        let provider = Arc::new(MockCompletionProvider::new("mock", "x", 1));
        let (mut state, _) =
            crate::commands::generation::test_helpers::build_test_state_with_provider(
                AppConfig::default(),
                "",
                provider,
            )
            .await;

        let tmp = tempfile::tempdir().expect("tempdir");
        let wav_path = tmp.path().join("discarded-take.wav");
        std::fs::write(&wav_path, b"RIFF plaintext capture").expect("write wav");
        // Stage02 B1a: the discard shred runs under the artifact guard for
        // the canonical data dir; point the test state's data_dir at the
        // real temp dir holding the WAV so the guard canonicalizes.
        state.data_dir = tmp.path().to_path_buf();
        *state.current_recording.lock().unwrap() = Some(CurrentRecording {
            id: Uuid::new_v4().to_string(),
            wav_path: wav_path.clone(),
            started_at: Instant::now(),
            paused_at: None,
            accumulated_pause: std::time::Duration::ZERO,
        });
        *state.recording_active.lock().await = true;

        let taken = discard_cancelled_recording(&state).await.expect("teardown");
        assert!(taken.is_some(), "the stored slot was consumed");
        assert!(
            state.current_recording.lock().unwrap().is_none(),
            "slot cleared"
        );
        assert!(
            !*state.recording_active.lock().await,
            "shared capture flag released"
        );
        assert!(
            !wav_path.exists(),
            "discarded capture WAV shredded + unlinked"
        );
    }

    /// #6-LOW-11: `check_recording_audio_levels_inner` rejects trashed
    /// recordings and respects `ArtifactAccess::Capture` vs `Mutation`.
    #[test]
    fn check_recording_audio_levels_rejects_trashed_and_respects_guard() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let wav_path = tmp.path().join("levels.wav");
        {
            let spec = hound::WavSpec {
                channels: 1,
                sample_rate: 16000,
                bits_per_sample: 16,
                sample_format: hound::SampleFormat::Int,
            };
            let mut w = hound::WavWriter::create(&wav_path, spec).expect("wav");
            for _ in 0..160 {
                w.write_sample(1000i16).expect("sample");
            }
            w.finalize().expect("finalize");
        }
        let db = Arc::new(medical_db::Database::open_in_memory().expect("db"));
        let rec = Recording::new("levels.wav", wav_path);
        {
            let conn = db.conn().expect("conn");
            RecordingsRepo::insert(&conn, &rec).expect("insert");
        }

        // Active recording succeeds when guard is free.
        let levels = check_recording_audio_levels_inner(&db, tmp.path(), &rec.id)
            .expect("active recording levels");
        assert!(!levels.is_silent);

        // Mutation guard blocks concurrent audio level reads.
        {
            let _mut_guard =
                try_acquire_artifact_guard(tmp.path(), ArtifactAccess::Mutation).expect("guard");
            assert!(
                check_recording_audio_levels_inner(&db, tmp.path(), &rec.id).is_err(),
                "must not read audio while Mutation guard is held"
            );
        }

        // Trashed recording is rejected.
        {
            let conn = db.conn().expect("conn");
            RecordingsRepo::soft_delete(&conn, &rec.id).expect("soft delete");
        }
        assert!(
            check_recording_audio_levels_inner(&db, tmp.path(), &rec.id).is_err(),
            "trashed recording must be rejected"
        );
    }

    /// P2-19 regression: `take_capture_handle_for_stop` must return `Ok(None)`
    /// immediately and leave `recording_active == true` when a Translate-tab
    /// capture owns the shared capture slot.
    #[tokio::test]
    async fn take_capture_handle_for_stop_preserves_flag_during_translation_capture() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let (state, _rec_id) =
            crate::commands::generation::test_helpers::build_test_state_with_recording(
                medical_core::types::settings::AppConfig::default(),
                "test",
            )
            .await;
        *state.recording_active.lock().await = true;
        state.translation.lock().await.capture =
            crate::state::TranslationCaptureSlot::Active(crate::state::TranslationCapture {
                handle: SendCaptureHandle(None, None),
                wav_path: tmp.path().join("utterance.wav"),
                speaker: medical_translation::session::Speaker::Patient,
                started_at: Instant::now(),
                started_at_ms: chrono::Utc::now().timestamp_millis(),
            });

        let start = Instant::now();
        let taken = take_capture_handle_for_stop(&state)
            .await
            .expect("must not time out or error");
        assert!(
            taken.is_none(),
            "no medical capture handle should be returned while translation capture is live"
        );
        assert!(
            start.elapsed() < std::time::Duration::from_secs(2),
            "must return immediately instead of waiting out the 15 s startup window"
        );
        assert!(
            *state.recording_active.lock().await,
            "shared recording_active flag must remain true while translation capture is live"
        );

        // Also cover the `Starting` phase (device init in flight): medical stop
        // must still return immediately without waiting out the 15 s poll.
        state.translation.lock().await.capture = crate::state::TranslationCaptureSlot::Starting {
            speaker: medical_translation::session::Speaker::Provider,
            started_at_ms: chrono::Utc::now().timestamp_millis(),
            cancel_requested: false,
        };
        let start = Instant::now();
        let taken = take_capture_handle_for_stop(&state)
            .await
            .expect("must not time out during translation startup");
        assert!(taken.is_none());
        assert!(start.elapsed() < std::time::Duration::from_secs(2));
        assert!(*state.recording_active.lock().await);
    }

    /// P0-4 regression: `verify_and_finalize_local` must log `recording_id` and
    /// `io_error_kind`, never `%path.display()` (which can embed imported
    /// filenames containing PHI).
    #[test]
    fn verify_and_finalize_local_does_not_log_file_path() {
        let src = include_str!("audio.rs");
        let fn_start = src
            .find("pub(crate) fn verify_and_finalize_local(")
            .expect("verify_and_finalize_local present");
        let fn_end = src[fn_start..]
            .find("pub(crate) fn encrypt_stopped_recording(")
            .expect("next fn present");
        let body = &src[fn_start..fn_start + fn_end];
        assert!(
            !body.contains("path.display()"),
            "verify_and_finalize_local must not log path.display()"
        );
        assert!(
            body.contains("io_error_kind"),
            "verify_and_finalize_local must classify I/O error via phi_safe_log::io_error_kind"
        );
    }

    /// High #10-4 regression: `encrypt_stopped_recording` and
    /// `discard_cancelled_recording` must never log `path.display()` or raw
    /// `error = %e`, and `discard_cancelled_recording` must offload
    /// `shred_and_unlink` onto `spawn_blocking`.
    #[test]
    fn encrypt_and_discard_helpers_are_phi_safe_and_nonblocking() {
        let src = include_str!("audio.rs");

        let enc_start = src
            .find("pub(crate) fn encrypt_stopped_recording(")
            .expect("encrypt_stopped_recording present");
        let enc_end = src[enc_start..]
            .find("fn verdict_is_silent(")
            .expect("next fn present");
        let enc_body = &src[enc_start..enc_start + enc_end];
        assert!(
            !enc_body.contains("path.display()"),
            "encrypt_stopped_recording must not log path.display()"
        );
        assert!(
            !enc_body.contains("error = %e"),
            "encrypt_stopped_recording must not log raw error = %e"
        );

        let disc_start = src
            .find("async fn discard_cancelled_recording(")
            .expect("discard_cancelled_recording present");
        let disc_end = src[disc_start..]
            .find("pub fn pause_recording(")
            .expect("next fn present");
        let disc_body = &src[disc_start..disc_start + disc_end];
        assert!(
            !disc_body.contains("path.display()"),
            "discard_cancelled_recording must not log path.display()"
        );
        assert!(
            !disc_body.contains("error = %e"),
            "discard_cancelled_recording must not log raw error = %e"
        );
        assert!(
            disc_body.contains("spawn_blocking"),
            "discard_cancelled_recording must offload shred_and_unlink onto spawn_blocking"
        );
    }

    #[test]
    fn claim_recording_slot_rechecks_exit_committed_under_lock() {
        let _serial = medical_security::keychain::serial_test_lock();
        struct ClearQuittingGuard;
        impl Drop for ClearQuittingGuard {
            fn drop(&mut self) {
                crate::commands::restart::clear_quitting();
            }
        }
        let _clear = ClearQuittingGuard;
        crate::commands::restart::clear_quitting();

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio runtime");
        rt.block_on(async {
            let (state, _) =
                crate::commands::generation::test_helpers::build_test_state_with_recording(
                    medical_core::types::settings::AppConfig::default(),
                    "synthetic",
                )
                .await;
            let state = Arc::new(state);

            // Hold `recording_active` so `claim_recording_slot` blocks on the lock,
            // then mark quitting before releasing the lock. The re-check under the
            // lock must refuse and keep `recording_active == false`.
            let held = state.recording_active.lock().await;
            let state_for_claim = Arc::clone(&state);
            let claim = tokio::spawn(async move {
                claim_recording_slot(&state_for_claim, "A recording is already in progress").await
            });
            tokio::time::sleep(Duration::from_millis(25)).await;
            crate::commands::restart::mark_quitting();
            drop(held);

            let err = claim
                .await
                .expect("claim task joins")
                .expect_err("must refuse when exit_committed flips before lock acquisition");
            assert!(matches!(err, AppError::Audio { .. }), "got {err:?}");
            assert!(
                !*state.recording_active.lock().await,
                "refused claim must leave recording_active false"
            );
        });
    }

    #[test]
    fn stop_recording_uses_immediate_tx_and_start_offloads_recordings_dir() {
        let src = include_str!("audio.rs");
        let start_fn = src
            .split("pub async fn start_recording(")
            .nth(1)
            .and_then(|s| s.split("async fn take_capture_handle_for_stop").next())
            .expect("start_recording present");
        assert!(
            start_fn.contains("spawn_blocking(move || resolve_recordings_dir"),
            "start_recording must offload resolve_recordings_dir to spawn_blocking"
        );
        let stop_fn = src
            .split("pub async fn stop_recording(")
            .nth(1)
            .and_then(|s| s.split("pub(crate) fn verify_and_finalize_local(").next())
            .expect("stop_recording present");
        assert!(
            stop_fn.contains("medical_db::unchecked_transaction_immediate(&conn)"),
            "stop_recording must use unchecked_transaction_immediate"
        );
        assert!(
            !stop_fn.contains("execute_batch(\"BEGIN\")"),
            "stop_recording must not issue raw BEGIN/COMMIT batches"
        );
    }

    /// #29.1 regression: `stop_recording` keeps `recording_active = true`
    /// through `finish_and_store`, DB insert/reserve, and `publish_binding`,
    /// and unconditionally releases `recording_active` + `current_recording`
    /// even when `drop(wrapper)` fails (`JoinError`) or DB insert fails.
    #[test]
    fn stop_recording_keeps_slot_held_until_persisted_and_cleans_up_on_drop_error() {
        let _mock = crate::testutil::KeychainMockGuard::fixed_db_key([0xCCu8; 32]);
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio runtime");
        rt.block_on(async {
            use crate::commands::generation::test_helpers::MockCompletionProvider;
            use medical_core::types::settings::AppConfig;

            let provider = Arc::new(MockCompletionProvider::new("mock", "x", 1));
            let (mut state, _) =
                crate::commands::generation::test_helpers::build_test_state_with_provider(
                    AppConfig::default(),
                    "",
                    provider,
                )
                .await;

            let tmp = tempfile::tempdir().expect("tempdir");
            state.data_dir = tmp.path().to_path_buf();

            // 1. Happy path: `stop_recording_with_wrapper` persists the row +
            //    publishes the artifact binding and releases `recording_active`.
            let rec_id = Uuid::new_v4();
            let wav_path = tmp.path().join("stopped-take.wav");
            std::fs::write(&wav_path, b"RIFF fake wav payload").expect("write wav");
            *state.recording_active.lock().await = true;
            *state.current_recording.lock().unwrap() = Some(CurrentRecording {
                id: rec_id.to_string(),
                wav_path: wav_path.clone(),
                started_at: Instant::now(),
                paused_at: None,
                accumulated_pause: Duration::ZERO,
            });

            let res = stop_recording_with_wrapper(&state, SendCaptureHandle(None, None))
                .await
                .expect("stop succeeds");
            assert_eq!(res.recording_id, rec_id.to_string());
            assert!(!*state.recording_active.lock().await);
            assert!(state.current_recording.lock().unwrap().is_none());
            {
                let conn = state.db.conn().expect("conn");
                let row = RecordingsRepo::get_by_id(&conn, &rec_id).expect("row persisted");
                assert_eq!(row.id, rec_id);
                let art = AudioArtifactsRepo::state(&conn, &rec_id)
                    .expect("art state")
                    .expect("published artifact binding");
                assert!(!art.generation.is_empty());
                assert!(matches!(
                    art.lifecycle,
                    medical_db::audio_artifacts::AudioLifecycle::Pending
                        | medical_db::audio_artifacts::AudioLifecycle::Finalized
                ));
            }

            // 2. Simulated `spawn_blocking(drop(wrapper))` panic (`Err`):
            //    `current_recording` and `recording_active` MUST BOTH be cleared.
            *state.recording_active.lock().await = true;
            *state.current_recording.lock().unwrap() = Some(CurrentRecording {
                id: Uuid::new_v4().to_string(),
                wav_path: tmp.path().join("panicked-take.wav"),
                started_at: Instant::now(),
                paused_at: None,
                accumulated_pause: Duration::ZERO,
            });
            let slot_guard = RecordingSlotGuard::new(Arc::clone(&state.recording_active));
            let err = finalize_stopped_recording_after_drop(
                &state,
                None,
                Err(AppError::Other("Stop task panicked: boom".into())),
            )
            .await
            .expect_err("drop panic must propagate");
            slot_guard.release().await;
            assert!(err.to_string().contains("Stop task panicked"));
            assert!(
                state.current_recording.lock().unwrap().is_none(),
                "current_recording must be cleared on drop panic"
            );
            assert!(
                !*state.recording_active.lock().await,
                "recording_active must be released on drop panic"
            );

            // 3. Error during persistence (duplicate recording ID triggers DB insert
            //    error): `recording_active` must STILL be released cleanly.
            *state.recording_active.lock().await = true;
            *state.current_recording.lock().unwrap() = Some(CurrentRecording {
                id: rec_id.to_string(), // duplicate PK already inserted above
                wav_path: wav_path.clone(),
                started_at: Instant::now(),
                paused_at: None,
                accumulated_pause: Duration::ZERO,
            });
            assert!(
                stop_recording_with_wrapper(&state, SendCaptureHandle(None, None))
                    .await
                    .is_err(),
                "duplicate recording id must fail DB insert"
            );
            assert!(
                !*state.recording_active.lock().await,
                "recording_active must be released even when DB insert fails"
            );
            assert!(state.current_recording.lock().unwrap().is_none());

            // 4. Pin ordering in source: `state.recording_active` is NOT
            //    cleared inside `finalize_stopped_recording_after_drop` (stays
            //    held through `finish_and_store`, `RecordingsRepo::insert`, and
            //    `publish_binding`), and in `discard_cancelled_recording`
            //    `live_diar.cancel()` precedes `slot_guard.release().await`.
            let src = include_str!("audio.rs");
            let after_drop_body = src
                .split("async fn finalize_stopped_recording_after_drop(")
                .nth(1)
                .and_then(|s| s.split("pub(crate) fn verify_and_finalize_local(").next())
                .expect("finalize_stopped_recording_after_drop present");
            assert!(
                !after_drop_body.contains("state.recording_active"),
                "finalize_stopped_recording_after_drop must not release recording_active early"
            );
            let discard_body = src
                .split("async fn discard_cancelled_recording(")
                .nth(1)
                .and_then(|s| s.split("pub fn pause_recording(").next())
                .expect("discard_cancelled_recording present");
            let cancel_pos = discard_body
                .find("live_diar.cancel()")
                .expect("live_diar.cancel() present");
            let release_pos = discard_body
                .find("slot_guard.release().await")
                .expect("slot_guard.release().await present");
            assert!(
                cancel_pos < release_pos,
                "discard_cancelled_recording must cancel live_diarization BEFORE releasing recording_active"
            );
        });
    }

    /// #29.2 regression: when `ArtifactAccess::Mutation` is `Busy` (e.g., a
    /// backup snapshot or transcription holds `ArtifactAccess::Capture`),
    /// `discard_cancelled_recording` MUST bind and enqueue a qualified
    /// `pending_file_removals` cleanup intent so `orphaned_wav_sweep` skips
    /// the cancelled WAV and `pending_file_removals_sweep` deterministically
    /// shreds and unlinks it once the guard clears.
    #[tokio::test]
    async fn discard_cancelled_recording_enqueues_pending_removal_when_guard_busy() {
        use crate::commands::generation::test_helpers::MockCompletionProvider;
        use medical_core::types::settings::AppConfig;
        use medical_db::ContentSyncRepo;
        use medical_db::cleanup_intent::CleanupTarget;

        let provider = Arc::new(MockCompletionProvider::new("mock", "x", 1));
        let (mut state, _) =
            crate::commands::generation::test_helpers::build_test_state_with_provider(
                AppConfig::default(),
                "",
                provider,
            )
            .await;

        let tmp = tempfile::tempdir().expect("tempdir");
        let rec_dir = tmp.path().join("recordings");
        std::fs::create_dir_all(&rec_dir).expect("create recordings dir");
        let wav_path = rec_dir.join("cancelled-busy.wav");
        std::fs::write(&wav_path, b"RIFF cancelled plaintext PHI audio").expect("write wav");
        state.data_dir = tmp.path().to_path_buf();

        *state.current_recording.lock().unwrap() = Some(CurrentRecording {
            id: Uuid::new_v4().to_string(),
            wav_path: wav_path.clone(),
            started_at: Instant::now(),
            paused_at: None,
            accumulated_pause: Duration::ZERO,
        });
        *state.recording_active.lock().await = true;

        // Hold `ArtifactAccess::Capture` (like a running backup snapshot or
        // transcription) so `ArtifactAccess::Mutation` returns `Busy`.
        let capture_guard =
            try_acquire_artifact_guard(tmp.path(), ArtifactAccess::Capture).expect("capture guard");

        let taken = discard_cancelled_recording(&state)
            .await
            .expect("discard succeeds while guard is busy");
        assert!(taken.is_some());
        assert!(!*state.recording_active.lock().await);
        assert!(
            wav_path.exists(),
            "file must not be mutated while Capture guard is held"
        );

        // Verify a qualified File cleanup intent was persisted in `pending_file_removals`.
        {
            let conn = state.db.conn().expect("conn");
            let queue = ContentSyncRepo::get_pending_file_removals(&conn).expect("queue");
            assert_eq!(queue.len(), 1, "expected 1 queued removal intent");
            assert_eq!(queue[0].path, wav_path.to_string_lossy());
            assert!(
                matches!(queue[0].target, CleanupTarget::File(_)),
                "cancelled WAV intent must carry a qualified FileTarget proof, got {:?}",
                queue[0].target
            );
        }

        // Release `Capture` guard, backdate mtime >10m, and verify
        // `orphaned_wav_sweep` SKIPS the cancelled WAV (never encrypts/preserves it).
        drop(capture_guard);
        let old = std::time::SystemTime::now() - Duration::from_secs(3600);
        let file = std::fs::OpenOptions::new()
            .write(true)
            .open(&wav_path)
            .expect("open for mtime");
        file.set_modified(old).expect("backdate mtime");
        drop(file);

        crate::sweeps::orphaned_wav_sweep(&state.db, &rec_dir, tmp.path());
        assert!(
            !medical_security::file_crypto::is_encrypted(&wav_path),
            "orphaned_wav_sweep must skip cancelled WAVs queued in pending_file_removals"
        );

        // Now run `pending_file_removals_sweep`: it must deterministically shred
        // + unlink the cancelled WAV and ack the queue entry.
        {
            let conn = state.db.conn().expect("conn");
            crate::sweeps::pending_file_removals_sweep(&conn, tmp.path());
            let remaining = ContentSyncRepo::get_pending_file_removals(&conn).expect("queue");
            assert!(remaining.is_empty(), "cleanup intent must be acknowledged");
        }
        assert!(
            !wav_path.exists(),
            "pending_file_removals_sweep must shred and unlink the cancelled WAV"
        );
    }

    /// #29.4 regression: if slow device init (>15 s) finishes AFTER
    /// `take_capture_handle_for_stop` timed out (clearing `recording_active` /
    /// `current_recording`), AFTER another recording superseded the slot, or
    /// AFTER `exit_committed()` flipped, `publish_or_abort_started_capture`
    /// must refuse publication, shred the WAV, and leave any newer take's slot
    /// untouched.
    #[test]
    fn publish_or_abort_started_capture_refuses_stale_or_exiting_init_and_shreds_wav() {
        let _serial = medical_security::keychain::serial_test_lock();
        struct ClearQuittingGuard;
        impl Drop for ClearQuittingGuard {
            fn drop(&mut self) {
                crate::commands::restart::clear_quitting();
            }
        }
        let _clear = ClearQuittingGuard;
        crate::commands::restart::clear_quitting();

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio runtime");
        rt.block_on(async {
            use crate::commands::generation::test_helpers::MockCompletionProvider;
            use medical_core::types::settings::AppConfig;

            let provider = Arc::new(MockCompletionProvider::new("mock", "x", 1));
            let (mut state, _) =
                crate::commands::generation::test_helpers::build_test_state_with_provider(
                    AppConfig::default(),
                    "",
                    provider,
                )
                .await;
            let tmp = tempfile::tempdir().expect("tempdir");
            state.data_dir = tmp.path().to_path_buf();

            // Case 1: Timed-out start (`recording_active == false`,
            // `current_recording == None`) -> refuses publish and shreds WAV.
            let id_a = Uuid::new_v4().to_string();
            let wav_a = tmp.path().join("stale-start-a.wav");
            std::fs::write(&wav_a, b"RIFF stale take a").expect("write wav_a");
            let (_tx1, rx1) = std::sync::mpsc::channel::<Vec<f32>>();
            let err = publish_or_abort_started_capture(
                &state,
                &id_a,
                &wav_a,
                Ok((SendCaptureHandle(None, None), rx1, ())),
            )
            .await
            .expect_err("timed-out start must not publish");
            assert!(matches!(err, AppError::Audio { .. }));
            assert!(!wav_a.exists(), "aborted slow-init WAV must be shredded");
            assert!(!*state.recording_active.lock().await);
            assert!(state.capture_handle.lock().unwrap().0.is_none());

            // Case 2: Start A timed out AND Start B already claimed the slot ->
            // Start A aborts, shreds ONLY A's WAV, and leaves B untouched.
            let id_b = Uuid::new_v4().to_string();
            let wav_b = tmp.path().join("live-start-b.wav");
            std::fs::write(&wav_b, b"RIFF live take b").expect("write wav_b");
            *state.recording_active.lock().await = true;
            *state.current_recording.lock().unwrap() = Some(CurrentRecording {
                id: id_b.clone(),
                wav_path: wav_b.clone(),
                started_at: Instant::now(),
                paused_at: None,
                accumulated_pause: Duration::ZERO,
            });
            let wav_a2 = tmp.path().join("stale-start-a2.wav");
            std::fs::write(&wav_a2, b"RIFF stale take a2").expect("write wav_a2");
            let (_tx2, rx2) = std::sync::mpsc::channel::<Vec<f32>>();
            assert!(
                publish_or_abort_started_capture(
                    &state,
                    &id_a,
                    &wav_a2,
                    Ok((SendCaptureHandle(None, None), rx2, ())),
                )
                .await
                .is_err()
            );
            assert!(!wav_a2.exists(), "stale start A WAV must be shredded");
            assert!(wav_b.exists(), "newer take B WAV must remain intact");
            assert!(
                *state.recording_active.lock().await,
                "newer take B recording_active must remain true"
            );
            assert_eq!(
                state.current_recording.lock().unwrap().as_ref().unwrap().id,
                id_b
            );

            // Case 3: `exit_committed()` flipped while Start B still owned the
            // slot -> refuses publish, clears `current_recording` and
            // `recording_active`, and shreds B's WAV.
            crate::commands::restart::mark_quitting();
            let (_tx3, rx3) = std::sync::mpsc::channel::<Vec<f32>>();
            assert!(
                publish_or_abort_started_capture(
                    &state,
                    &id_b,
                    &wav_b,
                    Ok((SendCaptureHandle(None, None), rx3, ())),
                )
                .await
                .is_err()
            );
            assert!(!wav_b.exists(), "exiting start B WAV must be shredded");
            assert!(!*state.recording_active.lock().await);
            assert!(state.current_recording.lock().unwrap().is_none());

            // Case 4: Normal active owner with exit not committed -> publishes cleanly.
            crate::commands::restart::clear_quitting();
            let id_c = Uuid::new_v4().to_string();
            let wav_c = tmp.path().join("live-start-c.wav");
            std::fs::write(&wav_c, b"RIFF live take c").expect("write wav_c");
            *state.recording_active.lock().await = true;
            *state.current_recording.lock().unwrap() = Some(CurrentRecording {
                id: id_c.clone(),
                wav_path: wav_c.clone(),
                started_at: Instant::now(),
                paused_at: None,
                accumulated_pause: Duration::ZERO,
            });
            let (_tx4, rx4) = std::sync::mpsc::channel::<Vec<f32>>();
            assert!(
                publish_or_abort_started_capture(
                    &state,
                    &id_c,
                    &wav_c,
                    Ok((SendCaptureHandle(None, None), rx4, ())),
                )
                .await
                .is_ok()
            );
            assert!(wav_c.exists(), "published take C WAV must stay on disk");
            assert!(*state.recording_active.lock().await);
            assert_eq!(
                state.current_recording.lock().unwrap().as_ref().unwrap().id,
                id_c
            );
        });
    }

    /// Regression for #29.4 verifier findings:
    /// 1. `cleanup_stale_slot_if_inactive` (cancel's `None` arm) must NOT wipe
    ///    `current_recording` when a concurrent `start_recording` has claimed
    ///    `recording_active = true`, while still clearing stale slots when
    ///    `recording_active == false`.
    /// 2. `register_starting_recording` must refuse without clobbering `*active`
    ///    or `current_recording` if a newer capture already occupies the slot,
    ///    and must distinguish `!*active` (startup cancelled) from
    ///    `exit_committed()` (app restarting/quitting).
    #[test]
    fn pre_init_registration_and_cancel_none_guard_ownership_token() {
        let _serial = medical_security::keychain::serial_test_lock();
        struct ClearQuittingGuard;
        impl Drop for ClearQuittingGuard {
            fn drop(&mut self) {
                crate::commands::restart::clear_quitting();
            }
        }
        let _clear = ClearQuittingGuard;
        crate::commands::restart::clear_quitting();

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio runtime");
        rt.block_on(async {
            use crate::commands::generation::test_helpers::MockCompletionProvider;
            use medical_core::types::settings::AppConfig;

            let provider = Arc::new(MockCompletionProvider::new("mock", "x", 1));
            let (state, _) =
                crate::commands::generation::test_helpers::build_test_state_with_provider(
                    AppConfig::default(),
                    "",
                    provider,
                )
                .await;
            let tmp = tempfile::tempdir().expect("tempdir");

            // 1. Concurrent start owns `recording_active = true` + `current_recording = Some(B)`:
            //    `cleanup_stale_slot_if_inactive` MUST leave B intact.
            let id_b = Uuid::new_v4().to_string();
            let wav_b = tmp.path().join("b.wav");
            *state.recording_active.lock().await = true;
            *state.current_recording.lock().unwrap() = Some(CurrentRecording {
                id: id_b.clone(),
                wav_path: wav_b.clone(),
                started_at: Instant::now(),
                paused_at: None,
                accumulated_pause: Duration::ZERO,
            });
            assert!(
                !cleanup_stale_slot_if_inactive(&state)
                    .await
                    .expect("cleanup check"),
                "must not touch active recording slot"
            );
            assert_eq!(
                state.current_recording.lock().unwrap().as_ref().unwrap().id,
                id_b
            );
            assert!(*state.recording_active.lock().await);

            // 2. Stale Start A reaches `register_starting_recording` while Start B
            //    already occupies `current_recording`: MUST fail with startup-cancelled
            //    and MUST NOT overwrite B's token or clear `recording_active`.
            let id_a = Uuid::new_v4().to_string();
            let mut guard_a = RecordingSlotGuard::new(Arc::clone(&state.recording_active));
            let err = register_starting_recording(
                &state,
                id_a.clone(),
                tmp.path().join("a.wav"),
                &mut guard_a,
            )
            .await
            .expect_err("must refuse overwriting occupied current_recording");
            assert!(
                err.to_string().contains("cancelled"),
                "expected startup-cancelled message, got: {err}"
            );
            drop(guard_a);
            assert!(
                *state.recording_active.lock().await,
                "stale start A must not clear Start B's recording_active"
            );
            assert_eq!(
                state.current_recording.lock().unwrap().as_ref().unwrap().id,
                id_b,
                "stale start A must not overwrite Start B's ownership token"
            );

            // 3. When `recording_active == false` (timed out), `cleanup_stale_slot_if_inactive`
            //    clears stale `current_recording`, and `register_starting_recording`
            //    returns startup-cancelled (NOT restarting/quitting).
            *state.recording_active.lock().await = false;
            assert!(
                cleanup_stale_slot_if_inactive(&state)
                    .await
                    .expect("inactive cleanup"),
                "stale slot must be cleared when recording_active is false"
            );
            assert!(state.current_recording.lock().unwrap().is_none());

            let mut guard_timed_out = RecordingSlotGuard::new(Arc::clone(&state.recording_active));
            let err = register_starting_recording(
                &state,
                id_a.clone(),
                tmp.path().join("a2.wav"),
                &mut guard_timed_out,
            )
            .await
            .expect_err("must refuse when !*active");
            assert!(
                err.to_string().contains("cancelled") && !err.to_string().contains("restarting"),
                "timed-out start must report cancelled, not restarting/quitting; got: {err}"
            );

            // 4. When `exit_committed()` is true while slot is unoccupied,
            //    `register_starting_recording` clears `*active` and reports
            //    restarting/quitting.
            *state.recording_active.lock().await = true;
            crate::commands::restart::mark_quitting();
            let mut guard_exit = RecordingSlotGuard::new(Arc::clone(&state.recording_active));
            let err = register_starting_recording(
                &state,
                id_a,
                tmp.path().join("a3.wav"),
                &mut guard_exit,
            )
            .await
            .expect_err("must refuse when exit_committed");
            assert!(
                err.to_string().contains("restarting or quitting"),
                "expected restarting/quitting error, got: {err}"
            );
            assert!(!*state.recording_active.lock().await);
        });
    }

    /// #8.2 regression: `run_microphone_probe_with` uses `claim_probe_slot`
    /// (enforcing `exit_committed()`), bounds probe wait with a timeout,
    /// releases `recording_active` on future drop via ownership-checked
    /// `ProbeSlotGuard`, and isolates active probes from
    /// `take_capture_handle_for_stop`.
    #[test]
    fn run_microphone_probe_guards_slot_timeout_drop_exit_and_stop_isolation() {
        let _serial = medical_security::keychain::serial_test_lock();
        struct ClearQuittingGuard;
        impl Drop for ClearQuittingGuard {
            fn drop(&mut self) {
                crate::commands::restart::clear_quitting();
            }
        }
        let _clear = ClearQuittingGuard;
        crate::commands::restart::clear_quitting();

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio runtime");
        rt.block_on(async {
            use crate::commands::generation::test_helpers::MockCompletionProvider;
            use medical_core::types::settings::AppConfig;

            let provider = Arc::new(MockCompletionProvider::new("mock", "x", 1));
            let (state, _) =
                crate::commands::generation::test_helpers::build_test_state_with_provider(
                    AppConfig::default(),
                    "",
                    provider,
                )
                .await;
            let state = Arc::new(state);

            // 1. Refuses while exit_committed() is true without touching recording_active.
            crate::commands::restart::mark_quitting();
            let err = run_microphone_probe_with(&state, Duration::from_secs(1), || {
                unreachable!("must not spawn probe while quitting")
            })
            .await
            .expect_err("probe must refuse during app exit");
            assert!(err.to_string().contains("restarting or quitting"));
            assert!(!*state.recording_active.lock().await);
            assert!(!is_probe_active(&state));
            crate::commands::restart::clear_quitting();

            // 2. Bounded timeout fires cleanly on a wedged probe thread and
            //    releases recording_active + probe tracking.
            let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
            let err = run_microphone_probe_with(&state, Duration::from_millis(60), move || {
                let _ = release_rx.recv_timeout(Duration::from_secs(2));
                Ok(medical_audio::capture::DeviceProbe {
                    sample_rate: 16_000,
                    channels: 1,
                    samples: 1600,
                    peak: 0.1,
                    rms: 0.05,
                })
            })
            .await
            .expect_err("wedged probe must time out");
            assert!(err.to_string().contains("timed out"), "got: {err}");
            assert!(!*state.recording_active.lock().await);
            assert!(!is_probe_active(&state));
            let _ = release_tx.send(());

            // 3. While a probe is in flight:
            //    - `is_probe_active` is true and `recording_active` is true;
            //    - `take_capture_handle_for_stop` returns Ok(None) immediately
            //      WITHOUT clearing `recording_active`;
            //    - dropping the probe future mid-flight releases both flags.
            let (started_tx, started_rx) = tokio::sync::oneshot::channel::<()>();
            let (unblock_tx, unblock_rx) = std::sync::mpsc::channel::<()>();
            let state_for_probe = Arc::clone(&state);
            let probe_task = tokio::spawn(async move {
                run_microphone_probe_with(&state_for_probe, Duration::from_secs(5), move || {
                    let _ = started_tx.send(());
                    let _ = unblock_rx.recv_timeout(Duration::from_secs(2));
                    Ok(medical_audio::capture::DeviceProbe {
                        sample_rate: 16_000,
                        channels: 1,
                        samples: 1600,
                        peak: 0.2,
                        rms: 0.05,
                    })
                })
                .await
            });
            started_rx.await.expect("probe started");
            assert!(is_probe_active(&state));
            assert!(*state.recording_active.lock().await);

            let stop_start = Instant::now();
            let taken = take_capture_handle_for_stop(&state)
                .await
                .expect("stop during probe must not error");
            assert!(taken.is_none());
            assert!(stop_start.elapsed() < Duration::from_secs(2));
            assert!(
                *state.recording_active.lock().await,
                "stop during active probe must preserve recording_active"
            );

            // Abort/drop the probe task mid-flight: ProbeSlotGuard::drop must release slot.
            probe_task.abort();
            let _ = probe_task.await;
            tokio::task::yield_now().await;
            assert!(
                !*state.recording_active.lock().await,
                "dropped probe future must not leak recording_active"
            );
            assert!(!is_probe_active(&state));
            let _ = unblock_tx.send(());

            // 4. Ownership check: if a guard's probe token is no longer the active
            //    entry (e.g. a live recording now holds recording_active), releasing
            //    the stale guard MUST NOT clear recording_active.
            let stale_guard = claim_probe_slot(&state).await.expect("claim probe");
            {
                let key = probe_state_key(&state.recording_active);
                ACTIVE_PROBES
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&key);
            }
            // Simulate a live recording holding `recording_active == true`.
            *state.recording_active.lock().await = true;
            stale_guard.release().await;
            assert!(
                *state.recording_active.lock().await,
                "revoked ProbeSlotGuard must never clear recording_active under a live recording"
            );
            *state.recording_active.lock().await = false;
        });
    }

    /// #8.9 + #8.10 regressions: NaN/Inf float WAV samples sanitize cleanly in
    /// `compute_audio_levels` and `verdict_is_silent`, and production code in
    /// `audio.rs` never logs `wav_path.display()`.
    #[test]
    fn compute_audio_levels_and_verdict_sanitize_nan_and_logs_omit_wav_path_display() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let wav_path = tmp.path().join("nan_float.wav");
        {
            let spec = hound::WavSpec {
                channels: 1,
                sample_rate: 16_000,
                bits_per_sample: 32,
                sample_format: hound::SampleFormat::Float,
            };
            let mut w = hound::WavWriter::create(&wav_path, spec).expect("wav");
            w.write_sample(f32::NAN).unwrap();
            w.write_sample(f32::INFINITY).unwrap();
            w.write_sample(f32::NEG_INFINITY).unwrap();
            w.write_sample(0.0f32).unwrap();
            w.finalize().unwrap();
        }
        let levels = compute_audio_levels(&wav_path).expect("levels");
        assert!(levels.peak.is_finite() && levels.peak == 0.0);
        assert!(levels.rms.is_finite() && levels.rms == 0.0);
        assert!(
            levels.is_silent,
            "NaN-only float WAV must be classified as silent, not bypass rms < 0.001"
        );

        let nan_snap = CaptureHealthSnapshot {
            total_samples: 16_000,
            rms: f32::NAN,
            signal_secs: Some(5.0),
            ..Default::default()
        };
        assert!(
            verdict_is_silent(&nan_snap, 5.0),
            "NaN rms in snapshot must evaluate as silent"
        );

        // Production code (before `#[cfg(test)]`) must never call `wav_path.display()`.
        let src = include_str!("audio.rs");
        let prod = src
            .split("#[cfg(test)]")
            .next()
            .expect("production section of audio.rs");
        assert!(
            !prod.contains("wav_path.display()"),
            "HIPAA: audio.rs production code must never log wav_path.display()"
        );
    }
}
