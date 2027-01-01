//! Local platform TTS provider, feature-gated behind `local-tts`.
//!
//! When the `local-tts` feature is enabled, this module provides a
//! [`LocalTtsProvider`] using the platform's local speech synthesis engine:
//!
//! - **Linux**: runtime-probed local CLI engine (`spd-say` → `espeak-ng` →
//!   `espeak`) via [`crate::linux_tts::LinuxCliTtsBackend`] — zero
//!   `libspeechd` compile/link dependencies, utterance text delivered via
//!   `stdin` only (never CLI argv).
//! - **macOS**: AVFoundation (`AVSpeechSynthesizer`) via the `tts` crate
//! - **Windows**: WinRT via the `tts` crate
//!
//! The dedicated OS thread is spawned FIRST and initialises the backend on
//! that thread, so no `unsafe impl Send`/`Sync` is needed, COM/ObjC objects
//! keep thread affinity, and OS speech calls never run on a tokio worker thread.
//!
//! When the feature is **disabled** (the default), a zero-sized stub is
//! provided so downstream code can still reference the type.

use medical_core::types::tts::VoiceInfo;

/// Internal backend seam owned exclusively by the dedicated TTS OS thread.
///
/// Compiled unconditionally on all platforms so [`crate::linux_tts`] and its
/// tests build and run on macOS, Linux, and Windows, and so `tts_thread`,
/// voice caching, strict voice-error non-fallback, thread-affine
/// initialisation, and `stop()` can be unit-tested without touching the host
/// OS speech synthesizer (and without triggering macOS's single-registration
/// `MyNSSpeechSynthesizerDelegate` ObjC class).
#[cfg_attr(not(feature = "local-tts"), allow(dead_code))]
pub(crate) trait TtsBackend {
    fn min_rate(&self) -> f32;
    fn max_rate(&self) -> f32;
    fn normal_rate(&self) -> f32;
    fn set_rate(&mut self, rate: f32) -> Result<(), String>;

    fn min_volume(&self) -> f32;
    fn max_volume(&self) -> f32;
    fn normal_volume(&self) -> f32;
    fn set_volume(&mut self, volume: f32) -> Result<(), String>;

    fn list_voices(&mut self) -> Result<Vec<VoiceInfo>, String>;
    fn select_voice(&mut self, voice_id: &str) -> Result<(), String>;
    fn speak(&mut self, text: &str, interrupt: bool) -> Result<(), String>;
    fn stop(&mut self) -> Result<(), String>;
}

// ── Feature-gated implementation ────────────────────────────────────────────

#[cfg(feature = "local-tts")]
mod inner {
    use std::panic::{AssertUnwindSafe, catch_unwind};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, mpsc};
    use std::time::Duration;

    use async_trait::async_trait;
    use tokio::sync::oneshot;
    use tracing::{info, warn};

    use medical_core::error::{AppError, AppResult};
    use medical_core::traits::TtsProvider;
    use medical_core::types::tts::{TtsConfig, VoiceInfo};

    use super::TtsBackend;

    /// Maximum time [`LocalTtsProvider::drop`] waits for the dedicated
    /// `"local-tts"` thread to execute `backend.stop()` and exit. Bounds
    /// teardown so a wedged OS speech engine can never hang shutdown.
    const DROP_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(2);

    /// Internal abstraction over the `tts` crate's native engine so
    /// [`TtsCrateBackend`]'s voice-refresh and cache-invalidation logic is
    /// unit-tested directly on every platform without invoking the host OS
    /// speech synthesizer (or registering macOS's single-use ObjC delegate).
    #[cfg(any(not(target_os = "linux"), test))]
    trait NativeEngine {
        type Voice: Clone;

        fn voice_id(voice: &Self::Voice) -> String;
        fn voice_info(voice: &Self::Voice) -> VoiceInfo;

        fn min_rate(&self) -> f32;
        fn max_rate(&self) -> f32;
        fn normal_rate(&self) -> f32;
        fn set_rate(&mut self, rate: f32) -> Result<(), String>;

        fn min_volume(&self) -> f32;
        fn max_volume(&self) -> f32;
        fn normal_volume(&self) -> f32;
        fn set_volume(&mut self, volume: f32) -> Result<(), String>;

        fn voices(&mut self) -> Result<Vec<Self::Voice>, String>;
        fn set_voice(&mut self, voice: &Self::Voice) -> Result<(), String>;
        fn speak(&mut self, text: &str, interrupt: bool) -> Result<(), String>;
        fn stop(&mut self) -> Result<(), String>;
    }

    #[cfg(not(target_os = "linux"))]
    impl NativeEngine for tts::Tts {
        type Voice = tts::Voice;

        fn voice_id(voice: &Self::Voice) -> String {
            voice.id()
        }

        fn voice_info(voice: &Self::Voice) -> VoiceInfo {
            VoiceInfo {
                id: voice.id(),
                name: voice.name(),
                language: Some(voice.language().to_string()),
                gender: voice.gender().map(|g| format!("{g:?}")),
                preview_url: None,
            }
        }

        fn min_rate(&self) -> f32 {
            tts::Tts::min_rate(self)
        }
        fn max_rate(&self) -> f32 {
            tts::Tts::max_rate(self)
        }
        fn normal_rate(&self) -> f32 {
            tts::Tts::normal_rate(self)
        }
        fn set_rate(&mut self, rate: f32) -> Result<(), String> {
            tts::Tts::set_rate(self, rate)
                .map(|_| ())
                .map_err(|e| e.to_string())
        }

        fn min_volume(&self) -> f32 {
            tts::Tts::min_volume(self)
        }
        fn max_volume(&self) -> f32 {
            tts::Tts::max_volume(self)
        }
        fn normal_volume(&self) -> f32 {
            tts::Tts::normal_volume(self)
        }
        fn set_volume(&mut self, volume: f32) -> Result<(), String> {
            tts::Tts::set_volume(self, volume)
                .map(|_| ())
                .map_err(|e| e.to_string())
        }

        fn voices(&mut self) -> Result<Vec<Self::Voice>, String> {
            tts::Tts::voices(self).map_err(|e| e.to_string())
        }

        fn set_voice(&mut self, voice: &Self::Voice) -> Result<(), String> {
            tts::Tts::set_voice(self, voice).map_err(|e| e.to_string())
        }

        fn speak(&mut self, text: &str, interrupt: bool) -> Result<(), String> {
            // The `tts` crate speaks directly to the audio output device and
            // does not return raw PCM bytes.
            tts::Tts::speak(self, text, interrupt)
                .map(|_| ())
                .map_err(|e| e.to_string())
        }

        fn stop(&mut self) -> Result<(), String> {
            match tts::Tts::stop(self) {
                Ok(_) | Err(tts::Error::UnsupportedFeature) => Ok(()),
                Err(e) => Err(e.to_string()),
            }
        }
    }

    #[cfg(any(not(target_os = "linux"), test))]
    struct TtsCrateBackend<E: NativeEngine> {
        engine: E,
        /// Cached OS voice inventory on the dedicated TTS thread. Refreshed on
        /// every [`TtsBackend::list_voices`] call so newly installed or
        /// uninstalled OS voices take effect without restarting, while
        /// allowing the immediately following [`TtsBackend::select_voice`] to
        /// reuse the fresh list without a second OS enumeration (and
        /// refreshing once automatically on a lookup miss).
        cached_voices: Option<Vec<E::Voice>>,
    }

    #[cfg(not(target_os = "linux"))]
    impl TtsCrateBackend<tts::Tts> {
        fn init_on_thread() -> Result<Self, String> {
            match catch_unwind(AssertUnwindSafe(tts::Tts::default)) {
                Ok(Ok(engine)) => Ok(Self {
                    engine,
                    cached_voices: None,
                }),
                Ok(Err(e)) => Err(format!("Failed to initialise local TTS engine: {e}")),
                Err(_) => Err(
                    "Failed to initialise local TTS engine: Local TTS engine panicked during initialisation"
                        .to_string(),
                ),
            }
        }
    }

    #[cfg(any(not(target_os = "linux"), test))]
    impl<E: NativeEngine> TtsCrateBackend<E> {
        #[cfg(test)]
        fn from_engine(engine: E) -> Self {
            Self {
                engine,
                cached_voices: None,
            }
        }

        fn ensure_voices(&mut self) -> Result<&[E::Voice], String> {
            if self.cached_voices.is_none() {
                let voices = self.engine.voices()?;
                self.cached_voices = Some(voices);
            }
            Ok(self.cached_voices.as_deref().unwrap_or(&[]))
        }

        fn refresh_voices(&mut self) -> Result<&[E::Voice], String> {
            let voices = self.engine.voices()?;
            self.cached_voices = Some(voices);
            Ok(self.cached_voices.as_deref().unwrap_or(&[]))
        }
    }

    #[cfg(any(not(target_os = "linux"), test))]
    impl<E: NativeEngine> TtsBackend for TtsCrateBackend<E> {
        fn min_rate(&self) -> f32 {
            self.engine.min_rate()
        }
        fn max_rate(&self) -> f32 {
            self.engine.max_rate()
        }
        fn normal_rate(&self) -> f32 {
            self.engine.normal_rate()
        }
        fn set_rate(&mut self, rate: f32) -> Result<(), String> {
            self.engine.set_rate(rate)
        }

        fn min_volume(&self) -> f32 {
            self.engine.min_volume()
        }
        fn max_volume(&self) -> f32 {
            self.engine.max_volume()
        }
        fn normal_volume(&self) -> f32 {
            self.engine.normal_volume()
        }
        fn set_volume(&mut self, volume: f32) -> Result<(), String> {
            self.engine.set_volume(volume)
        }

        fn list_voices(&mut self) -> Result<Vec<VoiceInfo>, String> {
            // Always refresh from the OS so newly installed or removed voices
            // are visible immediately without restarting the app, and warm
            // `cached_voices` for the subsequent `select_voice()` call.
            let voices = self.refresh_voices()?;
            Ok(voices.iter().map(E::voice_info).collect())
        }

        fn select_voice(&mut self, voice_id: &str) -> Result<(), String> {
            let found = self
                .ensure_voices()?
                .iter()
                .find(|v| E::voice_id(v) == voice_id)
                .cloned();
            let voice = match found {
                Some(v) => v,
                None => {
                    // Refresh once in case the user installed a voice while
                    // the app was running.
                    self.refresh_voices()?
                        .iter()
                        .find(|v| E::voice_id(v) == voice_id)
                        .cloned()
                        .ok_or_else(|| {
                            format!("Requested TTS voice '{voice_id}' is not available")
                        })?
                }
            };
            if let Err(e) = self.engine.set_voice(&voice) {
                // Invalidate cached voices in case the voice was uninstalled
                // between `list_voices` and `select_voice`.
                self.cached_voices = None;
                return Err(e);
            }
            Ok(())
        }

        fn speak(&mut self, text: &str, interrupt: bool) -> Result<(), String> {
            self.engine.speak(text, interrupt)
        }

        fn stop(&mut self) -> Result<(), String> {
            self.engine.stop()
        }
    }

    /// Reply channel supporting both async (`oneshot`) and synchronous bounded
    /// (`mpsc::SyncSender`) callers without polling delays.
    enum Reply<T> {
        Async(oneshot::Sender<T>),
        Sync(mpsc::SyncSender<T>),
    }

    impl<T> Reply<T> {
        fn send(self, value: T) {
            match self {
                Self::Async(tx) => {
                    let _ = tx.send(value);
                }
                Self::Sync(tx) => {
                    let _ = tx.send(value);
                }
            }
        }
    }

    /// Lightweight in-memory backend backing
    /// [`LocalTtsProvider::new_stop_hook_for_test`].
    struct StopHookTestBackend<F> {
        on_stop: F,
    }

    impl<F> TtsBackend for StopHookTestBackend<F>
    where
        F: FnMut() -> Result<(), String>,
    {
        fn min_rate(&self) -> f32 {
            0.5
        }
        fn max_rate(&self) -> f32 {
            2.0
        }
        fn normal_rate(&self) -> f32 {
            1.0
        }
        fn set_rate(&mut self, _rate: f32) -> Result<(), String> {
            Ok(())
        }
        fn min_volume(&self) -> f32 {
            0.0
        }
        fn max_volume(&self) -> f32 {
            1.0
        }
        fn normal_volume(&self) -> f32 {
            1.0
        }
        fn set_volume(&mut self, _volume: f32) -> Result<(), String> {
            Ok(())
        }
        fn list_voices(&mut self) -> Result<Vec<VoiceInfo>, String> {
            Ok(Vec::new())
        }
        fn select_voice(&mut self, _voice_id: &str) -> Result<(), String> {
            Ok(())
        }
        fn speak(&mut self, _text: &str, _interrupt: bool) -> Result<(), String> {
            Ok(())
        }
        fn stop(&mut self) -> Result<(), String> {
            (self.on_stop)()
        }
    }

    /// A request for the dedicated TTS thread.
    enum TtsCommand {
        Speak {
            text: String,
            rate: f32,
            volume: f32,
            voice: Option<String>,
            done: oneshot::Sender<AppResult<()>>,
        },
        ListVoices {
            done: oneshot::Sender<AppResult<Vec<VoiceInfo>>>,
        },
        Stop {
            done: Reply<AppResult<()>>,
        },
    }

    /// Cross-platform local text-to-speech provider.
    ///
    /// Uses the system's native TTS engine. Note that the `tts` crate
    /// speaks audio directly through the system audio output -- it does
    /// **not** return PCM bytes. The [`synthesize`] method will speak the
    /// text and return an empty byte vector.
    ///
    /// The dedicated `"local-tts"` OS thread is spawned FIRST and initialises
    /// and owns the underlying OS speech engine for its entire lifetime, so
    /// OS speech init and calls keep thread affinity and never run on a tokio
    /// worker thread.
    pub struct LocalTtsProvider {
        cmd_tx: Option<mpsc::Sender<TtsCommand>>,
        /// Wrapped in `std::sync::Mutex` solely so `LocalTtsProvider` remains
        /// `Sync` (required by `TtsProvider: Send + Sync`); only accessed via
        /// `get_mut()` in `Drop`.
        thread_exited: std::sync::Mutex<Option<mpsc::Receiver<()>>>,
        drop_timeout: Duration,
        /// Terminal shutdown seal set by [`Self::stop_and_seal_blocking`].
        /// Prevents any concurrent or already-queued `Speak` from starting
        /// after exit stop has been requested.
        sealed: Arc<AtomicBool>,
        /// Set by [`Drop`] before closing `cmd_tx` so `tts_thread` breaks out
        /// of the command loop immediately instead of draining buffered
        /// `Speak`/`ListVoices` commands before running `backend.stop()`.
        shutting_down: Arc<AtomicBool>,
    }

    impl Drop for LocalTtsProvider {
        fn drop(&mut self) {
            // Signal `tts_thread` to skip any buffered commands and jump
            // straight to `backend.stop()` before closing the channel.
            self.shutting_down.store(true, Ordering::SeqCst);
            // Close the command channel so `tts_thread` wakes from `rx.recv()`,
            // invokes `backend.stop()`, drops the backend, and closes
            // `thread_exited`.
            drop(self.cmd_tx.take());
            if let Ok(slot) = self.thread_exited.get_mut()
                && let Some(exited_rx) = slot.take()
            {
                // Wait briefly so AVFoundation / WinRT / Linux `spd-say -C` /
                // `espeak-ng` child kill+reap actually completes before
                // teardown continues, bounded so a wedged engine never hangs.
                let _ = exited_rx.recv_timeout(self.drop_timeout);
            }
        }
    }

    fn unavailable() -> AppError {
        AppError::tts_provider("Local TTS engine is not available on this platform")
    }

    fn thread_died() -> AppError {
        AppError::tts_provider("Local TTS engine thread has exited")
    }

    fn shutting_down_error() -> AppError {
        AppError::tts_provider("Local TTS is shutting down")
    }

    impl LocalTtsProvider {
        /// Spawn the dedicated `"local-tts"` OS thread, initialise the OS
        /// speech engine ON that thread, and return an error if initialisation
        /// fails (instead of caching a dead provider handle).
        ///
        /// Callers in async contexts should invoke this inside
        /// `tokio::task::spawn_blocking` so waiting on the thread's init
        /// handshake never blocks a Tokio worker.
        pub fn try_new() -> AppResult<Self> {
            #[cfg(target_os = "linux")]
            {
                Self::spawn_with_init(crate::linux_tts::LinuxCliTtsBackend::init_on_thread)
            }
            #[cfg(not(target_os = "linux"))]
            {
                Self::spawn_with_init(TtsCrateBackend::init_on_thread)
            }
        }

        /// Construct a provider backed by an injected [`TtsBackend`] for tests.
        #[cfg(test)]
        pub(crate) fn from_backend<B>(backend: B) -> AppResult<Self>
        where
            B: TtsBackend + Send + 'static,
        {
            Self::spawn_with_init(move || Ok(backend))
        }

        /// Construct a provider backed by a lightweight in-memory test backend
        /// that invokes `on_stop` whenever `stop()` runs (or on drop).
        ///
        /// Intended ONLY for cross-crate shutdown tests (e.g. `src-tauri`'s
        /// `commands::quit` tests) so exit teardown can verify TTS stops
        /// without touching the host OS speech synthesizer.
        #[doc(hidden)]
        pub fn new_stop_hook_for_test<F>(on_stop: F) -> AppResult<Self>
        where
            F: FnMut() -> Result<(), String> + Send + 'static,
        {
            Self::spawn_with_init(move || Ok(StopHookTestBackend { on_stop }))
        }

        /// Create a new local TTS provider.
        ///
        /// If the platform's TTS engine cannot be initialised, logs a warning
        /// and returns a degraded provider whose synthesis calls error. Prefer
        /// [`Self::try_new`] when caching the provider lazily so a transient
        /// init failure does not cache a permanently unavailable handle.
        pub fn new() -> Self {
            match Self::try_new() {
                Ok(provider) => provider,
                Err(e) => {
                    warn!(
                        "Failed to initialise local TTS engine: {e}. Provider will be unavailable."
                    );
                    Self {
                        cmd_tx: None,
                        thread_exited: std::sync::Mutex::new(None),
                        drop_timeout: DROP_SHUTDOWN_TIMEOUT,
                        sealed: Arc::new(AtomicBool::new(false)),
                        shutting_down: Arc::new(AtomicBool::new(false)),
                    }
                }
            }
        }

        /// Best-effort synchronous stop with a bounded timeout, for synchronous
        /// teardown hooks where `.await` is unavailable. Leaves the provider
        /// unsealed so recoverable shutdown refusals keep TTS usable. Never
        /// blocks indefinitely if the OS speech engine is wedged.
        pub fn stop_blocking(&self, timeout: Duration) -> AppResult<()> {
            let tx = self.tx()?;
            let (done_tx, done_rx) = mpsc::sync_channel(1);
            tx.send(TtsCommand::Stop {
                done: Reply::Sync(done_tx),
            })
            .map_err(|_| thread_died())?;
            match done_rx.recv_timeout(timeout) {
                Ok(res) => res,
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    Err(AppError::tts_provider("Local TTS stop timed out"))
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => Err(thread_died()),
            }
        }

        /// Terminal synchronous stop for application exit hooks (such as
        /// Tauri's `RunEvent::Exit`): permanently seals this provider so no
        /// concurrent or already-queued `Speak` command can start speech, then
        /// runs a bounded synchronous `Stop` on the dedicated TTS thread.
        pub fn stop_and_seal_blocking(&self, timeout: Duration) -> AppResult<()> {
            self.sealed.store(true, Ordering::SeqCst);
            self.stop_blocking(timeout)
        }

        fn spawn_with_init<B, F>(init: F) -> AppResult<Self>
        where
            B: TtsBackend + 'static,
            F: FnOnce() -> Result<B, String> + Send + 'static,
        {
            Self::spawn_with_init_timeout(init, DROP_SHUTDOWN_TIMEOUT)
        }

        fn spawn_with_init_timeout<B, F>(init: F, drop_timeout: Duration) -> AppResult<Self>
        where
            B: TtsBackend + 'static,
            F: FnOnce() -> Result<B, String> + Send + 'static,
        {
            let (tx, rx) = mpsc::channel::<TtsCommand>();
            let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<(), String>>(1);
            let (exited_tx, exited_rx) = mpsc::sync_channel::<()>(1);
            let sealed = Arc::new(AtomicBool::new(false));
            let shutting_down = Arc::new(AtomicBool::new(false));
            let thread_sealed = Arc::clone(&sealed);
            let thread_shutting_down = Arc::clone(&shutting_down);

            std::thread::Builder::new()
                .name("local-tts".to_string())
                .spawn(move || {
                    // Dropping `exited_tx` on every exit path (including after
                    // `tts_thread` finishes `backend.stop()` and drops
                    // `backend`) unblocks `LocalTtsProvider::drop`.
                    let _exited_guard = exited_tx;
                    match init() {
                        Ok(backend) => {
                            let _ = ready_tx.send(Ok(()));
                            tts_thread(backend, rx, thread_sealed, thread_shutting_down);
                        }
                        Err(err) => {
                            let _ = ready_tx.send(Err(err));
                        }
                    }
                })
                .map_err(|e| {
                    AppError::tts_provider(format!("Failed to spawn local TTS thread: {e}"))
                })?;

            match ready_rx.recv() {
                Ok(Ok(())) => {
                    info!("Local TTS engine initialised successfully");
                    Ok(Self {
                        cmd_tx: Some(tx),
                        thread_exited: std::sync::Mutex::new(Some(exited_rx)),
                        drop_timeout,
                        sealed,
                        shutting_down,
                    })
                }
                Ok(Err(e)) => Err(AppError::tts_provider(e)),
                Err(_) => Err(AppError::tts_provider(
                    "Local TTS engine thread exited before completing initialisation",
                )),
            }
        }

        fn tx(&self) -> AppResult<&mpsc::Sender<TtsCommand>> {
            self.cmd_tx.as_ref().ok_or_else(unavailable)
        }
    }

    impl Default for LocalTtsProvider {
        fn default() -> Self {
            Self::new()
        }
    }

    /// Own the TTS backend for its whole life on the dedicated `"local-tts"`
    /// thread. Wraps each OS call in `catch_unwind` (protecting unwind builds
    /// against upstream `tts` panics such as `LanguageTag::parse(...).unwrap()`,
    /// so we never lose the thread or attempt a second macOS delegate class
    /// registration).
    fn tts_thread<B: TtsBackend>(
        mut backend: B,
        rx: mpsc::Receiver<TtsCommand>,
        sealed: Arc<AtomicBool>,
        shutting_down: Arc<AtomicBool>,
    ) {
        for cmd in rx {
            if shutting_down.load(Ordering::SeqCst) {
                break;
            }
            match cmd {
                TtsCommand::Speak {
                    text,
                    rate,
                    volume,
                    voice,
                    done,
                } => {
                    if sealed.load(Ordering::SeqCst) {
                        let _ = done.send(Err(shutting_down_error()));
                        continue;
                    }
                    let res = catch_unwind(AssertUnwindSafe(|| {
                        speak_on_thread(&mut backend, &text, rate, volume, voice)
                    }))
                    .unwrap_or_else(|_| {
                        Err(AppError::tts_provider(
                            "Local TTS engine panicked during speech synthesis",
                        ))
                    });
                    let _ = done.send(res);
                }
                TtsCommand::ListVoices { done } => {
                    if sealed.load(Ordering::SeqCst) {
                        let _ = done.send(Err(shutting_down_error()));
                        continue;
                    }
                    let res = catch_unwind(AssertUnwindSafe(|| {
                        backend.list_voices().map_err(|e| {
                            AppError::tts_provider(format!("Failed to list voices: {e}"))
                        })
                    }))
                    .unwrap_or_else(|_| {
                        Err(AppError::tts_provider(
                            "Local TTS engine panicked while listing voices",
                        ))
                    });
                    let _ = done.send(res);
                }
                TtsCommand::Stop { done } => {
                    let res = catch_unwind(AssertUnwindSafe(|| {
                        backend
                            .stop()
                            .map_err(|e| AppError::tts_provider(format!("TTS stop failed: {e}")))
                    }))
                    .unwrap_or_else(|_| {
                        Err(AppError::tts_provider(
                            "Local TTS engine panicked while stopping speech",
                        ))
                    });
                    done.send(res);
                }
            }
        }

        // Channel closed or `shutting_down` signalled (`LocalTtsProvider`
        // dropped; `rx` has already been dropped on loop exit so any skipped
        // buffered commands fail cleanly): stop any active speech before
        // dropping the backend so confidential patient audio never keeps
        // playing after teardown.
        match catch_unwind(AssertUnwindSafe(|| backend.stop())) {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                warn!(error = %e, "Local TTS stop failed during thread shutdown");
            }
            Err(_) => {
                warn!("Local TTS engine panicked while stopping speech during thread shutdown");
            }
        }
        drop(backend);
    }

    /// Scale a "multiplier of normal" value (1.0 = normal) onto the
    /// backend's native `[min, max]` range.
    ///
    /// Non-finite multipliers (`NaN`, `±Inf`) or non-positive values fall back
    /// cleanly to `normal.clamp(min, max)` — in Rust `f32::NAN.clamp(min, max)`
    /// returns `NaN`, which previously bypassed `tts`'s `rate < min || rate > max`
    /// range guard.
    fn scaled_to_native(multiplier: f32, normal: f32, min: f32, max: f32) -> f32 {
        let lo = if min.is_finite() { min } else { 0.0 };
        let hi = if max.is_finite() && max >= lo {
            max
        } else {
            lo
        };
        let safe_normal = if normal.is_finite() {
            normal.clamp(lo, hi)
        } else {
            lo
        };
        if !multiplier.is_finite() {
            return safe_normal;
        }
        (safe_normal * multiplier).clamp(lo, hi)
    }

    fn speak_on_thread<B: TtsBackend>(
        backend: &mut B,
        text: &str,
        rate: f32,
        volume: f32,
        voice_id: Option<String>,
    ) -> AppResult<()> {
        // Select voice FIRST before speaking: if an explicit voice was
        // requested and cannot be found or set, fail cleanly instead of
        // silently speaking in whatever voice remained sticky from the
        // previous utterance (e.g. the other party's language).
        if let Some(voice_id) = voice_id.as_deref() {
            backend.select_voice(voice_id).map_err(|e| {
                warn!("Could not select TTS voice '{voice_id}': {e}");
                AppError::tts_provider(format!("Could not select TTS voice '{voice_id}': {e}"))
            })?;
        }

        // Apply speech rate if supported — TtsConfig's rate is a multiplier
        // of the backend's normal rate, converted to its native scale above.
        let native_rate = scaled_to_native(
            rate,
            backend.normal_rate(),
            backend.min_rate(),
            backend.max_rate(),
        );
        if let Err(e) = backend.set_rate(native_rate) {
            warn!("Could not set TTS rate to {native_rate}: {e}");
        }

        // Apply volume if supported (same multiplier→native conversion).
        let native_volume = scaled_to_native(
            volume,
            backend.normal_volume(),
            backend.min_volume(),
            backend.max_volume(),
        );
        if let Err(e) = backend.set_volume(native_volume) {
            warn!("Could not set TTS volume to {native_volume}: {e}");
        }

        backend
            .speak(text, false)
            .map_err(|e| AppError::tts_provider(format!("TTS speak failed: {e}")))
    }

    #[async_trait]
    impl TtsProvider for LocalTtsProvider {
        fn name(&self) -> &str {
            "local"
        }

        async fn available_voices(&self) -> AppResult<Vec<VoiceInfo>> {
            if self.sealed.load(Ordering::SeqCst) {
                return Err(shutting_down_error());
            }
            let tx = self.tx()?;
            let (done, done_rx) = oneshot::channel();
            tx.send(TtsCommand::ListVoices { done })
                .map_err(|_| thread_died())?;
            done_rx.await.map_err(|_| thread_died())?
        }

        async fn synthesize(&self, text: &str, config: TtsConfig) -> AppResult<Vec<u8>> {
            if self.sealed.load(Ordering::SeqCst) {
                return Err(shutting_down_error());
            }
            let tx = self.tx()?;
            let text_len = text.len();
            let (done, done_rx) = oneshot::channel();
            tx.send(TtsCommand::Speak {
                text: text.to_owned(),
                rate: config.speed,
                volume: config.volume,
                voice: config.voice,
                done,
            })
            .map_err(|_| thread_died())?;
            done_rx.await.map_err(|_| thread_died())??;

            info!(chars = text_len, "Local TTS speaking text");

            // Return empty bytes -- audio is played directly by the OS.
            Ok(Vec::new())
        }

        async fn stop(&self) -> AppResult<()> {
            let tx = self.tx()?;
            let (done, done_rx) = oneshot::channel();
            tx.send(TtsCommand::Stop {
                done: Reply::Async(done),
            })
            .map_err(|_| thread_died())?;
            done_rx.await.map_err(|_| thread_died())?
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::sync::Mutex;
        use std::sync::atomic::AtomicUsize;
        use std::time::Instant;

        struct MockBackend {
            voices: Vec<VoiceInfo>,
            list_calls: Arc<AtomicUsize>,
            speak_calls: Arc<AtomicUsize>,
            stop_calls: Arc<AtomicUsize>,
            fail_set_voice: bool,
            panic_on_stop: bool,
            on_list_voices_entered: Option<mpsc::SyncSender<()>>,
            block_list_voices_until: Option<mpsc::Receiver<()>>,
            on_stop_entered: Option<mpsc::SyncSender<()>>,
            block_stop_until: Option<mpsc::Receiver<()>>,
            last_voice: Option<String>,
            last_rate: Option<f32>,
        }

        impl MockBackend {
            fn new(voices: Vec<VoiceInfo>) -> Self {
                Self {
                    voices,
                    list_calls: Arc::new(AtomicUsize::new(0)),
                    speak_calls: Arc::new(AtomicUsize::new(0)),
                    stop_calls: Arc::new(AtomicUsize::new(0)),
                    fail_set_voice: false,
                    panic_on_stop: false,
                    on_list_voices_entered: None,
                    block_list_voices_until: None,
                    on_stop_entered: None,
                    block_stop_until: None,
                    last_voice: None,
                    last_rate: None,
                }
            }
        }

        impl TtsBackend for MockBackend {
            fn min_rate(&self) -> f32 {
                0.0
            }
            fn max_rate(&self) -> f32 {
                1.0
            }
            fn normal_rate(&self) -> f32 {
                0.5
            }
            fn set_rate(&mut self, rate: f32) -> Result<(), String> {
                self.last_rate = Some(rate);
                Ok(())
            }
            fn min_volume(&self) -> f32 {
                0.0
            }
            fn max_volume(&self) -> f32 {
                1.0
            }
            fn normal_volume(&self) -> f32 {
                1.0
            }
            fn set_volume(&mut self, _volume: f32) -> Result<(), String> {
                Ok(())
            }
            fn list_voices(&mut self) -> Result<Vec<VoiceInfo>, String> {
                self.list_calls.fetch_add(1, Ordering::SeqCst);
                if let Some(tx) = &self.on_list_voices_entered {
                    let _ = tx.try_send(());
                }
                if let Some(rx) = &self.block_list_voices_until {
                    let _ = rx.recv_timeout(Duration::from_secs(5));
                }
                Ok(self.voices.clone())
            }
            fn select_voice(&mut self, voice_id: &str) -> Result<(), String> {
                if self.fail_set_voice {
                    return Err("OS voice error".to_string());
                }
                if self.voices.iter().any(|v| v.id == voice_id) {
                    self.last_voice = Some(voice_id.to_string());
                    Ok(())
                } else {
                    Err(format!("voice '{voice_id}' not found"))
                }
            }
            fn speak(&mut self, _text: &str, _interrupt: bool) -> Result<(), String> {
                self.speak_calls.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
            fn stop(&mut self) -> Result<(), String> {
                self.stop_calls.fetch_add(1, Ordering::SeqCst);
                if let Some(tx) = &self.on_stop_entered {
                    let _ = tx.try_send(());
                }
                if self.panic_on_stop {
                    panic!("simulated OS stop panic");
                }
                if let Some(rx) = &self.block_stop_until {
                    let _ = rx.recv_timeout(Duration::from_secs(5));
                }
                Ok(())
            }
        }

        /// In-memory stand-in for `tts::Tts` so `TtsCrateBackend`'s voice
        /// caching and live-refresh behavior is tested directly without
        /// touching the host OS speech synthesizer.
        struct FakeNativeEngine {
            os_voices: Arc<Mutex<Vec<VoiceInfo>>>,
            voices_calls: Arc<AtomicUsize>,
            set_voice_calls: Arc<AtomicUsize>,
            speak_calls: Arc<AtomicUsize>,
            stop_calls: Arc<AtomicUsize>,
            fail_set_voice: Arc<AtomicBool>,
            last_voice_id: Arc<Mutex<Option<String>>>,
        }

        impl FakeNativeEngine {
            fn new(initial_voices: Vec<VoiceInfo>) -> Self {
                Self {
                    os_voices: Arc::new(Mutex::new(initial_voices)),
                    voices_calls: Arc::new(AtomicUsize::new(0)),
                    set_voice_calls: Arc::new(AtomicUsize::new(0)),
                    speak_calls: Arc::new(AtomicUsize::new(0)),
                    stop_calls: Arc::new(AtomicUsize::new(0)),
                    fail_set_voice: Arc::new(AtomicBool::new(false)),
                    last_voice_id: Arc::new(Mutex::new(None)),
                }
            }
        }

        impl NativeEngine for FakeNativeEngine {
            type Voice = VoiceInfo;

            fn voice_id(voice: &Self::Voice) -> String {
                voice.id.clone()
            }

            fn voice_info(voice: &Self::Voice) -> VoiceInfo {
                voice.clone()
            }

            fn min_rate(&self) -> f32 {
                0.1
            }
            fn max_rate(&self) -> f32 {
                2.0
            }
            fn normal_rate(&self) -> f32 {
                0.5
            }
            fn set_rate(&mut self, _rate: f32) -> Result<(), String> {
                Ok(())
            }

            fn min_volume(&self) -> f32 {
                0.0
            }
            fn max_volume(&self) -> f32 {
                1.0
            }
            fn normal_volume(&self) -> f32 {
                1.0
            }
            fn set_volume(&mut self, _volume: f32) -> Result<(), String> {
                Ok(())
            }

            fn voices(&mut self) -> Result<Vec<Self::Voice>, String> {
                self.voices_calls.fetch_add(1, Ordering::SeqCst);
                Ok(self.os_voices.lock().expect("os_voices").clone())
            }

            fn set_voice(&mut self, voice: &Self::Voice) -> Result<(), String> {
                self.set_voice_calls.fetch_add(1, Ordering::SeqCst);
                if self.fail_set_voice.load(Ordering::SeqCst) {
                    return Err("voice uninstalled".to_string());
                }
                *self.last_voice_id.lock().expect("last_voice_id") = Some(voice.id.clone());
                Ok(())
            }

            fn speak(&mut self, _text: &str, _interrupt: bool) -> Result<(), String> {
                self.speak_calls.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }

            fn stop(&mut self) -> Result<(), String> {
                self.stop_calls.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
        }

        fn sample_voices() -> Vec<VoiceInfo> {
            vec![
                VoiceInfo {
                    id: "voice-en".into(),
                    name: "Samantha".into(),
                    language: Some("en-US".into()),
                    gender: None,
                    preview_url: None,
                },
                VoiceInfo {
                    id: "voice-es".into(),
                    name: "Monica".into(),
                    language: Some("es-ES".into()),
                    gender: None,
                    preview_url: None,
                },
            ]
        }

        #[test]
        fn multiplier_one_is_the_backend_normal_not_its_max() {
            assert_eq!(scaled_to_native(1.0, 0.5, 0.0, 1.0), 0.5);
        }

        #[test]
        fn faster_multipliers_scale_up_and_clamp_to_max() {
            assert_eq!(scaled_to_native(1.5, 0.5, 0.0, 1.0), 0.75);
            assert_eq!(scaled_to_native(2.0, 0.5, 0.0, 1.0), 1.0);
            assert_eq!(scaled_to_native(4.0, 0.5, 0.0, 1.0), 1.0);
        }

        #[test]
        fn identity_scale_passes_the_multiplier_through() {
            assert_eq!(scaled_to_native(1.0, 1.0, 0.0, 2.0), 1.0);
            assert_eq!(scaled_to_native(0.5, 1.0, 0.0, 2.0), 0.5);
        }

        #[test]
        fn non_finite_multipliers_fall_back_to_clamped_normal() {
            for bad in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
                assert_eq!(scaled_to_native(bad, 0.5, 0.1, 1.0), 0.5);
            }
            assert_eq!(scaled_to_native(-1.0, 0.5, 0.1, 1.0), 0.1);
        }

        #[tokio::test]
        async fn backend_initialises_on_dedicated_tts_thread_not_caller_thread() {
            let caller_tid = std::thread::current().id();
            let (tid_tx, tid_rx) = mpsc::channel();
            let provider = LocalTtsProvider::spawn_with_init(move || {
                let _ = tid_tx.send(std::thread::current().id());
                Ok(MockBackend::new(sample_voices()))
            })
            .expect("spawn succeeds");
            let init_tid = tid_rx.recv().expect("init thread id");
            assert_ne!(
                init_tid, caller_tid,
                "OS TTS backend must initialise on the dedicated local-tts thread"
            );
            assert_eq!(provider.available_voices().await.unwrap().len(), 2);
        }

        #[tokio::test]
        async fn init_failure_surfaces_err_instead_of_caching_dead_handle() {
            let err = LocalTtsProvider::spawn_with_init::<MockBackend, _>(|| {
                Err("no speech daemon".to_string())
            })
            .err()
            .expect("init failure must return Err");
            assert!(err.to_string().contains("no speech daemon"), "{err}");
        }

        #[tokio::test]
        async fn missing_voice_errors_and_never_speaks_with_sticky_previous_voice() {
            let mock = MockBackend::new(sample_voices());
            let speak_calls = Arc::clone(&mock.speak_calls);
            let provider = LocalTtsProvider::spawn_with_init(move || Ok(mock)).unwrap();

            // Utterance 1 selects Spanish voice and speaks.
            provider
                .synthesize(
                    "Hola",
                    TtsConfig {
                        voice: Some("voice-es".into()),
                        ..TtsConfig::default()
                    },
                )
                .await
                .expect("valid voice speaks");
            assert_eq!(speak_calls.load(Ordering::SeqCst), 1);

            // Utterance 2 requests a missing voice -> MUST error and MUST NOT speak!
            let err = provider
                .synthesize(
                    "Hello",
                    TtsConfig {
                        voice: Some("voice-nonexistent".into()),
                        ..TtsConfig::default()
                    },
                )
                .await
                .expect_err("missing voice must return Err");
            assert!(err.to_string().contains("voice-nonexistent"), "{err}");
            assert_eq!(
                speak_calls.load(Ordering::SeqCst),
                1,
                "must never fall back to sticky previous voice"
            );
        }

        #[tokio::test]
        async fn set_voice_failure_errors_without_speaking() {
            let mut mock = MockBackend::new(sample_voices());
            mock.fail_set_voice = true;
            let speak_calls = Arc::clone(&mock.speak_calls);
            let provider = LocalTtsProvider::spawn_with_init(move || Ok(mock)).unwrap();

            let err = provider
                .synthesize(
                    "Hello",
                    TtsConfig {
                        voice: Some("voice-en".into()),
                        ..TtsConfig::default()
                    },
                )
                .await
                .expect_err("set_voice failure must error");
            assert!(err.to_string().contains("OS voice error"), "{err}");
            assert_eq!(speak_calls.load(Ordering::SeqCst), 0);
        }

        #[tokio::test]
        async fn stop_forwards_to_backend_on_tts_thread() {
            let mock = MockBackend::new(sample_voices());
            let stop_calls = Arc::clone(&mock.stop_calls);
            let provider = LocalTtsProvider::spawn_with_init(move || Ok(mock)).unwrap();

            provider.stop().await.expect("stop succeeds");
            assert_eq!(stop_calls.load(Ordering::SeqCst), 1);
        }

        #[tokio::test]
        async fn dropping_provider_stops_playback_before_drop_returns() {
            let mock = MockBackend::new(sample_voices());
            let stop_calls = Arc::clone(&mock.stop_calls);
            let provider = LocalTtsProvider::from_backend(mock).unwrap();

            provider
                .synthesize(
                    "Confidential patient instruction",
                    TtsConfig {
                        voice: Some("voice-en".into()),
                        ..TtsConfig::default()
                    },
                )
                .await
                .expect("speak succeeds");
            assert_eq!(stop_calls.load(Ordering::SeqCst), 0);

            drop(provider);
            assert_eq!(
                stop_calls.load(Ordering::SeqCst),
                1,
                "dropping LocalTtsProvider must stop playback on tts_thread before returning"
            );
        }

        #[test]
        fn dropping_provider_catches_backend_stop_panic() {
            let mut mock = MockBackend::new(sample_voices());
            mock.panic_on_stop = true;
            let stop_calls = Arc::clone(&mock.stop_calls);
            let provider = LocalTtsProvider::from_backend(mock).unwrap();

            drop(provider);
            assert_eq!(stop_calls.load(Ordering::SeqCst), 1);
        }

        #[test]
        fn dropping_provider_is_bounded_when_backend_stop_hangs() {
            let (entered_stop_tx, entered_stop_rx) = mpsc::sync_channel(1);
            let (release_tx, release_rx) = mpsc::channel();
            let mut mock = MockBackend::new(sample_voices());
            mock.on_stop_entered = Some(entered_stop_tx);
            mock.block_stop_until = Some(release_rx);
            let stop_calls = Arc::clone(&mock.stop_calls);
            let provider = LocalTtsProvider::spawn_with_init_timeout(
                move || Ok(mock),
                Duration::from_millis(80),
            )
            .unwrap();

            let start = Instant::now();
            drop(provider);
            let elapsed = start.elapsed();

            assert!(
                elapsed < Duration::from_secs(1),
                "Drop must be bounded when backend stop hangs (took {elapsed:?})"
            );
            assert!(
                entered_stop_rx.recv_timeout(Duration::from_secs(2)).is_ok(),
                "tts_thread must invoke backend.stop() during teardown"
            );
            assert_eq!(stop_calls.load(Ordering::SeqCst), 1);
            let _ = release_tx.send(());
        }

        #[test]
        fn dropping_provider_skips_buffered_speak_and_still_stops_backend() {
            let (entered_list_tx, entered_list_rx) = mpsc::sync_channel(1);
            let (release_list_tx, release_list_rx) = mpsc::channel();
            let mut mock = MockBackend::new(sample_voices());
            mock.on_list_voices_entered = Some(entered_list_tx);
            mock.block_list_voices_until = Some(release_list_rx);
            let speak_calls = Arc::clone(&mock.speak_calls);
            let stop_calls = Arc::clone(&mock.stop_calls);
            let provider = LocalTtsProvider::from_backend(mock).unwrap();

            // Occupy `tts_thread` in `list_voices` so the following `Speak` is
            // guaranteed to sit buffered in `rx` when `Drop` executes.
            let (list_done_tx, _list_done_rx) = oneshot::channel();
            provider
                .tx()
                .unwrap()
                .send(TtsCommand::ListVoices { done: list_done_tx })
                .unwrap();
            assert!(
                entered_list_rx.recv_timeout(Duration::from_secs(2)).is_ok(),
                "tts_thread must enter list_voices"
            );

            let (speak_done_tx, mut speak_done_rx) = oneshot::channel();
            provider
                .tx()
                .unwrap()
                .send(TtsCommand::Speak {
                    text: "Buffered PHI that must never play on drop".to_string(),
                    rate: 1.0,
                    volume: 1.0,
                    voice: Some("voice-en".to_string()),
                    done: speak_done_tx,
                })
                .unwrap();

            let shutting_down = Arc::clone(&provider.shutting_down);
            let drop_handle = std::thread::spawn(move || drop(provider));

            let deadline = Instant::now() + Duration::from_secs(2);
            while !shutting_down.load(Ordering::SeqCst) {
                assert!(
                    Instant::now() < deadline,
                    "Drop must set shutting_down promptly"
                );
                std::thread::sleep(Duration::from_millis(1));
            }

            let _ = release_list_tx.send(());
            drop_handle.join().expect("Drop completed");

            assert_eq!(
                speak_calls.load(Ordering::SeqCst),
                0,
                "buffered Speak must be skipped when LocalTtsProvider drops"
            );
            assert_eq!(
                stop_calls.load(Ordering::SeqCst),
                1,
                "backend.stop() must still run on drop after skipping buffered commands"
            );
            assert!(
                speak_done_rx.try_recv().is_err(),
                "skipped buffered Speak must not send Ok(())"
            );
        }

        #[tokio::test]
        async fn stop_and_stop_blocking_leave_provider_unsealed_for_recoverable_shutdown() {
            let mock = MockBackend::new(sample_voices());
            let speak_calls = Arc::clone(&mock.speak_calls);
            let stop_calls = Arc::clone(&mock.stop_calls);
            let provider = LocalTtsProvider::from_backend(mock).unwrap();

            provider.stop().await.expect("async stop succeeds");
            provider
                .stop_blocking(Duration::from_secs(1))
                .expect("stop_blocking succeeds");
            assert_eq!(stop_calls.load(Ordering::SeqCst), 2);

            provider
                .synthesize(
                    "Usable after recoverable stop",
                    TtsConfig {
                        voice: Some("voice-en".into()),
                        ..TtsConfig::default()
                    },
                )
                .await
                .expect("unsealed provider remains usable after stop/stop_blocking");
            assert_eq!(speak_calls.load(Ordering::SeqCst), 1);
        }

        #[tokio::test]
        async fn stop_and_seal_blocking_rejects_queued_and_subsequent_speak_and_stops_backend() {
            let (entered_list_tx, entered_list_rx) = mpsc::sync_channel(1);
            let (release_list_tx, release_list_rx) = mpsc::channel();
            let mut mock = MockBackend::new(sample_voices());
            mock.on_list_voices_entered = Some(entered_list_tx);
            mock.block_list_voices_until = Some(release_list_rx);
            let speak_calls = Arc::clone(&mock.speak_calls);
            let stop_calls = Arc::clone(&mock.stop_calls);
            let provider = Arc::new(LocalTtsProvider::from_backend(mock).unwrap());

            // 1. Hold `tts_thread` inside `list_voices` and enqueue a racing
            //    `Speak` command ahead of `stop_and_seal_blocking`.
            let (list_done_tx, _list_done_rx) = oneshot::channel();
            provider
                .tx()
                .unwrap()
                .send(TtsCommand::ListVoices { done: list_done_tx })
                .unwrap();
            assert!(
                entered_list_rx.recv_timeout(Duration::from_secs(2)).is_ok(),
                "tts_thread must enter list_voices"
            );

            let (queued_speak_tx, queued_speak_rx) = oneshot::channel();
            provider
                .tx()
                .unwrap()
                .send(TtsCommand::Speak {
                    text: "Racing PHI queued before exit".to_string(),
                    rate: 1.0,
                    volume: 1.0,
                    voice: Some("voice-en".to_string()),
                    done: queued_speak_tx,
                })
                .unwrap();

            // 2. Call `stop_and_seal_blocking` from another thread (mirrors
            //    `RunEvent::Exit` on the main thread) and release `list_voices`
            //    once `sealed` is set.
            let seal_provider = Arc::clone(&provider);
            let seal_handle = std::thread::spawn(move || {
                seal_provider.stop_and_seal_blocking(Duration::from_secs(2))
            });

            let deadline = Instant::now() + Duration::from_secs(2);
            while !provider.sealed.load(Ordering::SeqCst) {
                assert!(
                    Instant::now() < deadline,
                    "stop_and_seal_blocking must set sealed immediately"
                );
                std::thread::sleep(Duration::from_millis(1));
            }
            let _ = release_list_tx.send(());

            seal_handle
                .join()
                .expect("seal thread joined")
                .expect("stop_and_seal_blocking succeeds");

            let queued_err = queued_speak_rx
                .await
                .expect("queued Speak receives rejection")
                .expect_err("queued Speak must be rejected once sealed");
            assert!(
                queued_err.to_string().contains("shutting down"),
                "got: {queued_err}"
            );
            assert_eq!(
                speak_calls.load(Ordering::SeqCst),
                0,
                "queued Speak must never reach backend.speak() once sealed"
            );
            assert_eq!(stop_calls.load(Ordering::SeqCst), 1);

            // 3. Subsequent `synthesize()` fails immediately without reaching
            //    the backend.
            let late_err = provider
                .synthesize(
                    "Late PHI after exit seal",
                    TtsConfig {
                        voice: Some("voice-en".into()),
                        ..TtsConfig::default()
                    },
                )
                .await
                .expect_err("synthesize after stop_and_seal_blocking must error");
            assert!(
                late_err.to_string().contains("shutting down"),
                "got: {late_err}"
            );
            assert_eq!(speak_calls.load(Ordering::SeqCst), 0);
        }

        #[test]
        fn stop_blocking_stops_backend_and_bounds_wedged_engine() {
            let mock = MockBackend::new(sample_voices());
            let stop_calls = Arc::clone(&mock.stop_calls);
            let provider = LocalTtsProvider::from_backend(mock).unwrap();

            provider
                .stop_blocking(Duration::from_secs(1))
                .expect("stop_blocking succeeds");
            assert_eq!(stop_calls.load(Ordering::SeqCst), 1);
            drop(provider);

            // Wedged engine: stop_blocking times out cleanly without hanging.
            let (release_tx, release_rx) = mpsc::channel();
            let mut wedged = MockBackend::new(sample_voices());
            wedged.block_stop_until = Some(release_rx);
            let wedged_provider = LocalTtsProvider::spawn_with_init_timeout(
                move || Ok(wedged),
                Duration::from_millis(50),
            )
            .unwrap();
            let start = Instant::now();
            let err = wedged_provider
                .stop_blocking(Duration::from_millis(80))
                .expect_err("wedged stop_blocking must time out");
            assert!(err.to_string().contains("timed out"), "{err}");
            assert!(
                start.elapsed() < Duration::from_secs(1),
                "stop_blocking must respect timeout bound"
            );
            let _ = release_tx.send(());
        }

        #[tokio::test]
        async fn native_backend_list_voices_reflects_newly_installed_and_removed_voices_without_restart()
         {
            let initial = vec![VoiceInfo {
                id: "voice-en".into(),
                name: "Samantha".into(),
                language: Some("en-US".into()),
                gender: None,
                preview_url: None,
            }];
            let engine = FakeNativeEngine::new(initial);
            let os_voices = Arc::clone(&engine.os_voices);
            let voices_calls = Arc::clone(&engine.voices_calls);
            let speak_calls = Arc::clone(&engine.speak_calls);
            let last_voice_id = Arc::clone(&engine.last_voice_id);

            let backend = TtsCrateBackend::from_engine(engine);
            let provider = LocalTtsProvider::from_backend(backend).unwrap();

            // First call sees only English.
            let v1 = provider.available_voices().await.expect("initial list");
            assert_eq!(v1.len(), 1);
            assert_eq!(v1[0].id, "voice-en");
            assert_eq!(voices_calls.load(Ordering::SeqCst), 1);

            // Clinician installs an Arabic voice in OS settings while app stays open.
            os_voices.lock().unwrap().push(VoiceInfo {
                id: "voice-ar".into(),
                name: "Majed".into(),
                language: Some("ar-SA".into()),
                gender: None,
                preview_url: None,
            });

            // Second `available_voices()` MUST return the newly installed voice without restart.
            let v2 = provider.available_voices().await.expect("refreshed list");
            assert_eq!(v2.len(), 2);
            assert!(v2.iter().any(|v| v.id == "voice-ar"));
            assert_eq!(voices_calls.load(Ordering::SeqCst), 2);

            // Immediately speaking with the newly discovered voice hits the warm cache
            // updated by `list_voices()` (no redundant third OS enumeration).
            provider
                .synthesize(
                    "مرحبا",
                    TtsConfig {
                        voice: Some("voice-ar".into()),
                        ..TtsConfig::default()
                    },
                )
                .await
                .expect("speak with newly installed voice succeeds");
            assert_eq!(speak_calls.load(Ordering::SeqCst), 1);
            assert_eq!(last_voice_id.lock().unwrap().as_deref(), Some("voice-ar"));
            assert_eq!(
                voices_calls.load(Ordering::SeqCst),
                2,
                "select_voice after list_voices should reuse the freshly refreshed cache"
            );

            // User uninstalls the English voice at runtime -> disappears immediately on next list.
            os_voices.lock().unwrap().retain(|v| v.id != "voice-en");
            let v3 = provider
                .available_voices()
                .await
                .expect("post-uninstall list");
            assert_eq!(v3.len(), 1);
            assert_eq!(v3[0].id, "voice-ar");
            assert_eq!(voices_calls.load(Ordering::SeqCst), 3);
        }

        #[tokio::test]
        async fn native_backend_select_voice_refreshes_on_miss_and_invalidates_on_set_voice_error()
        {
            let initial = vec![VoiceInfo {
                id: "voice-en".into(),
                name: "Samantha".into(),
                language: Some("en-US".into()),
                gender: None,
                preview_url: None,
            }];
            let engine = FakeNativeEngine::new(initial);
            let os_voices = Arc::clone(&engine.os_voices);
            let voices_calls = Arc::clone(&engine.voices_calls);
            let fail_set_voice = Arc::clone(&engine.fail_set_voice);

            let backend = TtsCrateBackend::from_engine(engine);
            let provider = LocalTtsProvider::from_backend(backend).unwrap();

            // Prime cache with `voice-en`.
            let _ = provider.available_voices().await.unwrap();
            assert_eq!(voices_calls.load(Ordering::SeqCst), 1);

            // Install `voice-fr` and call `synthesize` directly without `available_voices()`.
            os_voices.lock().unwrap().push(VoiceInfo {
                id: "voice-fr".into(),
                name: "Thomas".into(),
                language: Some("fr-FR".into()),
                gender: None,
                preview_url: None,
            });
            provider
                .synthesize(
                    "Bonjour",
                    TtsConfig {
                        voice: Some("voice-fr".into()),
                        ..TtsConfig::default()
                    },
                )
                .await
                .expect("select_voice must refresh on cache miss");
            assert_eq!(voices_calls.load(Ordering::SeqCst), 2);

            // Simulate OS rejecting `set_voice` (e.g. uninstalled mid-flight):
            // cache must be invalidated so the next `select_voice` re-queries the OS.
            fail_set_voice.store(true, Ordering::SeqCst);
            assert!(
                provider
                    .synthesize(
                        "Bonjour",
                        TtsConfig {
                            voice: Some("voice-fr".into()),
                            ..TtsConfig::default()
                        },
                    )
                    .await
                    .is_err()
            );
            fail_set_voice.store(false, Ordering::SeqCst);
            provider
                .synthesize(
                    "Bonjour",
                    TtsConfig {
                        voice: Some("voice-fr".into()),
                        ..TtsConfig::default()
                    },
                )
                .await
                .expect("subsequent select_voice succeeds after cache invalidation");
            assert_eq!(
                voices_calls.load(Ordering::SeqCst),
                3,
                "set_voice error must invalidate cached_voices so next lookup queries OS"
            );
        }
    }
}

#[cfg(feature = "local-tts")]
pub use inner::LocalTtsProvider;

// ── Stub when feature is disabled ────────────────────────────────────────────

#[cfg(not(feature = "local-tts"))]
pub struct LocalTtsProvider;

#[cfg(not(feature = "local-tts"))]
impl LocalTtsProvider {
    /// Attempt to initialise the local TTS engine (always errors when the
    /// `local-tts` feature is disabled).
    pub fn try_new() -> medical_core::error::AppResult<Self> {
        Err(stub_unavailable())
    }

    /// Create a stub local TTS provider (feature `local-tts` is disabled).
    ///
    /// The returned provider does nothing — it exists only so that
    /// downstream code can reference [`LocalTtsProvider`] unconditionally.
    pub fn new() -> Self {
        Self
    }

    /// Best-effort synchronous stop (no-op when `local-tts` is disabled).
    pub fn stop_blocking(
        &self,
        _timeout: std::time::Duration,
    ) -> medical_core::error::AppResult<()> {
        Ok(())
    }

    /// Terminal synchronous stop and seal (no-op when `local-tts` is disabled).
    pub fn stop_and_seal_blocking(
        &self,
        _timeout: std::time::Duration,
    ) -> medical_core::error::AppResult<()> {
        Ok(())
    }
}

#[cfg(not(feature = "local-tts"))]
impl Default for LocalTtsProvider {
    fn default() -> Self {
        Self::new()
    }
}

/// The stub implements the full trait surface (with errors) so downstream
/// code — e.g. the Translate tab's `translation_speak` — compiles and gets
/// a clear runtime message instead of a build failure when the `local-tts`
/// feature is disabled.
#[cfg(not(feature = "local-tts"))]
#[async_trait::async_trait]
impl medical_core::traits::TtsProvider for LocalTtsProvider {
    fn name(&self) -> &str {
        "local"
    }

    async fn available_voices(
        &self,
    ) -> medical_core::error::AppResult<Vec<medical_core::types::tts::VoiceInfo>> {
        Err(stub_unavailable())
    }

    async fn synthesize(
        &self,
        _text: &str,
        _config: medical_core::types::tts::TtsConfig,
    ) -> medical_core::error::AppResult<Vec<u8>> {
        Err(stub_unavailable())
    }
}

#[cfg(not(feature = "local-tts"))]
fn stub_unavailable() -> medical_core::error::AppError {
    medical_core::error::AppError::tts_provider(
        "Read-aloud speech is not compiled into this build".to_string(),
    )
}

#[cfg(all(test, not(feature = "local-tts")))]
mod stub_tests {
    use super::*;
    use medical_core::traits::TtsProvider;

    #[tokio::test]
    async fn stub_errors_clearly_on_both_trait_methods_and_stop_is_noop() {
        assert!(LocalTtsProvider::try_new().is_err());
        let provider = LocalTtsProvider::new();
        assert_eq!(provider.name(), "local");

        let voices_err = provider.available_voices().await.unwrap_err();
        let speak_err = provider
            .synthesize("", medical_core::types::tts::TtsConfig::default())
            .await
            .unwrap_err();
        assert!(
            voices_err
                .to_string()
                .contains("not compiled into this build"),
            "got: {voices_err}"
        );
        assert!(
            speak_err
                .to_string()
                .contains("not compiled into this build"),
            "got: {speak_err}"
        );
        assert!(provider.stop().await.is_ok());
        assert!(
            provider
                .stop_blocking(std::time::Duration::from_millis(50))
                .is_ok()
        );
        assert!(
            provider
                .stop_and_seal_blocking(std::time::Duration::from_millis(50))
                .is_ok()
        );
    }
}
