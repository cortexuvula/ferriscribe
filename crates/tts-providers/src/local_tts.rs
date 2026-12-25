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
    use std::sync::mpsc;

    use async_trait::async_trait;
    use tokio::sync::oneshot;
    use tracing::{info, warn};

    use medical_core::error::{AppError, AppResult};
    use medical_core::traits::TtsProvider;
    use medical_core::types::tts::{TtsConfig, VoiceInfo};

    use super::TtsBackend;

    #[cfg(not(target_os = "linux"))]
    struct TtsCrateBackend {
        engine: tts::Tts,
        /// Cached OS voice inventory on the dedicated TTS thread. Avoids
        /// re-enumerating `AVSpeechSynthesisVoice.speechVoices` /
        /// `SpeechSynthesizer::AllVoices()` on every utterance; refreshed once
        /// automatically on a voice-ID lookup miss.
        cached_voices: Option<Vec<tts::Voice>>,
    }

    #[cfg(not(target_os = "linux"))]
    impl TtsCrateBackend {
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

        fn ensure_voices(&mut self) -> Result<&[tts::Voice], String> {
            if self.cached_voices.is_none() {
                let voices = self.engine.voices().map_err(|e| e.to_string())?;
                self.cached_voices = Some(voices);
            }
            Ok(self.cached_voices.as_deref().unwrap_or(&[]))
        }

        fn refresh_voices(&mut self) -> Result<&[tts::Voice], String> {
            let voices = self.engine.voices().map_err(|e| e.to_string())?;
            self.cached_voices = Some(voices);
            Ok(self.cached_voices.as_deref().unwrap_or(&[]))
        }
    }

    #[cfg(not(target_os = "linux"))]
    impl TtsBackend for TtsCrateBackend {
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
            self.engine
                .set_rate(rate)
                .map(|_| ())
                .map_err(|e| e.to_string())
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
            self.engine
                .set_volume(volume)
                .map(|_| ())
                .map_err(|e| e.to_string())
        }

        fn list_voices(&mut self) -> Result<Vec<VoiceInfo>, String> {
            let voices = self.ensure_voices()?;
            Ok(voices
                .iter()
                .map(|v| VoiceInfo {
                    id: v.id(),
                    name: v.name(),
                    language: Some(v.language().to_string()),
                    gender: v.gender().map(|g| format!("{g:?}")),
                    preview_url: None,
                })
                .collect())
        }

        fn select_voice(&mut self, voice_id: &str) -> Result<(), String> {
            let found = self
                .ensure_voices()?
                .iter()
                .find(|v| v.id() == voice_id)
                .cloned();
            let voice = match found {
                Some(v) => v,
                None => {
                    // Refresh once in case the user installed a voice while
                    // the app was running.
                    self.refresh_voices()?
                        .iter()
                        .find(|v| v.id() == voice_id)
                        .cloned()
                        .ok_or_else(|| {
                            format!("Requested TTS voice '{voice_id}' is not available")
                        })?
                }
            };
            self.engine.set_voice(&voice).map_err(|e| e.to_string())
        }

        fn speak(&mut self, text: &str, interrupt: bool) -> Result<(), String> {
            // The `tts` crate speaks directly to the audio output device and
            // does not return raw PCM bytes.
            self.engine
                .speak(text, interrupt)
                .map(|_| ())
                .map_err(|e| e.to_string())
        }

        fn stop(&mut self) -> Result<(), String> {
            match self.engine.stop() {
                Ok(_) | Err(tts::Error::UnsupportedFeature) => Ok(()),
                Err(e) => Err(e.to_string()),
            }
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
            done: oneshot::Sender<AppResult<()>>,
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
    }

    fn unavailable() -> AppError {
        AppError::tts_provider("Local TTS engine is not available on this platform")
    }

    fn thread_died() -> AppError {
        AppError::tts_provider("Local TTS engine thread has exited")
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
                    Self { cmd_tx: None }
                }
            }
        }

        fn spawn_with_init<B, F>(init: F) -> AppResult<Self>
        where
            B: TtsBackend + 'static,
            F: FnOnce() -> Result<B, String> + Send + 'static,
        {
            let (tx, rx) = mpsc::channel::<TtsCommand>();
            let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<(), String>>(1);

            std::thread::Builder::new()
                .name("local-tts".to_string())
                .spawn(move || match init() {
                    Ok(backend) => {
                        let _ = ready_tx.send(Ok(()));
                        tts_thread(backend, rx);
                    }
                    Err(err) => {
                        let _ = ready_tx.send(Err(err));
                    }
                })
                .map_err(|e| {
                    AppError::tts_provider(format!("Failed to spawn local TTS thread: {e}"))
                })?;

            match ready_rx.recv() {
                Ok(Ok(())) => {
                    info!("Local TTS engine initialised successfully");
                    Ok(Self { cmd_tx: Some(tx) })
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
    fn tts_thread<B: TtsBackend>(mut backend: B, rx: mpsc::Receiver<TtsCommand>) {
        for cmd in rx {
            match cmd {
                TtsCommand::Speak {
                    text,
                    rate,
                    volume,
                    voice,
                    done,
                } => {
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
                    let _ = done.send(res);
                }
            }
        }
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
            let tx = self.tx()?;
            let (done, done_rx) = oneshot::channel();
            tx.send(TtsCommand::ListVoices { done })
                .map_err(|_| thread_died())?;
            done_rx.await.map_err(|_| thread_died())?
        }

        async fn synthesize(&self, text: &str, config: TtsConfig) -> AppResult<Vec<u8>> {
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
            tx.send(TtsCommand::Stop { done })
                .map_err(|_| thread_died())?;
            done_rx.await.map_err(|_| thread_died())?
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct MockBackend {
            voices: Vec<VoiceInfo>,
            cached: bool,
            list_calls: Arc<AtomicUsize>,
            speak_calls: Arc<AtomicUsize>,
            stop_calls: Arc<AtomicUsize>,
            fail_set_voice: bool,
            last_voice: Option<String>,
            last_rate: Option<f32>,
        }

        impl MockBackend {
            fn new(voices: Vec<VoiceInfo>) -> Self {
                Self {
                    voices,
                    cached: false,
                    list_calls: Arc::new(AtomicUsize::new(0)),
                    speak_calls: Arc::new(AtomicUsize::new(0)),
                    stop_calls: Arc::new(AtomicUsize::new(0)),
                    fail_set_voice: false,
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
                if !self.cached {
                    self.list_calls.fetch_add(1, Ordering::SeqCst);
                    self.cached = true;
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
    /// `local-tts` feature is disabled, matching the Linux stub contract).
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
    }
}
