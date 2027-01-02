use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;
use tokio::sync::{Mutex, RwLock};
use tokio_util::sync::CancellationToken;
use tracing::info;

use medical_ai_providers::ProviderRegistry;
use medical_ai_providers::http_client::RetryConfig;
use medical_ai_providers::lmstudio::LmStudioProvider;
use medical_ai_providers::ollama::OllamaProvider;
use medical_ai_providers::omlx::OmlxProvider;

use medical_core::types::RemoteEndpoint;
use medical_core::types::settings::AppConfig;
use medical_db::family_transition::TransitionSecretStore;

use medical_agents::orchestrator::AgentOrchestrator;
use medical_agents::tools::ToolRegistry;

use medical_audio::capture::{CaptureHandle, CaptureHealth};

use medical_db::Database;

use medical_security::key_storage::KeyStorage;

use medical_stt_providers::models as stt_models;

use medical_core::traits::SttProvider;

/// How often the whisper idle sweeper (spawned in [`AppState::initialize`])
/// checks the local STT provider's context cache.
pub const WHISPER_IDLE_SWEEP_INTERVAL: std::time::Duration = std::time::Duration::from_secs(5 * 60);
/// Whisper contexts unused for this long are evicted, freeing the resident
/// model weights (up to ~1.6 GB for large-v3-turbo). Sized to ride through
/// normal clinical gaps — back-to-back translate sessions and consecutive
/// dictations stay warm — while not pinning memory all day after one use.
pub const WHISPER_IDLE_AFTER: std::time::Duration = std::time::Duration::from_secs(30 * 60);

/// Errors that can be returned from `AppState::initialize()` to signal
/// special boot conditions to the caller.
#[derive(Debug)]
pub enum InitError {
    /// Encrypted DB exists and no keychain key was found (and no pending
    /// transition could recover it).
    DatabaseRecoveryNeeded { reason: String },
    /// Encryption is unavailable (keychain locked/denied/error, migration
    /// failure, or ambiguous plaintext DB) while patient data exists or on
    /// fresh install. The app must NOT silently fall back to plaintext.
    EncryptionUnavailable { reason: String },
    /// Another FerriScribe instance or exclusive maintenance operation owns
    /// the data directory.
    AlreadyHeld { reason: String },
    /// Any other initialization error (treated as fatal).
    Other(Box<dyn std::error::Error + Send + Sync>),
}

impl std::fmt::Display for InitError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            InitError::DatabaseRecoveryNeeded { reason } => {
                write!(f, "database recovery needed: {reason}")
            }
            InitError::EncryptionUnavailable { reason } => {
                write!(
                    f,
                    "database encryption is unavailable: {reason}. Patient data cannot be opened safely."
                )
            }
            InitError::AlreadyHeld { reason } => {
                write!(f, "data directory already in use: {reason}")
            }
            InitError::Other(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for InitError {}

impl From<std::io::Error> for InitError {
    fn from(e: std::io::Error) -> Self {
        InitError::Other(Box::new(e))
    }
}

impl From<medical_db::DbError> for InitError {
    fn from(e: medical_db::DbError) -> Self {
        InitError::Other(Box::new(e))
    }
}

impl From<medical_security::SecurityError> for InitError {
    fn from(e: medical_security::SecurityError) -> Self {
        InitError::Other(Box::new(e))
    }
}

impl From<medical_core::error::AppError> for InitError {
    fn from(e: medical_core::error::AppError) -> Self {
        InitError::Other(Box::new(e))
    }
}

/// Typed startup recovery category surfaced to the frontend recovery dialog.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RecoveryKind {
    /// Encrypted DB exists, keychain entry is absent (and no pending transition recovered it).
    MissingKey,
    /// Keychain locked/denied/unavailable, migration failed, or ambiguous plaintext state.
    EncryptionUnavailable,
    /// Another FerriScribe process or maintenance operation holds the data-dir lease.
    AlreadyHeld,
}

/// Typed recovery state payload returned by `get_database_recovery_info`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RecoveryInfo {
    pub kind: RecoveryKind,
    pub reason: String,
}

/// Holds the recovery reason and kind between boot and the frontend's mount.
///
/// Always registered with `app.manage(...)` (regardless of which init branch
/// fires) so `get_database_recovery_state` / `get_database_recovery_info` can
/// query it without depending on `AppState`.
#[derive(Default)]
pub struct RecoveryState(pub std::sync::Mutex<Option<RecoveryInfo>>);

impl RecoveryState {
    pub fn set_with_kind(&self, kind: RecoveryKind, reason: String) {
        if let Ok(mut guard) = self.0.lock() {
            *guard = Some(RecoveryInfo { kind, reason });
        }
    }

    pub fn get(&self) -> Option<String> {
        self.0
            .lock()
            .ok()
            .and_then(|g| g.as_ref().map(|i| i.reason.clone()))
    }

    pub fn get_info(&self) -> Option<RecoveryInfo> {
        self.0.lock().ok().and_then(|g| g.clone())
    }
}

/// Holds a fatal initialization error between boot and the frontend's mount.
///
/// Always registered with `app.manage(...)` (regardless of which init branch
/// fires) so the `get_fatal_error` command can query it without depending on
/// `AppState`. `Some(message)` means the frontend should render the fatal-error
/// dialog; `None` means normal boot (or recovery mode — see [`RecoveryState`]).
///
/// This exists so a non-recovery init failure (DB corruption, migration error,
/// I/O error) surfaces a usable dialog instead of panicking the process with no
/// UI — which under `panic = "abort"` (release profile) was a silent hard exit.
#[derive(Default)]
pub struct FatalErrorState(pub std::sync::Mutex<Option<String>>);

impl FatalErrorState {
    pub fn set(&self, message: String) {
        if let Ok(mut guard) = self.0.lock() {
            *guard = Some(message);
        }
    }

    pub fn get(&self) -> Option<String> {
        self.0.lock().ok().and_then(|g| g.clone())
    }
}

/// Holds whether FerriScribe booted into DB-free Maintenance Restore Mode
/// (via `--restore-mode` or one-shot `.enter-restore-mode` sentinel).
/// Always managed regardless of boot branch so `get_restore_mode_state` is
/// always callable.
#[derive(Default)]
pub struct RestoreModeState(pub std::sync::atomic::AtomicBool);

impl RestoreModeState {
    pub fn set(&self, active: bool) {
        self.0.store(active, std::sync::atomic::Ordering::SeqCst);
    }

    pub fn is_active(&self) -> bool {
        self.0.load(std::sync::atomic::Ordering::SeqCst)
    }
}

/// Wrapper to make `CaptureHandle` usable across threads.
///
/// `CaptureHandle` holds a `cpal::Stream`, which cpal marks `!Send` on every
/// platform as a defensive measure — the underlying audio APIs are actually
/// thread-safe on each of the three desktop platforms we target:
///
/// * **macOS (CoreAudio):** `AudioUnit*` APIs are documented as thread-safe
///   since 10.13; audio callbacks already run on a dedicated real-time thread
///   and `AudioOutputUnitStop` / `AudioUnitUninitialize` can be invoked from
///   any thread.
/// * **Windows (WASAPI):** `IAudioClient::Stop` and `Release` can be called
///   from any thread; the stream is stopped before any cross-thread drop.
/// * **Linux (ALSA):** `snd_pcm_drop` / `snd_pcm_close` are documented as safe
///   from any thread so long as the handle is only touched by one caller at a
///   time.
///
/// Our invariants:
/// * All access to `CaptureHandle`'s methods (`pause`/`resume`, `Drop`) is
///   serialised through `AppState::capture_handle` (a `std::sync::Mutex`),
///   so no two threads ever reach the inner FFI simultaneously.
/// * The handle is moved to a `tokio::task::spawn_blocking` worker before
///   being dropped, so the potentially-blocking drain-thread join never
///   happens on the async runtime's worker threads.
///
/// Given those, marking the wrapper `Send + Sync` is sound. If a future
/// refactor removes the mutex guard or introduces parallel access, revisit
/// this.
pub struct SendCaptureHandle(
    pub Option<CaptureHandle>,
    /// The capture's health accumulator, kept alongside the handle so
    /// `stop_recording` can read a final watchdog verdict after the drain
    /// thread joins. `Arc<CaptureHealth>` is genuinely Send/Sync — only
    /// the handle half needs the unsafe impl.
    pub Option<Arc<CaptureHealth>>,
);

// SAFETY: see the doc comment above. Access is serialised through the
// `AppState::capture_handle` Mutex; the underlying platform audio APIs are
// thread-safe on macOS/Windows/Linux; and the !Send marker on cpal::Stream
// is defensive rather than reflecting a real platform constraint.
unsafe impl Send for SendCaptureHandle {}
unsafe impl Sync for SendCaptureHandle {}

/// Tracks the currently active recording session.
///
/// Stored in `AppState::current_recording` so commands can look up the WAV
/// path and start time for the in-progress recording.
pub struct CurrentRecording {
    /// UUID of the recording row in the database.
    pub id: String,
    /// Path to the WAV file being written.
    pub wav_path: PathBuf,
    /// When the recording started (for elapsed-time display).
    pub started_at: Instant,
    /// When the recording was most recently paused, if currently paused.
    pub paused_at: Option<Instant>,
    /// Total time spent paused across all pause/resume cycles.
    pub accumulated_pause: std::time::Duration,
}

/// An in-flight Translate-tab utterance capture. Mirrors `CurrentRecording`
/// but writes to a throwaway WAV under the app data dir and never touches
/// the recordings DB — translation utterances are ephemeral, deleted as soon
/// as they have been transcribed.
pub struct TranslationCapture {
    /// The live capture stream. Wrapped in `SendCaptureHandle` for the same
    /// `!Send`-on-macOS reasons as `AppState::capture_handle`.
    pub handle: SendCaptureHandle,
    /// Path of the temp WAV being written.
    pub wav_path: PathBuf,
    /// Who is speaking for this utterance — determines the STT language hint
    /// and the translation direction.
    pub speaker: medical_translation::session::Speaker,
    /// When capture started (for a short-tap / duration safety check).
    pub started_at: Instant,
    /// Wall-clock epoch milliseconds when capture started (for webview-reload
    /// elapsed recovery and speech-capture entry timestamps).
    pub started_at_ms: i64,
}

/// A stopped Translate-tab utterance capture retained on disk ONLY for
/// retryable failures (`EndpointOffline`, missing AI model, or missing AI
/// provider). The microphone stream has already been dropped and
/// `AppState::recording_active` has been released (`false`), while `wav_path`
/// remains protected from sweeps by `AppState::active_translation_wav`.
pub struct StoppedTranslationCapture {
    /// Path of the stopped temp WAV awaiting retry or discard.
    pub wav_path: PathBuf,
    /// Who spoke this utterance.
    pub speaker: medical_translation::session::Speaker,
    /// Recorded capture duration in seconds at the moment the live mic stopped.
    pub capture_secs: f64,
    /// Wall-clock epoch milliseconds when capture started.
    pub started_at_ms: i64,
    /// Watchdog signal verdict captured when the live mic stopped.
    pub no_speech_signal: bool,
    /// First OS-level stream error observed during capture, if any.
    pub stream_error: Option<String>,
}

/// UI snapshot of [`TranslationCaptureSlot`] returned inside
/// `TranslationSessionSnapshot`.
#[derive(Debug, Clone, PartialEq)]
pub struct TranslationCaptureUiSnapshot {
    /// True ONLY while a live microphone stream is actively recording.
    pub capture_active: bool,
    pub capture_speaker: Option<medical_translation::session::Speaker>,
    pub capture_started_at_ms: Option<i64>,
    /// True when a stopped utterance WAV is retained on disk waiting for
    /// explicit Retry or Discard.
    pub pending_retry: bool,
    pub pending_retry_speaker: Option<medical_translation::session::Speaker>,
}

/// Lifecycle state of the Translate tab's utterance capture slot.
///
/// Separates live microphone ownership (`Starting`, `Active`, and the brief
/// mic-closing phase of `Processing`) from post-mic processing and retained
/// retry WAVs (`StoppedPendingRetry`) so a stopped utterance never holds
/// `recording_active = true`, never blocks quit/close/restart, never lies to
/// the tray or `ui_snapshot()`, and never collides with `audio.rs`.
#[derive(Default)]
pub enum TranslationCaptureSlot {
    #[default]
    Idle,
    /// `translation_capture_start` has claimed `recording_active` and is
    /// initializing the audio device on a dedicated thread.
    Starting {
        #[allow(dead_code)]
        speaker: medical_translation::session::Speaker,
        #[allow(dead_code)]
        started_at_ms: i64,
        cancel_requested: bool,
    },
    /// Live audio stream is capturing to [`TranslationCapture::wav_path`].
    /// Holds `recording_active = true`.
    Active(TranslationCapture),
    /// `translation_capture_stop` is stopping the mic (`mic_stopping == true`,
    /// brief) or running preflight/STT/LLM (`mic_stopping == false`,
    /// `recording_active == false`) over `wav_path`. `active_translation_wav`
    /// protects `wav_path` from sweeps; `cancel_requested` armed by cancel or
    /// shutdown forces shredding instead of transitioning to
    /// `StoppedPendingRetry`.
    Processing {
        #[allow(dead_code)]
        speaker: medical_translation::session::Speaker,
        wav_path: PathBuf,
        cancel_requested: bool,
        mic_stopping: bool,
    },
    /// Microphone stream is stopped (`recording_active == false`) and the
    /// utterance WAV is retained on disk for explicit Retry or Discard after a
    /// retryable error (`EndpointOffline`, missing AI model, or missing AI
    /// provider). Protected from sweeps by `active_translation_wav`.
    StoppedPendingRetry(StoppedTranslationCapture),
}

impl TranslationCaptureSlot {
    #[allow(dead_code)]
    pub fn is_idle(&self) -> bool {
        matches!(self, Self::Idle)
    }

    /// True ONLY when this slot currently owns `AppState::recording_active`
    /// (live microphone opening, capturing, or closing its cpal handle).
    /// `Processing { mic_stopping: false, .. }` and `StoppedPendingRetry` have
    /// already released `recording_active`.
    pub fn holds_recording_slot(&self) -> bool {
        matches!(
            self,
            Self::Starting { .. }
                | Self::Active(_)
                | Self::Processing {
                    mic_stopping: true,
                    ..
                }
        )
    }

    pub fn ui_snapshot(&self) -> TranslationCaptureUiSnapshot {
        match self {
            Self::Active(capture) => TranslationCaptureUiSnapshot {
                capture_active: true,
                capture_speaker: Some(capture.speaker.clone()),
                capture_started_at_ms: Some(capture.started_at_ms),
                pending_retry: false,
                pending_retry_speaker: None,
            },
            Self::StoppedPendingRetry(stopped) => TranslationCaptureUiSnapshot {
                capture_active: false,
                capture_speaker: None,
                capture_started_at_ms: None,
                pending_retry: true,
                pending_retry_speaker: Some(stopped.speaker.clone()),
            },
            Self::Idle | Self::Starting { .. } | Self::Processing { .. } => {
                TranslationCaptureUiSnapshot {
                    capture_active: false,
                    capture_speaker: None,
                    capture_started_at_ms: None,
                    pending_retry: false,
                    pending_retry_speaker: None,
                }
            }
        }
    }
}

/// State for the Translate tab: the ephemeral conversation session plus the
/// in-flight utterance capture, if any. Guarded by a tokio Mutex on
/// `AppState::translation`.
pub struct TranslationState {
    /// Active conversation session. `None` until the tab starts one; reset by
    /// `translation_start_session` / `translation_clear_session`.
    pub session: Option<medical_translation::session::TranslationSession>,
    /// The utterance capture currently starting or in progress.
    pub capture: TranslationCaptureSlot,
    /// Number of utterance pipelines currently in flight (from capture stop
    /// through WAV load/shred, STT, LLM, and history push — plus typed text
    /// translations). Backed by `Arc<AtomicUsize>` with an RAII `Drop` guard so
    /// panics or future cancellation can never wedge the session. While > 0,
    /// `translation_clear_session` and `translation_start_session` reject.
    pub in_flight: Arc<std::sync::atomic::AtomicUsize>,
    /// Last successful LLM activity for translation: `(provider_name, model,
    /// instant)`. Keyed by provider+model so switching `translation_model` or
    /// `ai_provider` immediately warms the newly selected model instead of
    /// reusing a stale debounce window.
    pub last_llm_activity: Option<(String, String, Instant)>,
}

impl Default for TranslationState {
    fn default() -> Self {
        Self {
            session: None,
            capture: TranslationCaptureSlot::Idle,
            in_flight: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            last_llm_activity: None,
        }
    }
}

impl TranslationState {
    /// Current count of in-flight utterance pipelines.
    pub fn in_flight_count(&self) -> usize {
        self.in_flight.load(std::sync::atomic::Ordering::SeqCst)
    }
}

/// Application state managed by Tauri and injected into every command via
/// `tauri::State<'_, AppState>`.
///
/// Created by [`AppState::initialize()`] during app startup in `lib.rs::run()`.
/// Holds the database, AI/STT providers, audio capture handle, RAG subsystem,
/// and the lazy-initialized sharing service. All fields are `Arc`-wrapped for
/// cheap cloning into async tasks.
///
/// # Lifetime
///
/// Latest not-yet-persisted editor edit, registered by the frontend at
/// edit time (`register_pending_edit`) and flushed by `restart_app`
/// before an update relaunch (U1). See `AppState::pending_edit`.
#[derive(Debug, Clone)]
pub struct PendingEdit {
    pub recording_id: String,
    pub field: String,
    pub value: String,
}

/// Briefly await any in-flight `purge_trash_now` operations up to `timeout`
/// before coordinated quit/close/restart proceeds (M2). Returns `true` when no
/// active purges remain, or `false` if at least one purge is still running
/// after `timeout` expires.
pub async fn wait_for_active_purges_bounded(
    state: &AppState,
    timeout: std::time::Duration,
) -> bool {
    use std::sync::atomic::Ordering;
    if state.active_purges.load(Ordering::SeqCst) == 0 {
        return true;
    }
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        // Register the waiter BEFORE re-checking the counter so a concurrent
        // drop cannot slip between load and await.
        let notified = state.purge_done_notify.notified();
        if state.active_purges.load(Ordering::SeqCst) == 0 {
            return true;
        }
        if tokio::time::timeout_at(deadline, notified).await.is_err() {
            return state.active_purges.load(Ordering::SeqCst) == 0;
        }
    }
}

/// Clear `pending_edit` if it references any of `purged_ids`.
///
/// Called immediately after permanent purge commits (`purge_trash_now`,
/// `retention_sweep_tick`) so purged PHI is not retained in RAM and
/// `ensure_safe_to_restart` cannot deadlock trying to flush an edit for a
/// permanently deleted recording. Returns `true` if a matching pending edit
/// was cleared.
pub async fn clear_pending_edit_for_purged(
    pending_edit: &Mutex<Option<PendingEdit>>,
    purged_ids: &[uuid::Uuid],
) -> bool {
    if purged_ids.is_empty() {
        return false;
    }
    let mut guard = pending_edit.lock().await;
    let matches = guard
        .as_ref()
        .and_then(|p| uuid::Uuid::parse_str(&p.recording_id).ok())
        .is_some_and(|id| purged_ids.contains(&id));
    if matches {
        *guard = None;
        tracing::info!("cleared pending_edit for purged recording");
        true
    } else {
        false
    }
}

/// Shared application state.
///
/// `AppState` lives for the duration of the Tauri app. Commands borrow it via
/// `tauri::State<'_, AppState>` which ties the borrow to the command's
/// execution. Don't move it out or store it beyond the command's lifetime.
///
/// # Recovery mode
///
/// When `initialize()` returns `InitError::DatabaseRecoveryNeeded`, `AppState`
/// is **not** registered with Tauri. Commands that depend on it will fail; the
/// frontend renders a recovery dialog instead.
pub struct AppState {
    /// SQLite database (optionally SQLCipher-encrypted). Shared across all
    /// commands and background tasks.
    pub db: Arc<Database>,
    /// Exclusive data-directory ownership lease (A/DB07, DB-safety plan
    /// 2026-11-05). Acquired by `run()` BEFORE this struct was built —
    /// before keychain lookup/creation, migration, or any sweep — and held
    /// for the whole process lifetime; dropped (released) only when the
    /// app state itself goes away. `pub(crate)` only so test-helper struct
    /// literals can satisfy it via [`state::test_data_dir_lease`];
    /// production construction goes through `AppState::initialize`.
    pub(crate) _data_dir_ownership: medical_db::ownership::DataDirLease,
    /// OS-keychain-backed API key store. Used for STT remote API keys and
    /// other secrets that shouldn't live in the settings JSON.
    pub keys: Arc<KeyStorage>,
    /// Root data directory (`~/{data}/rust-medical-assistant/`). Recordings,
    /// models, and config subdirectories live under here.
    pub data_dir: PathBuf,
    /// Serializes boot file recovery with the periodic retention tick and
    /// manual Purge Now on blocking workers.
    pub file_sweep_lock: Arc<std::sync::Mutex<()>>,
    /// Number of manual `purge_trash_now` operations currently in flight (M2).
    /// Coordinated quit, window close, and update restart briefly await this
    /// counter reaching 0 (via `purge_done_notify`) and refuse if still active
    /// so `_exit(0)` never fires mid-`shred_and_unlink` and `flush_pending_edit`
    /// cannot race a committing purge.
    pub active_purges: Arc<std::sync::atomic::AtomicUsize>,
    /// Notified whenever `active_purges` transitions to `0` (M2).
    pub purge_done_notify: Arc<tokio::sync::Notify>,
    /// Whether an audio recording is currently in progress. Checked-and-set
    /// atomically under the mutex to prevent concurrent recordings.
    pub recording_active: Arc<Mutex<bool>>,
    /// Latest not-yet-persisted editor edit (U1 coordinated shutdown).
    /// The frontend registers the edit here the moment it is made (before
    /// its 1 s debounce fires) and clears it once the save completes, so
    /// `restart_app` can flush the freshest clinical edit before an update
    /// relaunch. `None` when nothing is pending. Content is never logged
    /// (PHI) — only lengths.
    pub pending_edit: Arc<Mutex<Option<PendingEdit>>>,
    /// Backend edit-protocol coordinator (Stage15 E1b): sessions bound
    /// to the live app epoch + actual webview identity, the keyed
    /// immutable operation registry, per-target admission ordering and
    /// the cancellation-safe owned save/flush workers. The legacy
    /// `pending_edit` slot above keeps its exact semantics until the
    /// Stage16 frontend migration — the new protocol does not yet
    /// claim the old callers are protected.
    pub edit_coordinator: Arc<crate::edit_coordinator::EditCoordinator>,
    /// Registry of AI providers (Ollama, LM Studio). Commands resolve the
    /// active provider by name from this registry.
    pub ai_providers: Arc<Mutex<ProviderRegistry>>,
    /// Active STT provider. `None` if STT initialization failed at startup.
    /// The inner `Arc<dyn SttProvider>` is either a `LocalSttProvider`
    /// (whisper.cpp) or `RemoteSttProvider` depending on user settings.
    pub stt_providers: Arc<Mutex<Option<Arc<dyn SttProvider + Send + Sync>>>>,
    /// Monotonic STT snapshot revision. Accessed under cohere_settings_lock:
    /// settings/pairing changes invalidate delayed rebuild publication.
    pub stt_generation: Arc<std::sync::atomic::AtomicU64>,
    /// Monotonic AI snapshot revision. Accessed under cohere_settings_lock:
    /// AI settings, API key, and pairing changes invalidate stale AI rebuilds.
    pub ai_generation: Arc<std::sync::atomic::AtomicU64>,
    /// Agent orchestrator for chat and agent-driven commands. Holds the
    /// tool registry (RAG search) and all agent definitions.
    pub orchestrator: Arc<AgentOrchestrator>,
    /// Conversation-scoped document index for chat chart-review mode
    /// (`commands/chat_docs.rs`). `None` until the first oversized send;
    /// rebuilt when the document set changes; dropped by
    /// `chat_clear_documents`. In-memory only — never persisted or synced.
    pub chat_doc_index: Arc<tokio::sync::Mutex<Option<crate::commands::chat_docs::ChatDocIndex>>>,
    /// Active audio capture stream. Wrapped in `SendCaptureHandle` to satisfy
    /// `Send + Sync` bounds. Access serialized through the `std::sync::Mutex`.
    pub capture_handle: Arc<std::sync::Mutex<SendCaptureHandle>>,
    /// Metadata about the currently active recording session (ID, WAV path,
    /// start time). `None` when no recording is in progress.
    pub current_recording: Arc<std::sync::Mutex<Option<CurrentRecording>>>,
    /// Translate-tab state: the ephemeral conversation session and any
    /// in-flight utterance capture. Translation capture shares the
    /// `recording_active` flag with medical recordings so the two can never
    /// run concurrently.
    pub translation: Arc<Mutex<TranslationState>>,
    /// Currently live Translate-tab utterance WAV path (set before creation,
    /// cleared after shred) so boot and periodic `translation_wav_sweep` can
    /// shred every stale `utterance-*.wav` immediately while never racing an
    /// active capture on blocking threads.
    pub active_translation_wav: Arc<std::sync::Mutex<Option<PathBuf>>>,
    /// Lazily-initialized local OS text-to-speech provider (Translate tab's
    /// speak-aloud). `None` until the first successful `translation_speak`
    /// init; serialized with a tokio Mutex so `spawn_blocking(try_new)` never
    /// blocks an async worker or races double initialization.
    pub tts: Arc<Mutex<Option<Arc<medical_tts_providers::local_tts::LocalTtsProvider>>>>,
    /// Cancel tokens for in-flight pipelines, keyed by recording id. The
    /// pipeline inserts its own token on entry and removes it on exit;
    /// `cancel_pipeline` calls `.cancel()` to signal in-flight tasks and
    /// poll points to bail out.
    pub pipeline_cancels: Arc<std::sync::Mutex<HashMap<String, CancellationToken>>>,
    /// Recording ids with a generation command currently in flight (SOAP,
    /// referral, letter, synopsis, peer discussion) mapped to their live
    /// cancellation tokens. Insert-only under the mutex — a second generation
    /// for the same recording is rejected with a clear error instead of racing
    /// the first (interleaved progress events, last-writer-wins persist,
    /// cross-finalized training captures). `cancel_generation` calls `.cancel()`
    /// on the token to abort an in-flight run, and the RAII guard in
    /// `commands::generation::helpers` removes the key on every exit path.
    pub generation_locks: Arc<std::sync::Mutex<HashMap<String, CancellationToken>>>,
    /// Lazy-initialized sharing service. `None` until `start_sharing` is called.
    pub sharing: Arc<RwLock<Option<Arc<medical_sharing::SharingService>>>>,
    /// Serializes sharing start/stop across their whole bodies. The
    /// sharing-slot RwLock alone couldn't stop a Stop landing mid-start:
    /// the start hadn't registered yet, the Stop found an empty slot,
    /// returned Ok, and the start then finished installing a fully-running
    /// server the user believed they had stopped (and re-wrote the deleted
    /// auto-resume marker). Holds are long (multi-second start) — status
    /// polling still reads the RwLock and never takes this.
    pub sharing_lifecycle: Arc<tokio::sync::Mutex<()>>,
    /// Handle for the vocab CRUD HTTP API spawned alongside the sharing
    /// service (serve task + mobile job-forwarder detach). Held here
    /// (rather than in SharingService) because the API handlers need DB
    /// access that lives in the Tauri layer. On stop BOTH the serve task
    /// must be aborted AND `detach` called — see `VocabApiHandle`.
    pub vocab_api: RwLock<Option<crate::sharing_vocab_api::VocabApiHandle>>,
    // ── Typed provider handles for runtime endpoint updates ──────────────────
    /// Concrete Ollama provider reference; allows `set_endpoint` after startup.
    /// Wrapped in `RwLock` so `reinit_providers` / `download_model` can replace
    /// the Arc after a full reinit, keeping registry and typed handle in sync.
    pub ollama_provider: RwLock<Option<Arc<OllamaProvider>>>,
    /// Concrete LM Studio provider reference; allows `set_endpoint` after startup.
    pub lmstudio_provider: RwLock<Option<Arc<LmStudioProvider>>>,
    /// Typed oMLX handle for runtime endpoint updates (pairing/unpairing and
    /// office-server wiring call `set_endpoint` on it).
    pub omlx_provider: RwLock<Option<Arc<OmlxProvider>>>,
    /// Concrete RemoteSttProvider reference; `None` when STT mode is Local.
    pub remote_stt_provider:
        RwLock<Option<Arc<medical_stt_providers::remote_provider::RemoteSttProvider>>>,
    /// Concrete LocalSttProvider reference; `None` when STT mode is Remote.
    /// Exists so the idle-eviction sweeper spawned in [`Self::initialize`]
    /// can reach the whisper context cache without downcasting the trait
    /// object — `Arc`-wrapped so the sweeper task shares this exact slot.
    pub local_stt_provider:
        Arc<RwLock<Option<Arc<medical_stt_providers::local_provider::LocalSttProvider>>>>,
    /// Shared HTTP client for connection-test and pairing commands.
    /// Pooled per-host; reuse this instead of constructing a fresh
    /// `reqwest::Client` per call.
    pub http_client: Arc<reqwest::Client>,
    /// Mutex serializing content sync rounds (`run_sync`). Prevents
    /// concurrent pulls from racing on the cursor or interleaving merges.
    pub content_sync_lock: Arc<tokio::sync::Mutex<()>>,
    /// The active chat stream: a backend-generated monotonic ownership id
    /// (prevents a duplicate caller-supplied `stream_id` from clearing a
    /// superseding stream's slot), the caller's `stream_id` (matched by
    /// `chat_cancel_stream(Some(id))`), and its cancellation token. Starting a
    /// new stream cancels the previous worker; `chat_cancel_stream` cancels
    /// the current one. Uses `std::sync::Mutex` (never held across `.await`)
    /// so RAII `Drop` cleanup is synchronous and deterministic.
    pub chat_stream_cancel: Arc<std::sync::Mutex<Option<(u64, String, CancellationToken)>>>,
    /// Active `chat_with_agent` cancellation tokens keyed by a backend-generated
    /// monotonic id. Entries are removed on exit/drop via an RAII guard;
    /// `chat_cancel_stream(None)` and coordinated quit cancel every active run.
    pub chat_agent_cancels: Arc<std::sync::Mutex<HashMap<u64, CancellationToken>>>,
    /// Cancellation token for the active standalone Letter Writer generation
    /// (`generate_letter_from_document`). Also serves as the backend concurrency
    /// guard: `Some(token)` while a run is in flight (rejecting overlapping
    /// calls), cleared on every exit path via an RAII drop guard.
    pub letter_writer_cancel: Arc<std::sync::Mutex<Option<CancellationToken>>>,
    /// Cancellation token for the content sync SSE subscriber task.
    /// Replaced on each `subscribe_content_sync` call so re-subscribes
    /// don't leak eternal tasks.
    pub content_sse_cancel: Arc<std::sync::Mutex<Option<CancellationToken>>>,
    /// Cancellation tokens for the condition-chip and user-dictionary SSE
    /// subscriber tasks. Same swap-on-resubscribe discipline as
    /// [`Self::content_sse_cancel`]: the frontend (re)subscribes on every
    /// mount of ConditionChips, so a token-less task would leak forever.
    pub condition_sse_cancel: Arc<std::sync::Mutex<Option<CancellationToken>>>,
    pub dict_sse_cancel: Arc<std::sync::Mutex<Option<CancellationToken>>>,
    /// In-memory cache of paired-connection metadata (`sharing-paired.json`)
    /// and the sharing bearer token (OS keychain). Eliminates per-command disk
    /// reads and OS Keychain IPC on hot paths; invalidated atomically whenever
    /// pairing metadata or the bearer token is saved, rolled back, or cleared.
    pub pairing_cache: Arc<PairingCache>,
    /// Phase P4 background live streaming diarization worker + bounded
    /// precomputed result cache (medical recordings only — never Translate tab).
    pub live_diarization: Arc<crate::live_diarization::LiveDiarizationManager>,
}

/// Process-wide invalidation epoch for [`PairingCache`]. Any mutation to
/// `sharing-paired.json` or `KEYCHAIN_SHARING_BEARER_ACCOUNT` calls
/// [`invalidate_pairing_cache`], ensuring even code paths that do not hold
/// `&AppState` cannot leave a stale entry cached.
static PAIRING_CACHE_EPOCH: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Invalidate every [`PairingCache`] instance and clear the resolved
/// [`RemoteEndpoint`] URL cache. Must be called whenever pairing metadata or
/// the sharing bearer token is written, updated, rolled back, or deleted.
pub fn invalidate_pairing_cache() {
    PAIRING_CACHE_EPOCH.fetch_add(1, std::sync::atomic::Ordering::Release);
    RemoteEndpoint::clear_resolve_cache();
}

/// Cached entry paired with the [`PAIRING_CACHE_EPOCH`] observed before the
/// backing read started.
struct EpochSlot<T> {
    epoch: u64,
    value: Option<T>,
}

/// Per-`AppState` cache for `PairedConnection` (disk) and the sharing bearer
/// token (OS keychain).
///
/// The bearer token is stored in [`zeroize::Zeroizing`] so invalidation or
/// drop scrubs the secret bytes from RAM.
#[derive(Default)]
pub struct PairingCache {
    paired: std::sync::RwLock<Option<EpochSlot<crate::commands::sharing::PairedConnection>>>,
    bearer: std::sync::RwLock<Option<EpochSlot<medical_security::Zeroizing<String>>>>,
    #[cfg(test)]
    paired_misses: std::sync::atomic::AtomicUsize,
    #[cfg(test)]
    bearer_misses: std::sync::atomic::AtomicUsize,
}

impl PairingCache {
    #[allow(dead_code)]
    pub fn new() -> Self {
        Self::default()
    }

    /// Pre-seed the cache from values loaded at startup under `epoch` (read
    /// before the backing disk/keychain reads started), avoiding a redundant
    /// disk + OS Keychain hit on the first post-boot async command.
    #[allow(dead_code)]
    pub fn from_initial(
        epoch: u64,
        paired: Option<crate::commands::sharing::PairedConnection>,
        bearer: Option<String>,
    ) -> Self {
        let is_paired = paired.is_some();
        Self::from_initial_checked::<(), ()>(epoch, Ok(paired), is_paired.then_some(Ok(bearer)))
    }

    /// Checked variant of [`Self::from_initial`] that never caches transient
    /// disk or OS Keychain read errors (`Err(_)` leaves the slot unpopulated so
    /// subsequent calls retry automatically once unlocked/available).
    pub(crate) fn from_initial_checked<E1, E2>(
        epoch: u64,
        paired: Result<Option<crate::commands::sharing::PairedConnection>, E1>,
        bearer: Option<Result<Option<String>, E2>>,
    ) -> Self {
        Self {
            paired: std::sync::RwLock::new(paired.ok().map(|value| EpochSlot { epoch, value })),
            bearer: std::sync::RwLock::new(bearer.and_then(|res| {
                res.ok().map(|value| EpochSlot {
                    epoch,
                    value: value.map(medical_security::Zeroizing::new),
                })
            })),
            #[cfg(test)]
            paired_misses: std::sync::atomic::AtomicUsize::new(0),
            #[cfg(test)]
            bearer_misses: std::sync::atomic::AtomicUsize::new(0),
        }
    }

    #[cfg(test)]
    pub(crate) fn paired_miss_count(&self) -> usize {
        self.paired_misses.load(std::sync::atomic::Ordering::SeqCst)
    }

    #[cfg(test)]
    pub(crate) fn bearer_miss_count(&self) -> usize {
        self.bearer_misses.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Immediately drop any cached pairing metadata and zeroize the cached
    /// bearer token, and advance the global invalidation epoch.
    pub fn invalidate(&self) {
        invalidate_pairing_cache();
        if let Ok(mut guard) = self.paired.write() {
            *guard = None;
        }
        if let Ok(mut guard) = self.bearer.write() {
            *guard = None;
        }
    }

    /// Return the cached [`PairedConnection`], loading from disk via
    /// `spawn_blocking` only on a cache miss or after invalidation.
    ///
    /// Genuinely absent metadata (`Ok(None)`) is cached; transient I/O or
    /// `spawn_blocking` errors (`Err(_)`) are NEVER cached so the next call
    /// retries automatically once the filesystem recovers.
    pub async fn load_paired_connection(
        &self,
    ) -> Option<crate::commands::sharing::PairedConnection> {
        let current_epoch = PAIRING_CACHE_EPOCH.load(std::sync::atomic::Ordering::Acquire);
        if let Ok(guard) = self.paired.read()
            && let Some(slot) = guard.as_ref()
            && slot.epoch == current_epoch
        {
            return slot.value.clone();
        }
        #[cfg(test)]
        self.paired_misses
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let loaded = match load_paired_connection_offload_checked().await {
            Ok(val) => val,
            Err(reason) => {
                tracing::warn!(
                    reason = %reason,
                    "PairingCache: transient error reading paired connection; not caching negative result"
                );
                return None;
            }
        };
        // Only publish if no invalidation raced with our blocking load.
        if PAIRING_CACHE_EPOCH.load(std::sync::atomic::Ordering::Acquire) == current_epoch
            && let Ok(mut guard) = self.paired.write()
        {
            *guard = Some(EpochSlot {
                epoch: current_epoch,
                value: loaded.clone(),
            });
        }
        loaded
    }

    /// Return the cached sharing bearer token, reading the OS keychain via
    /// `spawn_blocking` only on a cache miss or after invalidation.
    ///
    /// Genuinely absent entries (`Ok(None)`) are cached; transient OS Keychain
    /// lock/access errors or `spawn_blocking` failures (`Err(_)`) are NEVER
    /// cached so the next call succeeds automatically once the keychain unlocks.
    pub async fn load_sharing_bearer(&self) -> Option<String> {
        let current_epoch = PAIRING_CACHE_EPOCH.load(std::sync::atomic::Ordering::Acquire);
        if let Ok(guard) = self.bearer.read()
            && let Some(slot) = guard.as_ref()
            && slot.epoch == current_epoch
        {
            return slot.value.as_ref().map(|z| z.as_str().to_string());
        }
        #[cfg(test)]
        self.bearer_misses
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let loaded = match load_sharing_bearer_offload_checked().await {
            Ok(val) => val,
            Err(reason) => {
                tracing::warn!(
                    reason = %reason,
                    "PairingCache: transient error reading sharing bearer; not caching negative result"
                );
                return None;
            }
        };
        if PAIRING_CACHE_EPOCH.load(std::sync::atomic::Ordering::Acquire) == current_epoch
            && let Ok(mut guard) = self.bearer.write()
        {
            *guard = Some(EpochSlot {
                epoch: current_epoch,
                value: loaded
                    .as_ref()
                    .map(|s| medical_security::Zeroizing::new(s.clone())),
            });
        }
        loaded
    }
}

// ──────────────────────────────────────────────────────────────────────────────
// Paired-endpoint helpers — read the on-disk pairing metadata and keychain
// ──────────────────────────────────────────────────────────────────────────────

/// Checked variant of [`load_paired_connection`] distinguishing genuinely
/// absent/unpaired metadata (`Ok(None)`) from transient filesystem I/O errors
/// (`Err(_)`).
fn load_paired_connection_checked()
-> Result<Option<crate::commands::sharing::PairedConnection>, String> {
    // Test seam: under `cfg(test)` the sharing module's per-process
    // tempdir replaces the real app-data dir (the same seam
    // `commands::sharing::app_data_dir` uses), so tests never read the
    // developer's real pairing metadata. Production path is unchanged.
    #[cfg(test)]
    if let Some(dir) = crate::commands::sharing::test_app_data_dir() {
        return read_paired_connection_file_checked(&dir.join("sharing-paired.json"))
            .map_err(|e| format!("io:{:?}", e.kind()));
    }
    let Some(data_dir) = dirs::data_dir() else {
        return Ok(None);
    };
    let path = data_dir
        .join("rust-medical-assistant")
        .join("sharing-paired.json");
    read_paired_connection_file_checked(&path).map_err(|e| format!("io:{:?}", e.kind()))
}

/// Load the persisted `PairedConnection` from disk (non-secret endpoint metadata).
/// Returns `None` if this machine has never paired with an office server or the
/// file can't be read.
pub fn load_paired_connection() -> Option<crate::commands::sharing::PairedConnection> {
    load_paired_connection_checked().ok().flatten()
}

/// Body of [`load_paired_connection_checked`] against an explicit path, so the
/// test seam and the production path share one implementation.
fn read_paired_connection_file_checked(
    path: &std::path::Path,
) -> std::io::Result<Option<crate::commands::sharing::PairedConnection>> {
    let json = match std::fs::read_to_string(path) {
        Ok(json) => json,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    match serde_json::from_str(&json) {
        Ok(conn) => Ok(Some(conn)),
        Err(e) => {
            tracing::warn!(error = %e, "Failed to parse paired-connection JSON; treating as not paired");
            Ok(None)
        }
    }
}

/// Load the persisted office-server config from disk. Returns `None` if this
/// machine has never run as an office server (or the file is unreadable /
/// malformed). Used by the app-startup auto-resume hook in `lib.rs::run`.
pub fn load_server_config() -> Option<crate::commands::sharing::ServerConfig> {
    let path = dirs::data_dir()?
        .join("rust-medical-assistant")
        .join("sharing-server.json");
    if !path.exists() {
        return None;
    }
    let json = std::fs::read_to_string(&path).ok()?;
    match serde_json::from_str(&json) {
        Ok(cfg) => Some(cfg),
        Err(e) => {
            tracing::warn!(error = %e, "Failed to parse server-config JSON; using defaults");
            None
        }
    }
}

/// Checked variant of [`load_sharing_bearer`] distinguishing genuinely absent
/// keychain entries (`Ok(None)`) from transient keychain lock/access errors
/// (`Err(_)`).
fn load_sharing_bearer_checked() -> Result<Option<String>, medical_security::keychain::KeychainError>
{
    // Routed through the security crate's provider seam (same routing as
    // the DB key): tests install a string-secret mock, and a test-harness
    // process with no provider fails fast via the sentinel instead of
    // touching — or prompting — the real OS keychain.
    medical_security::keychain::get_string_secret(
        medical_security::keychain::KEYCHAIN_SHARING_BEARER_ACCOUNT,
    )
}

/// Load the bearer token stored in the OS keychain after pairing.
/// Returns `None` if not paired or the keychain entry is absent.
pub fn load_sharing_bearer() -> Option<String> {
    load_sharing_bearer_checked().ok().flatten()
}

// ──────────────────────────────────────────────────────────────────────────────
// Blocking-safe (async) variants for hot async paths
// ──────────────────────────────────────────────────────────────────────────────
//
// Keychain reads can block for hundreds of ms (and a Security-framework
// prompt would freeze the worker for the prompt's lifetime), so async
// command bodies on hot paths — every transcription on a paired machine,
// the vocab/dict/conditions/template lists, content-sync target gating —
// must use these instead of calling the sync fns directly on the Tokio
// worker. Sync fns remain for genuinely blocking contexts
// (spawn_blocking closures, e.g. content_sync_target_parts).

async fn load_paired_connection_offload_checked()
-> Result<Option<crate::commands::sharing::PairedConnection>, String> {
    tokio::task::spawn_blocking(load_paired_connection_checked)
        .await
        .map_err(|_| "spawn_blocking_failed".to_string())?
}

async fn load_sharing_bearer_offload_checked() -> Result<Option<String>, String> {
    tokio::task::spawn_blocking(load_sharing_bearer_checked)
        .await
        .map_err(|_| "spawn_blocking_failed".to_string())?
        .map_err(|_| "keychain_access_error".to_string())
}

/// [`load_paired_connection`] on a blocking worker (file read).
pub async fn load_paired_connection_offload() -> Option<crate::commands::sharing::PairedConnection>
{
    load_paired_connection_offload_checked()
        .await
        .ok()
        .flatten()
}

/// [`load_sharing_bearer`] on a blocking worker (keychain read).
pub async fn load_sharing_bearer_offload() -> Option<String> {
    load_sharing_bearer_offload_checked().await.ok().flatten()
}

// ──────────────────────────────────────────────────────────────────────────────

/// The return type of `init_ai_providers`, bundling the registry with typed
/// Arc handles so callers can update endpoints after startup.
pub struct AiProviderHandles {
    pub registry: ProviderRegistry,
    pub ollama: Option<Arc<OllamaProvider>>,
    pub lmstudio: Option<Arc<LmStudioProvider>>,
    pub omlx: Option<Arc<OmlxProvider>>,
}

/// Register all supported AI providers (LM Studio + Ollama + oMLX).
///
/// `config` supplies host/port; `ollama_ep` / `lmstudio_ep` / `omlx_ep`
/// override with a `RemoteEndpoint` for LAN/Tailscale resolution when this
/// machine is a paired client. Pass `None` for local-only (default) mode.
pub fn init_ai_providers(
    config: &AppConfig,
    keys: Option<&KeyStorage>,
    ollama_ep: Option<RemoteEndpoint>,
    lmstudio_ep: Option<RemoteEndpoint>,
    omlx_ep: Option<RemoteEndpoint>,
) -> AiProviderHandles {
    let mut registry = ProviderRegistry::new();
    let policy = RetryConfig::from_app_config(config);
    let mut ollama_handle: Option<Arc<OllamaProvider>> = None;
    let mut lmstudio_handle: Option<Arc<LmStudioProvider>> = None;
    let mut omlx_handle: Option<Arc<OmlxProvider>> = None;

    // Pairing-owned endpoints carry their own bearer; local/custom endpoints
    // (`ep.is_none()`) fall back to the provider's keychain API key slot so
    // custom authenticated LLM servers work out of the box.
    let resolve_bearer = |ep: &Option<RemoteEndpoint>, slot: &str| -> Option<String> {
        match ep {
            Some(ep) => ep.bearer.clone().filter(|b| !b.is_empty()),
            None => keys
                .and_then(|ks| ks.get_key(slot).ok().flatten())
                .filter(|b| !b.is_empty()),
        }
    };

    // Ollama — always available (local, no key needed).
    // Builder failures are logged and the provider skipped rather than
    // crashing startup, so a weird system HTTP config doesn't brick the app.
    let ollama_host = if config.ollama_host.is_empty() {
        "localhost"
    } else {
        &config.ollama_host
    };
    let ollama_url = medical_core::types::http_url(ollama_host, config.ollama_port);
    let ollama_bearer = resolve_bearer(&ollama_ep, "ollama_api_key");
    let ollama_has_bearer = ollama_bearer.is_some();
    match OllamaProvider::new_with_endpoint(
        Some(&ollama_url),
        config.allow_public_endpoint,
        ollama_bearer,
        policy.clone(),
        ollama_ep,
    ) {
        Ok(p) => {
            // Captured at construction — a settings toggle only takes effect
            // after reinit_providers rebuilds the registry.
            p.set_thinking_disabled(config.ollama_disable_thinking);
            info!(
                url = %ollama_url,
                has_bearer = ollama_has_bearer,
                "Registering Ollama provider"
            );
            let arc = Arc::new(p);
            registry.register(Arc::clone(&arc) as Arc<dyn medical_core::traits::AiProvider>);
            ollama_handle = Some(arc);
        }
        Err(e) => {
            tracing::error!(error = %e, url = %ollama_url, "Failed to build Ollama provider; skipping")
        }
    }

    // LM Studio — always available (local or remote, no key needed)
    let lmstudio_host = if config.lmstudio_host.is_empty() {
        "localhost"
    } else {
        &config.lmstudio_host
    };
    let lmstudio_url = medical_core::types::http_url(lmstudio_host, config.lmstudio_port);
    let lmstudio_bearer = resolve_bearer(&lmstudio_ep, "lmstudio_api_key");
    let lmstudio_has_bearer = lmstudio_bearer.is_some();
    match LmStudioProvider::new_with_endpoint(
        Some(&lmstudio_url),
        config.allow_public_endpoint,
        lmstudio_bearer,
        policy.clone(),
        lmstudio_ep,
    ) {
        Ok(p) => {
            // Captured at construction — a settings toggle only takes effect
            // after reinit_providers rebuilds the registry.
            p.set_thinking_disabled(config.lmstudio_disable_thinking);
            info!(
                url = %lmstudio_url,
                has_bearer = lmstudio_has_bearer,
                "Registering LM Studio provider"
            );
            let arc = Arc::new(p);
            registry.register(Arc::clone(&arc) as Arc<dyn medical_core::traits::AiProvider>);
            lmstudio_handle = Some(arc);
        }
        Err(e) => {
            tracing::error!(error = %e, url = %lmstudio_url, "Failed to build LM Studio provider; skipping")
        }
    }

    // oMLX — always available (local or remote, no key needed). Wired into
    // the office-sharing proxy layer alongside Ollama and LM Studio.
    let omlx_host = if config.omlx_host.is_empty() {
        "localhost"
    } else {
        &config.omlx_host
    };
    let omlx_url = medical_core::types::http_url(omlx_host, config.omlx_port);
    let omlx_bearer = resolve_bearer(&omlx_ep, "omlx_api_key");
    let omlx_has_bearer = omlx_bearer.is_some();
    match OmlxProvider::new_with_endpoint(
        Some(&omlx_url),
        config.allow_public_endpoint,
        omlx_bearer,
        policy,
        omlx_ep,
    ) {
        Ok(p) => {
            // Captured at construction — a settings toggle only takes effect
            // after reinit_providers rebuilds the registry.
            p.set_thinking_disabled(config.omlx_disable_thinking);
            info!(
                url = %omlx_url,
                has_bearer = omlx_has_bearer,
                "Registering oMLX provider"
            );
            let arc = Arc::new(p);
            registry.register(Arc::clone(&arc) as Arc<dyn medical_core::traits::AiProvider>);
            omlx_handle = Some(arc);
        }
        Err(e) => {
            tracing::error!(error = %e, url = %omlx_url, "Failed to build oMLX provider; skipping")
        }
    }

    info!("AI providers available: {:?}", registry.list_available());
    AiProviderHandles {
        registry,
        ollama: ollama_handle,
        lmstudio: lmstudio_handle,
        omlx: omlx_handle,
    }
}

/// The return type of `init_stt_providers_with_config`, bundling the trait
/// object with typed Arc handles for runtime updates.
pub struct SttProviderHandles {
    pub provider: Option<Arc<dyn SttProvider + Send + Sync>>,
    /// Non-`None` only when `stt_mode` is `Remote`; enables `set_endpoint`.
    pub remote: Option<Arc<medical_stt_providers::remote_provider::RemoteSttProvider>>,
    /// Non-`None` only when `stt_mode` is `Local`; enables the idle-eviction
    /// sweeper (see [`AppState::initialize`]) to reach the whisper context
    /// cache without downcasting the trait object.
    pub local: Option<Arc<medical_stt_providers::local_provider::LocalSttProvider>>,
}

/// Create the STT provider based on the user's chosen mode.
///
/// `whisper_ep` overrides the remote STT server address with a `RemoteEndpoint`
/// for LAN/Tailscale resolution. Pass `None` for local-only or static-address mode.
/// The engine a remote provider asks for, given where it is pointed.
///
/// The saved `stt_remote_engine` is a choice made for the PAIRED office
/// server, and applies only while the provider follows that server
/// (`paired_whisper` is `Some` exactly then). A custom server's engine is
/// unknown and must not inherit it — nor may a local upstream, which runs
/// this machine's own engine.
///
/// Every place a remote provider is pointed somewhere — construction, and
/// the routing Office Sharing restores when it stops — goes through here, so
/// the preference can never outlive the endpoint it belongs to.
pub fn remote_engine_preference(
    config: &medical_core::types::settings::AppConfig,
    paired_whisper: Option<&medical_core::types::RemoteEndpoint>,
) -> Option<medical_core::types::settings::LocalSttEngine> {
    paired_whisper.and(config.stt_remote_engine)
}

/// Create the STT provider based on the user's chosen mode, reusing an
/// already-open [`KeyStorage`] when supplied instead of re-opening the
/// keystore from disk.
///
/// `whisper_ep` overrides the remote STT server address with a `RemoteEndpoint`
/// for LAN/Tailscale resolution. Pass `None` for local-only or static-address mode.
pub fn init_stt_providers_with_keys(
    data_dir: &std::path::Path,
    config: &medical_core::types::settings::AppConfig,
    keys: Option<&KeyStorage>,
    whisper_ep: Option<RemoteEndpoint>,
) -> SttProviderHandles {
    let seg_path = stt_models::pyannote_model_path(data_dir, "segmentation-3.0.onnx");
    let emb_path = stt_models::pyannote_model_path(data_dir, "wespeaker_en_voxceleb_CAM++.onnx");

    match config.stt_mode {
        medical_core::types::settings::SttMode::Local => {
            if config.local_stt_engine == medical_core::types::settings::LocalSttEngine::Cohere {
                return SttProviderHandles {
                    provider: Some(Arc::new(
                        medical_stt_providers::CohereLocalSttProvider::new(
                            data_dir.to_path_buf(),
                            config.cohere_model.clone(),
                            seg_path,
                            emb_path,
                        ),
                    )),
                    remote: None,
                    local: None,
                };
            }
            let whisper_filename = stt_models::whisper_model_filename(&config.whisper_model)
                .unwrap_or("ggml-large-v3-turbo.bin");
            let whisper_path = stt_models::whisper_model_path(data_dir, whisper_filename);
            info!(
                whisper = %whisper_path.display(),
                segmentation = %seg_path.display(),
                embedding = %emb_path.display(),
                "Initializing local STT provider"
            );
            let local = Arc::new(
                medical_stt_providers::local_provider::LocalSttProvider::new(
                    whisper_path,
                    seg_path,
                    emb_path,
                ),
            );
            SttProviderHandles {
                provider: Some(Arc::clone(&local) as Arc<dyn SttProvider + Send + Sync>),
                remote: None,
                local: Some(local),
            }
        }
        medical_core::types::settings::SttMode::Remote => {
            // Bearer from the whisper endpoint (if set) overrides the keychain api_key.
            // Lazy lookup on the supplied `KeyStorage` avoids touching the keystore
            // when the paired endpoint already supplies a bearer, and never opens a
            // fresh `KeyStorage` on disk.
            let bearer = whisper_ep
                .as_ref()
                .and_then(|ep| ep.bearer.clone())
                .or_else(|| keys.and_then(|ks| ks.get_key("stt_remote_api_key").ok().flatten()));

            let paired = whisper_ep.as_ref().map(|ep| {
                format!(
                    "lan={} tailscale={} port={}",
                    ep.lan.as_deref().unwrap_or("-"),
                    ep.tailscale.as_deref().unwrap_or("-"),
                    ep.port
                )
            });
            let engine = remote_engine_preference(config, whisper_ep.as_ref());
            info!(
                fallback_host = %config.stt_remote_host,
                fallback_port = config.stt_remote_port,
                model = %config.stt_remote_model,
                has_bearer = bearer.is_some(),
                paired_endpoint = paired.as_deref().unwrap_or("none"),
                "Initializing remote STT provider"
            );

            match medical_stt_providers::remote_provider::RemoteSttProvider::new_with_endpoint(
                &config.stt_remote_host,
                config.stt_remote_port,
                &config.stt_remote_model,
                config.allow_public_endpoint,
                bearer,
                seg_path,
                emb_path,
                whisper_ep,
            ) {
                Ok(p) => {
                    // The engine preference and retry policy are read at build
                    // time, so every settings-driven rebuild picks up changes.
                    let retry_policy =
                        medical_stt_providers::client::SttRetryConfig::from_app_config(config);
                    let arc = Arc::new(p.with_engine(engine).with_retry_policy(retry_policy));
                    SttProviderHandles {
                        provider: Some(Arc::clone(&arc) as Arc<dyn SttProvider + Send + Sync>),
                        remote: Some(arc),
                        local: None,
                    }
                }
                Err(e) => {
                    tracing::error!(error = %e, "Failed to build remote STT provider");
                    SttProviderHandles {
                        provider: None,
                        remote: None,
                        local: None,
                    }
                }
            }
        }
    }
}

/// Convenience wrapper around [`init_stt_providers_with_keys`] with `keys = None`
/// (never opens a new [`KeyStorage`]). Production paths with an open
/// `AppState::keys` should call [`init_stt_providers_with_keys`] directly.
#[allow(dead_code)]
pub fn init_stt_providers_with_config(
    data_dir: &std::path::Path,
    config: &medical_core::types::settings::AppConfig,
    whisper_ep: Option<RemoteEndpoint>,
) -> SttProviderHandles {
    init_stt_providers_with_keys(data_dir, config, None, whisper_ep)
}

/// The canonical FerriScribe data directory.
///
/// Single source of truth shared by `AppState::initialize`, the startup
/// ownership lease in `lib.rs::run`, and tests. Any data-directory-scoped
/// operation must derive its path from here.
/// Stage12 D2: adapter wrapping the OS keychain as a TransitionSecretStore.
/// Used by `resolve_db_key` and the migration/recovery flow; routes through
/// medical_security's global provider seam, which refuses key access outside
/// a recognized test context (the same test sentinel discipline).
pub(crate) struct KeychainSecretStore;

impl TransitionSecretStore for KeychainSecretStore {
    fn secret_get(&self, account: &str) -> Result<Option<[u8; 32]>, String> {
        medical_security::keychain::get_secret(account).map_err(|e| format!("keychain get: {e}"))
    }
    fn secret_set(&self, account: &str, key: [u8; 32]) -> Result<(), String> {
        medical_security::keychain::set_secret(account, key)
            .map_err(|e| format!("keychain set: {e}"))
    }
    fn secret_delete(&self, account: &str) -> Result<(), String> {
        medical_security::keychain::delete_secret(account)
            .map_err(|e| format!("keychain delete: {e}"))
    }
}

pub(crate) const PRIMARY_ACCOUNT: &str = medical_security::keychain::KEYCHAIN_DB_KEY_ACCOUNT;

pub fn canonical_data_dir() -> PathBuf {
    #[cfg(feature = "synthetic-native")]
    {
        rust_medical_assistant_lib::synthetic_native::launch::data_dir()
    }
    #[cfg(not(feature = "synthetic-native"))]
    {
        dirs::data_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join("rust-medical-assistant")
    }
}

/// Decide the database key for startup from the on-disk state and the
/// keychain lookup result (A/DB03, DB-safety plan 2026-11-05).
///
/// Extracted verbatim from `AppState::initialize` so the decision table —
/// including the fresh-install fail-closed rule — is unit-testable under a
/// synthetic keychain provider without touching the OS keychain or the
/// real data directory.
///
/// Arms:
/// - encrypted DB + key                          → `Ok(Some(key))`
/// - encrypted DB, key missing/unreadable        → `Err(DatabaseRecoveryNeeded)`
/// - plaintext DB + no key (legacy first-run)    → create key + encrypt migration
/// - plaintext DB + key present (ambiguous)      → `Err(EncryptionUnavailable)`
/// - plaintext DB, keychain access failed        → `Err(EncryptionUnavailable)`
/// - no DB (fresh install) + keychain failure    → `Err(EncryptionUnavailable)` —
///   a fresh install must not boot into a plaintext clinical store
pub(crate) fn resolve_db_key(
    db_path: &std::path::Path,
    keychain_lookup: Result<Option<[u8; 32]>, medical_security::keychain::KeychainError>,
    ownership_proof: &medical_db::ownership::DataDirLease,
) -> Result<Option<[u8; 32]>, InitError> {
    // Reconcile any nonterminal transition journals under the held exclusive
    // lease BEFORE treating a missing `medical.db` as a fresh install (#8).
    // A crash after `park_and_place` parked the live main leaves `medical.db`
    // absent while the preserved original and journal remain under
    // `.ferriscribe-transitions/`.
    let mut keychain_lookup = keychain_lookup;
    if !db_path.exists() {
        let data_dir = ownership_proof.canonical_dir();
        let nonterminal = medical_db::family_transition::find_nonterminal_transitions(data_dir)
            .map_err(|e| InitError::EncryptionUnavailable {
                reason: format!("could not inspect pending database transitions: {e}"),
            })?;
        if !nonterminal.is_empty() {
            tracing::warn!(
                pending_count = nonterminal.len(),
                "Database file absent with nonterminal transition journal(s); attempting reconciliation before fresh-install decision"
            );
            if nonterminal.len() == 1 {
                let op_id = &nonterminal[0];
                let secrets = KeychainSecretStore;
                if let Ok(mut op) =
                    medical_db::family_transition::FamilyTransition::resume(data_dir, op_id)
                {
                    let rb = op.rollback_with_secrets(
                        Some("startup reconciliation of interrupted transition with absent medical.db"),
                        &secrets,
                        PRIMARY_ACCOUNT,
                        None,
                    );
                    if rb.is_ok() && db_path.exists() {
                        tracing::info!(
                            "Reconciled interrupted transition by restoring preserved original database family"
                        );
                        keychain_lookup = medical_security::keychain::get_db_key();
                    }
                }
            }
            if !db_path.exists() {
                return Err(InitError::DatabaseRecoveryNeeded {
                    reason: format!(
                        "medical.db is absent while {} interrupted database transition(s) remain \
                         unresolved. Refusing to treat this as a fresh install or create a new \
                         encryption key — recover from backup or reconcile before continuing.",
                        nonterminal.len()
                    ),
                });
            }
        }
    }

    let plaintext_on_disk = medical_db::encryption::is_plaintext_db(db_path).unwrap_or(false);

    let db_key: Option<[u8; 32]> = match (plaintext_on_disk, &keychain_lookup, db_path.exists()) {
        // Encrypted DB exists, key found → normal start.
        (false, Ok(Some(key)), true) => Some(*key),

        // Encrypted DB exists but no key → attempt transition
        // reconciliation first (Stage12 D2: crash mid-migration, key lost
        // after install — the operation's protected reference may still
        // hold the candidate key that opens this DB).
        (false, Ok(None), true) => {
            let secrets = KeychainSecretStore;
            let recovered = medical_db::encryption::reconcile_pending_migration(
                db_path,
                &secrets,
                PRIMARY_ACCOUNT,
            );
            if let Some(key) = recovered {
                Some(key)
            } else {
                return Err(InitError::DatabaseRecoveryNeeded {
                    reason: "encrypted database exists but no keychain entry was found; no reconcilable pending transition operation was found".into(),
                });
            }
        }

        // Encrypted DB exists, keychain access failed (locked/denied/error) →
        // EncryptionUnavailable (NOT MissingKey — the key may still be in the
        // keychain once unlocked/permitted, so do not push the clinician toward
        // wiping their database).
        (false, Err(e), true) => {
            return Err(InitError::EncryptionUnavailable {
                reason: format!("keychain access failed: {e}"),
            });
        }

        // Plaintext DB, no key yet → first-time encryption migration.
        (true, Ok(None), _) => {
            let secrets = KeychainSecretStore;
            match medical_db::encryption::migrate_plaintext_to_encrypted(
                db_path,
                ownership_proof,
                &secrets,
                PRIMARY_ACCOUNT,
            ) {
                Ok(outcome) => {
                    tracing::info!("Database encrypted on first launch (D2)");
                    Some(outcome.db_key)
                }
                Err(e) => {
                    // Migration failed with existing patient data — do NOT
                    // silently fall back to plaintext. Surface the error so
                    // the clinician can resolve it (free disk space, fix
                    // permissions) rather than using an unencrypted DB.
                    tracing::error!(error = %e, "DB encryption migration failed");
                    return Err(InitError::EncryptionUnavailable {
                        reason: format!(
                            "could not encrypt the existing database: {e}. \
                             The database contains patient data and must be encrypted \
                             before FerriScribe can open it."
                        ),
                    });
                }
            }
        }

        // Plaintext DB exists but a key is also present (user replaced the file?).
        // This is ambiguous and potentially unsafe — surface it rather than
        // silently opening plaintext.
        (true, Ok(Some(_)), _) => {
            tracing::error!(
                "Plaintext DB found but a keychain key exists; refusing to open plaintext"
            );
            return Err(InitError::EncryptionUnavailable {
                reason: "an unencrypted database was found alongside an existing encryption key. \
                         This may indicate the database was replaced. Contact support before \
                         proceeding — FerriScribe will not open patient data unencrypted."
                    .into(),
            });
        }

        // Plaintext DB but keychain access failed: existing patient data,
        // can't encrypt — surface the error.
        (true, Err(e), _) => {
            tracing::error!(error = %e, "Keychain access failed while plaintext DB exists");
            return Err(InitError::EncryptionUnavailable {
                reason: format!(
                    "could not access the OS keychain while an unencrypted database exists: {e}. \
                     Grant keychain access so the database can be encrypted."
                ),
            });
        }

        // No DB at all (fresh install): generate key, store it; a fresh
        // encrypted DB will be created. If the keychain is unavailable on
        // a fresh install, the app FAILS CLOSED via the existing
        // `EncryptionUnavailable` recovery-UI path: booting a plaintext
        // clinical store "just this once" (the previous behavior) creates
        // patient data that later needs a risky plaintext→encrypted
        // migration and contradicts the no-plaintext-persistence safety
        // contract. Once keychain access is granted, the next launch
        // creates the store encrypted directly.
        (_, _, false) => match medical_security::keychain::get_or_create_db_key() {
            Ok(key) => Some(key),
            Err(e) => {
                tracing::error!(error = %e, "Fresh install: keychain unavailable; refusing to create an unencrypted clinical database");
                return Err(InitError::EncryptionUnavailable {
                    reason: format!(
                        "could not store the database key in the OS keychain: {e}. \
                         Grant FerriScribe keychain access so the database can be created \
                         encrypted. FerriScribe will not create an unencrypted clinical database."
                    ),
                });
            }
        },
    };

    Ok(db_key)
}

/// Build the shared `reqwest::Client` used by paired office-server remotes
/// (`ContentRemote`, `VocabRemote`, `UserDictRemote`, `ConditionsRemote`,
/// `TemplatesRemote`) and pairing handshakes.
///
/// Redirects are explicitly disabled (`Policy::none()`) so a spoofed or
/// compromised local endpoint returning 307/308 cannot replay PHI bodies or
/// bearer tokens to an off-network URL.
pub(crate) fn build_shared_http_client() -> Result<reqwest::Client, InitError> {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .pool_max_idle_per_host(4)
        .connect_timeout(std::time::Duration::from_secs(10))
        .timeout(std::time::Duration::from_secs(30))
        .build()
        .map_err(|e| InitError::Other(format!("Failed to build shared HTTP client: {e}").into()))
}

impl AppState {
    /// Broadcast a content-sync SSE notification to paired clients when this
    /// machine is acting as the Office Server. Safe no-op when sharing is off.
    pub(crate) fn notify_content_changed(&self, recording_id: &str) {
        if let Ok(guard) = self.vocab_api.try_read()
            && let Some(handle) = guard.as_ref()
        {
            handle.notifier.notify_content_changed(recording_id);
        }
    }

    /// Broadcast a condition-chips SSE notification to paired clients when
    /// this machine is acting as the Office Server. Safe no-op when off.
    pub(crate) fn notify_chips_changed(&self) {
        if let Ok(guard) = self.vocab_api.try_read()
            && let Some(handle) = guard.as_ref()
        {
            handle.notifier.notify_chips_changed();
        }
    }

    /// Broadcast a user-dictionary SSE notification to paired clients when
    /// this machine is acting as the Office Server. Safe no-op when off.
    pub(crate) fn notify_dict_changed(&self) {
        if let Ok(guard) = self.vocab_api.try_read()
            && let Some(handle) = guard.as_ref()
        {
            handle.notifier.notify_dict_changed();
        }
    }

    /// Test-only: a throwaway data-directory lease for `AppState` struct
    /// literals in test helpers (A/DB07 made the ownership field
    /// mandatory). Each call gets its own unique directory under the
    /// test-runner's TMPDIR, so helper states never contend with each
    /// other or with a real data directory.
    #[cfg(test)]
    pub(crate) fn test_data_dir_lease() -> medical_db::ownership::DataDirLease {
        let dir = tempfile::tempdir().expect("tempdir for test lease").keep();
        medical_db::ownership::try_acquire_exclusive(
            &dir,
            medical_db::ownership::LeaseMode::AppOwner,
        )
        .expect("acquire throwaway test lease")
    }

    /// Bootstrap all subsystems and return a ready-to-use `AppState`.
    ///
    /// Called once during app startup from `lib.rs::run()`. Opens the
    /// (optionally SQLCipher-encrypted) database, registers AI and STT
    /// providers, initializes the RAG subsystem, and wires up paired-endpoint
    /// metadata if this machine has previously paired with an office server.
    ///
    /// # Errors
    ///
    /// - `InitError::DatabaseRecoveryNeeded` -- encrypted DB exists but the
    ///   keychain entry is missing or inaccessible. The caller should boot in
    ///   recovery mode without managing `AppState`.
    /// - `InitError::Other` -- any other fatal error (DB corruption, I/O
    ///   failure). The caller panics so the process exits with a clear message.
    ///
    /// # Ownership precondition (A/DB07)
    ///
    /// The caller MUST already hold the exclusive data-directory lease
    /// (`medical_db::ownership::try_acquire_exclusive` with
    /// `LeaseMode::AppOwner`); it is passed in and stored for the process
    /// lifetime. Taking it here would be too late for `run()`'s
    /// second-instance exclusion decision.
    pub fn initialize(ownership: medical_db::ownership::DataDirLease) -> Result<Self, InitError> {
        let data_dir = canonical_data_dir();
        std::fs::create_dir_all(&data_dir)?;

        let http_client = Arc::new(build_shared_http_client()?);

        let db_path = data_dir.join("medical.db");

        // ── Database encryption setup ────────────────────────────────────
        // Look up the existing keychain entry (if any), then let the
        // (unit-tested) decision table in `resolve_db_key` pick the arm.
        let keychain_lookup = medical_security::keychain::get_db_key();
        let db_key = resolve_db_key(&db_path, keychain_lookup, &ownership)?;

        let db = Database::open(&db_path, db_key)?;
        let db = Arc::new(db);

        // Finish fast DB maintenance before rendering and clear model temps
        // before any download starts (no age guard). Setup schedules file recovery.
        crate::sweeps::fail_stuck_processing_sweep(&db);
        crate::sweeps::user_dict_tombstone_sweep(&db);
        medical_stt_providers::models::sweep_orphaned_model_tmp_files(&data_dir);

        let config_dir = data_dir.join("config");
        let keys = KeyStorage::open(&config_dir)?;

        // Load saved settings to configure preferred providers
        let config = {
            let conn = db.conn().ok();
            conn.and_then(|c| medical_db::settings::SettingsRepo::load_config(&c).ok())
                .map(|mut c| {
                    c.migrate();
                    c
                })
        };
        let config_ref = config.as_ref().cloned().unwrap_or_default();

        // ── Paired-endpoint wiring ───────────────────────────────────────────
        // If this machine previously paired with an office server, load the
        // saved endpoint metadata and bearer token so providers can resolve
        // LAN / Tailscale addresses dynamically.
        let initial_pairing_epoch = PAIRING_CACHE_EPOCH.load(std::sync::atomic::Ordering::Acquire);
        let paired_res = load_paired_connection_checked();
        let paired = paired_res.as_ref().ok().and_then(|o| o.clone());
        let bearer_res = if paired.is_some() {
            Some(load_sharing_bearer_checked())
        } else {
            None
        };
        let bearer = bearer_res
            .as_ref()
            .and_then(|r| r.as_ref().ok().and_then(|o| o.clone()));

        let eps = if let Some(ref p) = paired {
            crate::commands::sharing::owned_paired_endpoints(p, bearer, &config_ref, &keys)
        } else {
            crate::commands::sharing::PairedEndpoints {
                ollama: None,
                lmstudio: None,
                omlx: None,
                whisper: None,
            }
        };
        let pairing_cache = Arc::new(PairingCache::from_initial_checked(
            initial_pairing_epoch,
            paired_res,
            bearer_res,
        ));

        // Initialize provider registries from saved API keys + config
        let mut ai_handles =
            init_ai_providers(&config_ref, Some(&keys), eps.ollama, eps.lmstudio, eps.omlx);

        let stt_handles =
            init_stt_providers_with_keys(&data_dir, &config_ref, Some(&keys), eps.whisper);

        // Set the active AI provider from saved settings
        if let Some(ref cfg) = config
            && ai_handles.registry.set_active(&cfg.ai_provider)
        {
            info!(
                "Active AI provider set to '{}' from settings",
                cfg.ai_provider
            );
        }

        let ollama_provider = RwLock::new(ai_handles.ollama.take());
        let lmstudio_provider = RwLock::new(ai_handles.lmstudio.take());
        let omlx_provider = RwLock::new(ai_handles.omlx.take());
        let remote_stt_provider = RwLock::new(stt_handles.remote.clone());
        let local_stt_provider = Arc::new(RwLock::new(stt_handles.local.clone()));

        // Idle-eviction sweeper: the cached whisper context keeps the model
        // weights resident (up to ~1.6 GB for large-v3-turbo) for fast
        // consecutive transcriptions; this task drops them after a stretch
        // of disuse so memory isn't pinned all day after one translate
        // session. Reads the handle slot each tick, so provider rebuilds
        // (reinit / model download / pairing) are picked up without
        // restarting the loop. Spawned ONCE — here, at boot.
        //
        // MUST be `tauri::async_runtime::spawn`, not `tokio::spawn`:
        // `initialize` is a sync call on the main thread BEFORE any Tokio
        // runtime exists — a bare `tokio::spawn` panics ("no reactor
        // running"), which under the release profile's `panic = "abort"`
        // hard-crashes the app at launch (the v0.74.1 boot crash).
        let sweeper_slot = Arc::clone(&local_stt_provider);
        tauri::async_runtime::spawn(async move {
            let mut interval = tokio::time::interval(WHISPER_IDLE_SWEEP_INTERVAL);
            loop {
                interval.tick().await;
                if let Some(local) = sweeper_slot.read().await.clone() {
                    // `evict_if_idle` takes the context cache's load mutex
                    // and drops the (possibly gigabyte) loaded context —
                    // blocking work that must run on the blocking pool, or
                    // an in-flight load elsewhere would stall a Tokio
                    // worker for the whole teardown.
                    let evicted = tokio::task::spawn_blocking({
                        let local = Arc::clone(&local);
                        move || local.evict_if_idle(WHISPER_IDLE_AFTER)
                    })
                    .await
                    .unwrap_or(false);
                    if evicted {
                        tracing::info!(
                            idle_secs = WHISPER_IDLE_AFTER.as_secs(),
                            "Evicted idle whisper context (freed model memory)"
                        );
                    }
                }
            }
        });

        // Initialize the agent orchestrator with the four genuinely wired
        // offline clinical tools (omitting the unconfigured `RagSearchTool`
        // stub; attached chat documents use `state.chat_doc_index` instead).
        let tool_registry = ToolRegistry::with_offline_clinical_tools();
        let orchestrator = AgentOrchestrator::new(tool_registry);

        let edit_coordinator = Arc::new(crate::edit_coordinator::EditCoordinator::new(Arc::clone(
            &db,
        )));

        Ok(Self {
            db,
            _data_dir_ownership: ownership,
            keys: Arc::new(keys),
            data_dir,
            file_sweep_lock: Arc::new(std::sync::Mutex::new(())),
            active_purges: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            purge_done_notify: Arc::new(tokio::sync::Notify::new()),
            recording_active: Arc::new(Mutex::new(false)),
            pending_edit: Arc::new(Mutex::new(None)),
            edit_coordinator,
            ai_providers: Arc::new(Mutex::new(ai_handles.registry)),
            stt_providers: Arc::new(Mutex::new(stt_handles.provider)),
            stt_generation: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            ai_generation: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            orchestrator: Arc::new(orchestrator),
            chat_doc_index: Arc::new(tokio::sync::Mutex::new(None)),
            capture_handle: Arc::new(std::sync::Mutex::new(SendCaptureHandle(None, None))),
            current_recording: Arc::new(std::sync::Mutex::new(None)),
            translation: Arc::new(Mutex::new(TranslationState::default())),
            active_translation_wav: Arc::new(std::sync::Mutex::new(None)),
            tts: Arc::new(Mutex::new(None)),
            pipeline_cancels: Arc::new(std::sync::Mutex::new(HashMap::new())),
            generation_locks: Arc::new(std::sync::Mutex::new(HashMap::new())),
            sharing: Arc::new(RwLock::new(None)),
            sharing_lifecycle: Arc::new(tokio::sync::Mutex::new(())),
            vocab_api: RwLock::new(None),
            ollama_provider,
            lmstudio_provider,
            omlx_provider,
            remote_stt_provider,
            local_stt_provider,
            http_client,
            content_sync_lock: Arc::new(tokio::sync::Mutex::new(())),
            chat_stream_cancel: Arc::new(std::sync::Mutex::new(None)),
            chat_agent_cancels: Arc::new(std::sync::Mutex::new(HashMap::new())),
            letter_writer_cancel: Arc::new(std::sync::Mutex::new(None)),
            content_sse_cancel: Arc::new(std::sync::Mutex::new(None)),
            condition_sse_cancel: Arc::new(std::sync::Mutex::new(None)),
            dict_sse_cancel: Arc::new(std::sync::Mutex::new(None)),
            pairing_cache,
            live_diarization: Arc::new(crate::live_diarization::LiveDiarizationManager::new()),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use medical_core::types::settings::AppConfig;

    #[test]
    fn initialize_leaves_file_sweeps_to_background_setup() {
        // Calling initialize here would open the real data directory and keychain.
        let init = include_str!("state.rs")
            .split_once("pub fn initialize(")
            .unwrap()
            .1
            .split_once("\n    }")
            .unwrap()
            .0;
        let synchronous: Vec<_> = init
            .lines()
            .map(str::trim)
            .filter(|line| line.starts_with("crate::sweeps::"))
            .collect();
        assert_eq!(
            synchronous,
            [
                "crate::sweeps::fail_stuck_processing_sweep(&db);",
                "crate::sweeps::user_dict_tombstone_sweep(&db);",
            ]
        );
        assert!(init.contains("sweep_orphaned_model_tmp_files(&data_dir)"));
        assert!(include_str!("lib.rs").contains("crate::sweeps::spawn_boot_file_sweeps("));
    }

    // ── A/DB03 (DB-safety plan 2026-11-05): fresh-install fail-closed and
    // preserved startup paths, exercised through the real decision table
    // (`resolve_db_key`) under synthetic keychain providers. Every test
    // holds medical-security's cross-crate serialization lock for its whole
    // body so global provider installs can't race other tests in this
    // binary. No OS keychain access is possible: the sentinel provider
    // panics if a bracket is missed.

    /// Keychain provider that denies every access (simulates the user
    /// refusing the keychain prompt / a locked keychain).
    struct DenyAllProvider;

    impl medical_security::keychain::SecretProvider for DenyAllProvider {
        fn get_secret(
            &self,
            account: &str,
        ) -> medical_security::keychain::KeychainResult<Option<[u8; 32]>> {
            Err(medical_security::keychain::KeychainError::Access(format!(
                "denied: {account}"
            )))
        }
        fn set_secret(
            &self,
            account: &str,
            _key: [u8; 32],
        ) -> medical_security::keychain::KeychainResult<()> {
            Err(medical_security::keychain::KeychainError::Access(format!(
                "denied: {account}"
            )))
        }
        fn delete_secret(&self, account: &str) -> medical_security::keychain::KeychainResult<()> {
            Err(medical_security::keychain::KeychainError::Access(format!(
                "denied: {account}"
            )))
        }
    }

    #[test]
    fn fresh_install_denied_key_fails_closed() {
        let _guard = medical_security::keychain::serial_test_lock();
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("medical.db");
        // D1/Q2: resolve_db_key requires the caller's exclusive data-dir
        // proof — tests acquire an AppOwner lease on the temp dir exactly
        // like production startup admission.
        let lease = medical_db::ownership::try_acquire_exclusive(
            dir.path(),
            medical_db::ownership::LeaseMode::AppOwner,
        )
        .expect("test AppOwner lease");

        let result = medical_security::keychain::with_test_provider(DenyAllProvider, || {
            let lookup = medical_security::keychain::get_db_key();
            resolve_db_key(&db_path, lookup, &lease)
        });

        match result {
            Err(InitError::EncryptionUnavailable { .. }) => {}
            other => panic!(
                "fresh install with a denied keychain must fail closed via \
                 EncryptionUnavailable, got: {other:?}"
            ),
        }
        assert!(
            !db_path.exists(),
            "no database file may be created while encryption is unavailable"
        );
    }

    #[test]
    fn fresh_install_healthy_keychain_creates_encrypted_store() {
        let _guard = medical_security::keychain::serial_test_lock();
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("medical.db");
        // D1/Q2: resolve_db_key requires the caller's exclusive data-dir
        // proof — tests acquire an AppOwner lease on the temp dir exactly
        // like production startup admission.
        let lease = medical_db::ownership::try_acquire_exclusive(
            dir.path(),
            medical_db::ownership::LeaseMode::AppOwner,
        )
        .expect("test AppOwner lease");

        let key = medical_security::keychain::with_test_provider(
            medical_security::keychain::TestProvider::empty(),
            || {
                let lookup = medical_security::keychain::get_db_key();
                resolve_db_key(&db_path, lookup, &lease).expect("healthy fresh install")
            },
        );
        let key = key.expect("a key must be created");
        let db = Database::open(&db_path, Some(key)).expect("open fresh encrypted store");
        drop(db);
        assert!(
            !medical_db::encryption::is_plaintext_db(&db_path).unwrap(),
            "the fresh clinical store must be encrypted on disk"
        );
    }

    #[test]
    fn keychain_recovery_after_refusal_never_leaves_plaintext_store() {
        let _guard = medical_security::keychain::serial_test_lock();
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("medical.db");
        // D1/Q2: resolve_db_key requires the caller's exclusive data-dir
        // proof — tests acquire an AppOwner lease on the temp dir exactly
        // like production startup admission.
        let lease = medical_db::ownership::try_acquire_exclusive(
            dir.path(),
            medical_db::ownership::LeaseMode::AppOwner,
        )
        .expect("test AppOwner lease");

        // First launch: denied → refusal, nothing created.
        let first = medical_security::keychain::with_test_provider(DenyAllProvider, || {
            let lookup = medical_security::keychain::get_db_key();
            resolve_db_key(&db_path, lookup, &lease)
        });
        assert!(matches!(
            first,
            Err(InitError::EncryptionUnavailable { .. })
        ));
        assert!(!db_path.exists(), "refusal must not leave any store behind");

        // Next launch with keychain access: encrypted startup succeeds
        // directly, with no transient plaintext store ever created.
        let key = medical_security::keychain::with_test_provider(
            medical_security::keychain::TestProvider::empty(),
            || {
                let lookup = medical_security::keychain::get_db_key();
                resolve_db_key(&db_path, lookup, &lease).expect("startup after keychain recovery")
            },
        );
        let key = key.expect("encrypted startup must produce a key");
        let db = Database::open(&db_path, Some(key)).expect("open encrypted store");
        drop(db);
        assert!(!medical_db::encryption::is_plaintext_db(&db_path).unwrap());
    }

    #[test]
    fn legacy_plaintext_recovery_path_preserved() {
        let _guard = medical_security::keychain::serial_test_lock();
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("medical.db");
        // D1/Q2: resolve_db_key requires the caller's exclusive data-dir
        // proof — tests acquire an AppOwner lease on the temp dir exactly
        // like production startup admission.
        let lease = medical_db::ownership::try_acquire_exclusive(
            dir.path(),
            medical_db::ownership::LeaseMode::AppOwner,
        )
        .expect("test AppOwner lease");

        // Legacy store from an older release: plaintext with patient data.
        {
            let conn = rusqlite::Connection::open(&db_path).unwrap();
            conn.execute_batch("CREATE TABLE t(x); INSERT INTO t VALUES (1);")
                .unwrap();
        }
        assert!(medical_db::encryption::is_plaintext_db(&db_path).unwrap());

        let key = medical_security::keychain::with_test_provider(
            medical_security::keychain::TestProvider::empty(),
            || {
                let lookup = medical_security::keychain::get_db_key();
                resolve_db_key(&db_path, lookup, &lease)
                    .expect("legacy plaintext first-run must migrate, not fail")
            },
        );
        let key = key.expect("legacy first-run must create a key");

        assert!(
            !medical_db::encryption::is_plaintext_db(&db_path).unwrap(),
            "legacy plaintext store must be encrypted by the first-run migration"
        );
        let enc = rusqlite::Connection::open(&db_path).unwrap();
        medical_db::encryption::apply_pragma_key(&enc, &key).unwrap();
        let n: i64 = enc
            .query_row("SELECT count(*) FROM t", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 1, "legacy data must survive the encryption migration");
    }

    #[test]
    fn healthy_encrypted_startup_preserved() {
        let _guard = medical_security::keychain::serial_test_lock();
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("medical.db");
        // D1/Q2: resolve_db_key requires the caller's exclusive data-dir
        // proof — tests acquire an AppOwner lease on the temp dir exactly
        // like production startup admission.
        let lease = medical_db::ownership::try_acquire_exclusive(
            dir.path(),
            medical_db::ownership::LeaseMode::AppOwner,
        )
        .expect("test AppOwner lease");
        let key = [0xA7u8; 32];

        drop(Database::open(&db_path, Some(key)).expect("create encrypted fixture"));

        let resolved = medical_security::keychain::with_test_provider(
            medical_security::keychain::TestProvider::fixed_db_key(key),
            || {
                let lookup = medical_security::keychain::get_db_key();
                resolve_db_key(&db_path, lookup, &lease)
            },
        );
        assert_eq!(resolved.expect("healthy encrypted startup"), Some(key));
    }

    #[test]
    fn encrypted_store_missing_key_demands_recovery() {
        let _guard = medical_security::keychain::serial_test_lock();
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("medical.db");
        // D1/Q2: resolve_db_key requires the caller's exclusive data-dir
        // proof — tests acquire an AppOwner lease on the temp dir exactly
        // like production startup admission.
        let lease = medical_db::ownership::try_acquire_exclusive(
            dir.path(),
            medical_db::ownership::LeaseMode::AppOwner,
        )
        .expect("test AppOwner lease");
        let key = [0xA9u8; 32];

        drop(Database::open(&db_path, Some(key)).expect("create encrypted fixture"));

        let resolved = medical_security::keychain::with_test_provider(
            medical_security::keychain::TestProvider::empty(),
            || {
                let lookup = medical_security::keychain::get_db_key();
                resolve_db_key(&db_path, lookup, &lease)
            },
        );
        match resolved {
            Err(InitError::DatabaseRecoveryNeeded { .. }) => {}
            other => panic!("missing key with encrypted DB must demand recovery, got {other:?}"),
        }
    }

    #[test]
    fn encrypted_store_keychain_access_error_reports_encryption_unavailable() {
        let _guard = medical_security::keychain::serial_test_lock();
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("medical.db");
        let lease = medical_db::ownership::try_acquire_exclusive(
            dir.path(),
            medical_db::ownership::LeaseMode::AppOwner,
        )
        .expect("acquire AppOwner in test");
        let key = [0x42u8; 32];
        let db = Database::open(&db_path, Some(key)).expect("create encrypted DB");
        drop(db);

        let resolved = resolve_db_key(
            &db_path,
            Err(medical_security::keychain::KeychainError::Access(
                "keychain locked".into(),
            )),
            &lease,
        );
        match resolved {
            Err(InitError::EncryptionUnavailable { reason }) => {
                assert!(
                    reason.contains("keychain access failed"),
                    "reason should identify keychain access failure, got: {reason}"
                );
            }
            other => panic!(
                "keychain access error with encrypted DB must return EncryptionUnavailable, got {other:?}"
            ),
        }
    }

    #[test]
    fn recovery_state_preserves_kind_and_legacy_reason() {
        let st = RecoveryState::default();
        assert!(st.get().is_none());
        assert!(st.get_info().is_none());

        st.set_with_kind(RecoveryKind::AlreadyHeld, "locked by primary".into());
        assert_eq!(st.get().as_deref(), Some("locked by primary"));
        assert_eq!(
            st.get_info(),
            Some(RecoveryInfo {
                kind: RecoveryKind::AlreadyHeld,
                reason: "locked by primary".into(),
            })
        );

        st.set_with_kind(
            RecoveryKind::EncryptionUnavailable,
            "keychain denied".into(),
        );
        assert_eq!(
            st.get_info().map(|i| i.kind),
            Some(RecoveryKind::EncryptionUnavailable)
        );
    }

    #[test]
    fn two_simultaneous_first_launch_actors_exactly_one_initializes() {
        let _guard = medical_security::keychain::serial_test_lock();
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("medical.db");

        // Both actors share the synthetic keychain (the global test
        // provider) and race a genuine first launch: lease admission →
        // keychain → key decision → store creation. This is the
        // production admission order from `run()`, exercised without
        // launching the app.
        let results = medical_security::keychain::with_test_provider(
            medical_security::keychain::TestProvider::empty(),
            || {
                let actor = |db_path: &std::path::Path| -> Result<(), String> {
                    // Production admission: the exclusive data-dir lease
                    // comes FIRST (A/DB07).
                    let lease = medical_db::ownership::try_acquire_exclusive(
                        db_path.parent().unwrap(),
                        medical_db::ownership::LeaseMode::AppOwner,
                    )
                    .map_err(|e| format!("ownership: {e}"))?;
                    let lookup = medical_security::keychain::get_db_key();
                    let key = super::resolve_db_key(db_path, lookup, &lease)
                        .map_err(|e| format!("resolve: {e}"))?
                        .ok_or("no key")?;
                    let db =
                        Database::open(db_path, Some(key)).map_err(|e| format!("open: {e}"))?;
                    drop(db);
                    drop(lease);
                    Ok(())
                };

                let a = std::thread::spawn({
                    let p = db_path.clone();
                    move || actor(&p)
                });
                let b = std::thread::spawn({
                    let p = db_path.clone();
                    move || actor(&p)
                });
                (a.join().expect("actor A"), b.join().expect("actor B"))
            },
        );

        let successes = [&results.0, &results.1]
            .iter()
            .filter(|r| r.is_ok())
            .count();
        let refused = [&results.0, &results.1]
            .iter()
            .filter(|r| matches!(r, Err(e) if e.starts_with("ownership:")))
            .count();
        assert_eq!(
            successes, 1,
            "exactly one first-launch actor may initialize the store: {results:?}"
        );
        assert_eq!(
            refused, 1,
            "the other actor must be refused at ownership admission: {results:?}"
        );
        assert!(
            !medical_db::encryption::is_plaintext_db(&db_path).unwrap(),
            "the created store must be encrypted"
        );
        // Exactly one key was created: the shared provider holds a single
        // db-key entry (a second get_or_create would still return the
        // same value, but the refusal proves the second actor never
        // reached keychain writes at all).
    }

    #[test]
    fn init_ai_providers_uses_configured_ollama_host() {
        let mut config = AppConfig::default();
        config.ollama_host = "tailnet-node".into();
        config.ollama_port = 11500;
        // Non-localhost hostname requires allow_public_endpoint = true.
        config.allow_public_endpoint = true;
        let handles = init_ai_providers(&config, None, None, None, None);
        assert!(
            handles
                .registry
                .list_available()
                .contains(&"ollama".to_string()),
            "ollama should still be registered with a custom host"
        );
        assert!(
            handles.ollama.is_some(),
            "ollama handle should be populated"
        );
    }

    #[test]
    fn init_ai_providers_uses_configured_omlx_host() {
        let mut config = AppConfig::default();
        config.omlx_host = "tailnet-node".into();
        config.omlx_port = 8100;
        // Non-localhost hostname requires allow_public_endpoint = true.
        config.allow_public_endpoint = true;
        let handles = init_ai_providers(&config, None, None, None, None);
        assert!(
            handles
                .registry
                .list_available()
                .contains(&"omlx".to_string()),
            "omlx should still be registered with a custom host"
        );
        assert!(handles.omlx.is_some(), "omlx handle should be populated");
    }

    #[tokio::test]
    async fn init_ai_providers_falls_back_to_keychain_key_for_custom_endpoint() {
        use medical_core::traits::AiProvider;
        use wiremock::matchers::{header, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .and(header("authorization", "Bearer custom-omlx-secret"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "data": [{"id": "custom-model"}]
            })))
            .expect(1)
            .mount(&server)
            .await;

        let tmp = tempfile::tempdir().unwrap();
        let keys = KeyStorage::open(&tmp.path().join("config")).unwrap();
        keys.store_key("omlx_api_key", "custom-omlx-secret")
            .unwrap();
        keys.store_key("ollama_api_key", "custom-ollama-secret")
            .unwrap();
        keys.store_key("lmstudio_api_key", "custom-lm-secret")
            .unwrap();

        let mut config = AppConfig::default();
        config.omlx_host = "127.0.0.1".into();
        config.omlx_port = server.address().port();

        // When ep is None, each provider falls back to its keychain API key slot.
        let handles = init_ai_providers(&config, Some(&keys), None, None, None);
        let omlx = handles.omlx.expect("omlx handle");
        assert_eq!(omlx.bound().await.bearer(), Some("custom-omlx-secret"));
        let models = omlx.available_models().await.expect("authed model fetch");
        assert_eq!(models[0].id, "custom-model");
        server.verify().await;

        assert_eq!(
            handles.ollama.unwrap().bound().await.bearer(),
            Some("custom-ollama-secret")
        );
        assert_eq!(
            handles.lmstudio.unwrap().bound().await.bearer(),
            Some("custom-lm-secret")
        );

        // When a paired RemoteEndpoint IS supplied, its bearer takes precedence over keychain.
        let paired_ep = RemoteEndpoint {
            lan: Some("127.0.0.1".into()),
            tailscale: None,
            port: server.address().port(),
            bearer: Some("pairing-bearer".into()),
            tls_fingerprint: None,
        };
        let paired_handles = init_ai_providers(&config, Some(&keys), None, None, Some(paired_ep));
        assert_eq!(
            paired_handles.omlx.unwrap().bound().await.bearer(),
            Some("pairing-bearer")
        );
    }

    #[test]
    fn init_stt_providers_remote_mode_builds_remote_provider() {
        use medical_core::types::settings::{AppConfig, SttMode};
        let mut cfg = AppConfig::default();
        cfg.stt_mode = SttMode::Remote;
        cfg.stt_remote_host = "tailnet-node".into();
        cfg.stt_remote_port = 8080;
        cfg.stt_remote_model = "whisper-1".into();
        // Non-localhost hostname requires allow_public_endpoint = true.
        cfg.allow_public_endpoint = true;

        let tmp = tempfile::tempdir().expect("tempdir");
        let handles = init_stt_providers_with_config(tmp.path(), &cfg, None);
        let provider = handles.provider.expect("provider should be built");
        assert_eq!(provider.name(), "remote");
        // Typed handle should be populated for remote mode.
        assert!(handles.remote.is_some(), "remote handle should be set");
    }

    /// SC-4: the saved `stt_remote_engine` reaches the provider built from
    /// the config for the PAIRED server, and rides every transcription as
    /// the engine header.
    #[tokio::test]
    async fn init_stt_providers_carries_the_configured_remote_engine() {
        use medical_core::types::settings::{AppConfig, LocalSttEngine, SttMode};
        use medical_core::types::stt::{AudioData, SttConfig};
        use tokio_util::sync::CancellationToken;
        use wiremock::matchers::{header, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/audio/transcriptions"))
            .and(header("x-ferriscribe-stt-engine", "cohere"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"text": "ok", "segments": []})),
            )
            .expect(1)
            .mount(&server)
            .await;

        let cfg = AppConfig {
            stt_mode: SttMode::Remote,
            stt_remote_host: "127.0.0.1".into(),
            stt_remote_port: server.address().port(),
            stt_remote_engine: Some(LocalSttEngine::Cohere),
            ..Default::default()
        };
        let tmp = tempfile::tempdir().expect("tempdir");
        // The pairing's own endpoint: the only one the choice applies to.
        let paired = medical_core::types::RemoteEndpoint {
            lan: Some("127.0.0.1".into()),
            tailscale: None,
            port: server.address().port(),
            bearer: None,
            tls_fingerprint: None,
        };
        let handles = init_stt_providers_with_config(tmp.path(), &cfg, Some(paired));
        let transcript = handles
            .provider
            .expect("provider should be built")
            .transcribe(
                AudioData {
                    samples: vec![0.0; 16_000],
                    sample_rate: 16_000,
                    channels: 1,
                },
                SttConfig::default(),
                CancellationToken::new(),
            )
            .await
            .expect("transcribe");
        assert_eq!(transcript.provider, "remote");
    }

    /// The engine preference is a choice made for the PAIRED office server.
    /// A server the user typed in must never receive it: its engine is
    /// unknown, and the header would be ignored — or select something
    /// unintended on whatever answers.
    #[tokio::test]
    async fn a_remote_engine_preference_is_scoped_to_the_paired_endpoint() {
        use medical_core::types::settings::{AppConfig, LocalSttEngine, SttMode};
        use medical_core::types::stt::{AudioData, SttConfig};
        use tokio_util::sync::CancellationToken;
        use wiremock::matchers::{header_exists, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/audio/transcriptions"))
            .and(header_exists("x-ferriscribe-stt-engine"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/v1/audio/transcriptions"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"text": "ok", "segments": []})),
            )
            .mount(&server)
            .await;
        let cfg = AppConfig {
            stt_mode: SttMode::Remote,
            stt_remote_host: "127.0.0.1".into(),
            stt_remote_port: server.address().port(),
            // Chosen while paired; still saved after the user moved to a
            // custom server.
            stt_remote_engine: Some(LocalSttEngine::Cohere),
            ..Default::default()
        };
        let tmp = tempfile::tempdir().expect("tempdir");

        // A custom endpoint: the retained preference is not the paired
        // server's to honour, so it is not even sent.
        let handles = init_stt_providers_with_config(tmp.path(), &cfg, None);
        let remote = handles.remote.expect("remote handle");
        assert_eq!(remote.dispatch_target().await.engine, None);
        handles
            .provider
            .expect("provider should be built")
            .transcribe(
                AudioData {
                    samples: vec![0.0; 16_000],
                    sample_rate: 16_000,
                    channels: 1,
                },
                SttConfig::default(),
                CancellationToken::new(),
            )
            .await
            .expect("a custom server is not asked for the paired server's engine");

        // The paired endpoint: the choice applies.
        let paired = medical_core::types::RemoteEndpoint {
            lan: Some("127.0.0.1".into()),
            tailscale: None,
            port: server.address().port(),
            bearer: None,
            tls_fingerprint: None,
        };
        let handles = init_stt_providers_with_config(tmp.path(), &cfg, Some(paired));
        assert_eq!(
            handles
                .remote
                .expect("remote handle")
                .dispatch_target()
                .await
                .engine,
            Some(LocalSttEngine::Cohere)
        );
    }

    #[test]
    fn init_stt_providers_local_mode_builds_local_provider() {
        use medical_core::types::settings::{AppConfig, SttMode};
        let mut cfg = AppConfig::default();
        cfg.stt_mode = SttMode::Local;
        cfg.whisper_model = "large-v3-turbo".into();

        let tmp = tempfile::tempdir().expect("tempdir");
        let handles = init_stt_providers_with_config(tmp.path(), &cfg, None);
        let provider = handles.provider.expect("provider should be built");
        assert_eq!(provider.name(), "local");
        assert!(handles.remote.is_none(), "no remote handle for local mode");
    }

    /// The sharing-bearer read routes through the security crate's
    /// string-secret provider seam: with a mock installed the token comes
    /// from the mock, and after the mock clears the lenient read reports
    /// "not paired" instead of touching the real OS keychain.
    #[tokio::test]
    async fn load_sharing_bearer_routes_through_the_provider_seam() {
        // The string provider is process-global; this test must serialize
        // against the sharing command tests that install their own mocks
        // (same guard they hold), or a concurrent clear races a mid-flow
        // pairing test's bearer write.
        let _serial = crate::commands::sharing::test_app_data_guard().await;
        {
            let mut secrets = std::collections::HashMap::new();
            secrets.insert(
                medical_security::keychain::KEYCHAIN_SHARING_BEARER_ACCOUNT.to_string(),
                "synthetic-bearer-fixture".to_string(), // fixture, never real
            );
            let _mock = crate::testutil::StringSecretMockGuard::with_secrets(secrets);
            assert_eq!(
                load_sharing_bearer(),
                Some("synthetic-bearer-fixture".to_string())
            );
        }
        // Guard dropped: lenient read → None ("not paired"), no OS prompt.
        assert_eq!(
            load_sharing_bearer(),
            None,
            "post-scope read must be a lenient None, never an OS keychain hit"
        );
    }

    /// `load_paired_connection` honors the sharing module's test tempdir
    /// seam: it reads `sharing-paired.json` from there (never the
    /// developer's real app-data dir) while the file is present, and
    /// reports unpaired once absent.
    #[tokio::test]
    async fn load_paired_connection_uses_the_test_data_dir_seam() {
        let _guard = crate::commands::sharing::test_app_data_guard().await;
        let dir = crate::commands::sharing::test_app_data_dir().expect("seam dir");
        let path = dir.join("sharing-paired.json");

        // Synthetic metadata only — endpoint hostnames/ports are fixtures.
        let conn = crate::commands::sharing::PairedConnection {
            lan: Some("127.0.0.1".into()),
            tailscale: None,
            ports: medical_sharing::qr::PairPorts {
                ollama: 11500,
                whisper: 8081,
                pairing: 8090,
                lmstudio: None,
                omlx: None,
                vocab: None,
            },
            label: "seam-test-server".into(),
            tls_fingerprint: None,
        };
        std::fs::write(&path, serde_json::to_string(&conn).expect("serialize"))
            .expect("write fixture");
        let loaded = load_paired_connection().expect("paired while file present");
        assert_eq!(loaded.label, "seam-test-server");

        std::fs::remove_file(&path).expect("cleanup fixture");
        assert!(
            load_paired_connection().is_none(),
            "absent file must read as unpaired"
        );
    }

    #[tokio::test]
    async fn shared_http_client_refuses_307_and_308_redirects() {
        use wiremock::matchers::{any, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let client = build_shared_http_client().expect("build shared HTTP client");

        for status in [307u16, 308u16] {
            let redirect_target = MockServer::start().await;
            Mock::given(any())
                .respond_with(ResponseTemplate::new(200))
                .expect(0)
                .mount(&redirect_target)
                .await;

            let origin = MockServer::start().await;
            let location = format!("{}/exfil", redirect_target.uri());
            Mock::given(method("POST"))
                .and(path("/v1/content/sync"))
                .respond_with(ResponseTemplate::new(status).insert_header("location", location))
                .expect(1)
                .mount(&origin)
                .await;

            let resp = client
                .post(format!("{}/v1/content/sync", origin.uri()))
                .bearer_auth("synthetic-bearer-fixture")
                .body("synthetic-payload")
                .send()
                .await
                .expect("request returns raw redirect response");

            assert_eq!(
                resp.status().as_u16(),
                status,
                "shared http_client must not follow {status} redirects"
            );
            origin.verify().await;
            redirect_target.verify().await;
        }
    }

    /// `init_stt_providers_with_keys` must read `stt_remote_api_key` from the
    /// supplied `KeyStorage` without ever calling `KeyStorage::open` on
    /// `data_dir/config` (and paired `whisper_ep.bearer` still takes precedence).
    #[tokio::test]
    async fn init_stt_providers_with_keys_uses_supplied_keys_without_opening_key_storage() {
        use medical_core::types::settings::{AppConfig, SttMode};
        use medical_core::types::stt::{AudioData, SttConfig};
        use tokio_util::sync::CancellationToken;
        use wiremock::matchers::{header, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/audio/transcriptions"))
            .and(header("authorization", "Bearer supplied-stt-secret"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"text": "ok", "segments": []})),
            )
            .expect(1)
            .mount(&server)
            .await;

        let data_dir = tempfile::tempdir().expect("data_dir");
        let keys_dir = tempfile::tempdir().expect("keys_dir");
        let keys = KeyStorage::open(keys_dir.path()).expect("open supplied keystore");
        keys.store_key("stt_remote_api_key", "supplied-stt-secret")
            .expect("store stt key");

        let cfg = AppConfig {
            stt_mode: SttMode::Remote,
            stt_remote_host: "127.0.0.1".into(),
            stt_remote_port: server.address().port(),
            ..Default::default()
        };

        let handles = init_stt_providers_with_keys(data_dir.path(), &cfg, Some(&keys), None);
        assert!(
            !data_dir.path().join("config").exists(),
            "init_stt_providers_with_keys must never open a new KeyStorage under data_dir/config"
        );
        let provider = handles.provider.expect("remote provider built");
        provider
            .transcribe(
                AudioData {
                    samples: vec![0.0; 16_000],
                    sample_rate: 16_000,
                    channels: 1,
                },
                SttConfig::default(),
                CancellationToken::new(),
            )
            .await
            .expect("transcribe with supplied keystore bearer");
        server.verify().await;

        // Paired endpoint bearer takes precedence over the supplied keystore.
        let paired_server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/audio/transcriptions"))
            .and(header("authorization", "Bearer paired-stt-secret"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"text": "ok", "segments": []})),
            )
            .expect(1)
            .mount(&paired_server)
            .await;
        let paired_ep = RemoteEndpoint {
            lan: Some("127.0.0.1".into()),
            tailscale: None,
            port: paired_server.address().port(),
            bearer: Some("paired-stt-secret".into()),
            tls_fingerprint: None,
        };
        let paired_handles =
            init_stt_providers_with_keys(data_dir.path(), &cfg, Some(&keys), Some(paired_ep));
        paired_handles
            .provider
            .expect("paired remote provider built")
            .transcribe(
                AudioData {
                    samples: vec![0.0; 16_000],
                    sample_rate: 16_000,
                    channels: 1,
                },
                SttConfig::default(),
                CancellationToken::new(),
            )
            .await
            .expect("transcribe with paired bearer");
        paired_server.verify().await;

        // The keys=None wrapper must also never create data_dir/config.
        let _ = init_stt_providers_with_config(data_dir.path(), &cfg, None);
        assert!(
            !data_dir.path().join("config").exists(),
            "init_stt_providers_with_config must never open a new KeyStorage under data_dir/config"
        );
    }

    /// `PairingCache` serves repeated reads from memory without redundant OS
    /// Keychain IPC, supports startup pre-seeding via `from_initial`, and
    /// reloads after `invalidate()` or `invalidate_pairing_cache()`.
    #[tokio::test]
    async fn pairing_cache_avoids_redundant_keychain_reads_and_invalidates_cleanly() {
        use std::sync::atomic::Ordering;

        let _serial = crate::commands::sharing::test_app_data_guard().await;
        let _strings = crate::testutil::StringSecretMockGuard::with_secrets(
            std::collections::HashMap::from([(
                medical_security::keychain::KEYCHAIN_SHARING_BEARER_ACCOUNT.to_string(),
                "tok-initial".to_string(),
            )]),
        );

        // Pre-seeded cache serves initial values with 0 disk/keychain misses.
        let epoch = PAIRING_CACHE_EPOCH.load(Ordering::Acquire);
        let initial_conn = crate::commands::sharing::PairedConnection {
            lan: Some("127.0.0.1".into()),
            tailscale: None,
            ports: medical_sharing::qr::PairPorts::default(),
            label: "boot-server".into(),
            tls_fingerprint: None,
        };
        let preseeded = PairingCache::from_initial(
            epoch,
            Some(initial_conn.clone()),
            Some("tok-initial".into()),
        );
        assert_eq!(preseeded.load_paired_connection().await, Some(initial_conn));
        assert_eq!(
            preseeded.load_sharing_bearer().await.as_deref(),
            Some("tok-initial")
        );
        assert_eq!(
            preseeded.paired_miss_count(),
            0,
            "from_initial must avoid any paired-metadata disk read until invalidated"
        );
        assert_eq!(
            preseeded.bearer_miss_count(),
            0,
            "from_initial must avoid any keychain read until invalidated"
        );

        // Cold cache misses once, then serves subsequent reads from RAM.
        let cache = PairingCache::new();
        assert_eq!(
            cache.load_sharing_bearer().await.as_deref(),
            Some("tok-initial")
        );
        assert_eq!(
            cache.load_sharing_bearer().await.as_deref(),
            Some("tok-initial")
        );
        assert_eq!(
            cache.bearer_miss_count(),
            1,
            "second read must hit PairingCache"
        );

        // Rotate secret and invalidate via instance method -> reloads cleanly.
        medical_security::keychain::set_string_secret(
            medical_security::keychain::KEYCHAIN_SHARING_BEARER_ACCOUNT,
            "tok-rotated",
        )
        .unwrap();
        cache.invalidate();
        assert_eq!(
            cache.load_sharing_bearer().await.as_deref(),
            Some("tok-rotated")
        );
        assert_eq!(
            cache.load_sharing_bearer().await.as_deref(),
            Some("tok-rotated")
        );
        assert_eq!(
            cache.bearer_miss_count(),
            2,
            "invalidate must trigger exactly one fresh read"
        );
    }

    /// Regression test (#85.1): transient OS Keychain lock/access errors and
    /// transient `sharing-paired.json` I/O errors must NEVER be permanently
    /// negative-cached, while genuinely absent (`Ok(None)`) and present
    /// (`Ok(Some(_))`) results ARE cached.
    #[tokio::test]
    async fn pairing_cache_never_caches_transient_errors_but_caches_absent_and_present() {
        use medical_security::keychain::{KeychainError, KeychainResult, StringSecretProvider};
        use std::sync::atomic::{AtomicBool, Ordering};

        struct FlakyStringProvider {
            locked: Arc<AtomicBool>,
            value: Arc<std::sync::Mutex<Option<String>>>,
        }

        impl StringSecretProvider for FlakyStringProvider {
            fn get_string(&self, _account: &str) -> KeychainResult<Option<String>> {
                if self.locked.load(Ordering::SeqCst) {
                    return Err(KeychainError::Access("keychain locked".into()));
                }
                Ok(self.value.lock().unwrap().clone())
            }
            fn set_string(&self, _account: &str, secret: &str) -> KeychainResult<()> {
                *self.value.lock().unwrap() = Some(secret.to_string());
                Ok(())
            }
            fn delete_string(&self, _account: &str) -> KeychainResult<()> {
                *self.value.lock().unwrap() = None;
                Ok(())
            }
        }

        struct ClearStringProviderOnDrop;
        impl Drop for ClearStringProviderOnDrop {
            fn drop(&mut self) {
                medical_security::keychain::clear_test_string_provider();
            }
        }

        let _serial = crate::commands::sharing::test_app_data_guard().await;
        let dir = crate::commands::sharing::test_app_data_dir().expect("seam dir");
        let paired_path = dir.join("sharing-paired.json");
        let _ = std::fs::remove_file(&paired_path);
        let _ = std::fs::remove_dir_all(&paired_path);

        let locked = Arc::new(AtomicBool::new(true));
        let value = Arc::new(std::sync::Mutex::new(Some("tok-after-unlock".to_string())));
        medical_security::keychain::set_test_string_provider(FlakyStringProvider {
            locked: Arc::clone(&locked),
            value: Arc::clone(&value),
        });
        let _clear = ClearStringProviderOnDrop;

        let cache = PairingCache::new();

        // 1. Transient keychain lock error must NOT be cached.
        assert_eq!(cache.load_sharing_bearer().await, None);
        assert_eq!(cache.bearer_miss_count(), 1);
        assert_eq!(cache.load_sharing_bearer().await, None);
        assert_eq!(
            cache.bearer_miss_count(),
            2,
            "transient KeychainError must not populate negative cache"
        );

        // 2. Once keychain unlocks, next call succeeds automatically without
        // requiring invalidate/unpair/restart, and caches the Ok(Some(_)) value.
        locked.store(false, Ordering::SeqCst);
        assert_eq!(
            cache.load_sharing_bearer().await.as_deref(),
            Some("tok-after-unlock")
        );
        assert_eq!(cache.bearer_miss_count(), 3);
        assert_eq!(
            cache.load_sharing_bearer().await.as_deref(),
            Some("tok-after-unlock")
        );
        assert_eq!(
            cache.bearer_miss_count(),
            3,
            "Ok(Some(_)) bearer must be cached"
        );

        // 3. Genuinely absent Ok(None) IS cached until invalidated.
        *value.lock().unwrap() = None;
        cache.invalidate();
        assert_eq!(cache.load_sharing_bearer().await, None);
        assert_eq!(cache.bearer_miss_count(), 4);
        assert_eq!(cache.load_sharing_bearer().await, None);
        assert_eq!(
            cache.bearer_miss_count(),
            4,
            "genuinely absent Ok(None) bearer must be cached"
        );

        // 4. Transient I/O error reading sharing-paired.json (directory at file
        // path causes EISDIR instead of NotFound) must NOT be cached.
        std::fs::create_dir(&paired_path).expect("create dir at paired path");
        assert_eq!(cache.load_paired_connection().await, None);
        assert_eq!(cache.paired_miss_count(), 1);
        assert_eq!(cache.load_paired_connection().await, None);
        assert_eq!(
            cache.paired_miss_count(),
            2,
            "transient I/O error must not populate negative cache for paired metadata"
        );

        // 5. Once readable, next call succeeds without invalidation and caches Ok(Some(_)).
        std::fs::remove_dir(&paired_path).expect("remove dir");
        let conn = crate::commands::sharing::PairedConnection {
            lan: Some("127.0.0.1".into()),
            tailscale: None,
            ports: medical_sharing::qr::PairPorts::default(),
            label: "recovered-server".into(),
            tls_fingerprint: None,
        };
        std::fs::write(&paired_path, serde_json::to_string(&conn).unwrap()).unwrap();
        assert_eq!(cache.load_paired_connection().await, Some(conn.clone()));
        assert_eq!(cache.paired_miss_count(), 3);
        assert_eq!(cache.load_paired_connection().await, Some(conn));
        assert_eq!(
            cache.paired_miss_count(),
            3,
            "Ok(Some(_)) paired metadata must be cached"
        );

        // 6. Genuinely absent NotFound -> Ok(None) IS cached after invalidation.
        std::fs::remove_file(&paired_path).unwrap();
        cache.invalidate();
        assert_eq!(cache.load_paired_connection().await, None);
        assert_eq!(cache.paired_miss_count(), 4);
        assert_eq!(cache.load_paired_connection().await, None);
        assert_eq!(
            cache.paired_miss_count(),
            4,
            "genuinely absent Ok(None) paired metadata must be cached"
        );
    }
}
