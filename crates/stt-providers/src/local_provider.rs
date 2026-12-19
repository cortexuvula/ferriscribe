//! `LocalSttProvider` — the single `SttProvider` implementation for local inference.
//!
//! Orchestrates the full local pipeline:
//! 1. Resample to 16 kHz mono via [`crate::audio_prep`]
//! 2. Whisper transcription via [`crate::whisper::WhisperTranscriber`] (whisper-rs, Metal GPU on macOS)
//! 3. Optional pyannote speaker diarization via [`crate::diarization::SpeakerDiarizer`]
//! 4. Merge segments with speaker labels via [`crate::merge`]
//!
//! Audio preprocessing (resample/trim), Whisper, and diarization all run
//! inside `tokio::task::spawn_blocking` to avoid blocking the async runtime.
//! Cancellation is checked before and after each blocking stage — whisper-rs
//! does not support mid-inference interrupt callbacks.

use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use futures_core::Stream;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

use medical_core::error::{AppError, AppResult};
use medical_core::traits::SttProvider;
use medical_core::types::{
    AudioData, AudioStream, SttConfig, Transcript, TranscriptChunk, TranscriptSegment,
};

use crate::audio_prep;
use crate::diarization::SpeakerDiarizer;
use crate::merge;
use crate::whisper::{WhisperContextCache, WhisperTranscriber, load_whisper_context};

/// Cap CPU diarization workers when running concurrently with Metal Whisper on
/// macOS so GPU host command threads and UI responsiveness are never starved.
#[cfg(target_os = "macos")]
const LOCAL_MACOS_DIARIZER_MAX_WORKERS: usize = 4;

/// Local speech-to-text provider using whisper-rs + pyannote diarization.
///
/// Implements [`medical_core::traits::SttProvider`] by running Whisper locally
/// via whisper-rs and optionally running pyannote diarization on the same
/// audio buffer. All blocking inference runs inside `spawn_blocking`.
///
/// # Model Paths
///
/// - `whisper_model_path` — path to a `ggml-*.bin` whisper.cpp model file
/// - `segmentation_model_path` — path to `segmentation-3.0.onnx` (pyannote VAD)
/// - `embedding_model_path` — path to `wespeaker_en_voxceleb_CAM++.onnx`
///
/// Diarization is silently skipped if either pyannote model is missing.
///
/// The whisper model is loaded once into a [`WhisperContextCache`] (at
/// first transcription or `prewarm`) and reused across calls — the per-call
/// cost used to include the full model load (~1-2 s for base, ~5 s for
/// large-v3-turbo), which dominated short utterances like the translate
/// tab's.
pub struct LocalSttProvider {
    whisper_model_path: PathBuf,
    segmentation_model_path: PathBuf,
    embedding_model_path: PathBuf,
    whisper_cache: Arc<WhisperContextCache<whisper_rs::WhisperContext>>,
}

impl LocalSttProvider {
    /// Create a new local STT provider with the given model paths and a
    /// fresh (empty) whisper context cache.
    ///
    /// No models are loaded at construction time — Whisper and pyannote
    /// models are loaded lazily inside `transcribe()` via `spawn_blocking`,
    /// or early via `prewarm()`.
    pub fn new(
        whisper_model_path: PathBuf,
        segmentation_model_path: PathBuf,
        embedding_model_path: PathBuf,
    ) -> Self {
        Self {
            whisper_model_path,
            segmentation_model_path,
            embedding_model_path,
            whisper_cache: Arc::new(WhisperContextCache::new(Arc::new(load_whisper_context))),
        }
    }

    /// Drop the cached whisper context (and any idle ONNX diarizer session
    /// pool) when they have gone `max_idle` without use — frees resident model
    /// weights after a translation/recording session ends.
    pub fn evict_if_idle(&self, max_idle: std::time::Duration) -> bool {
        let whisper_evicted = self.whisper_cache.evict_if_idle(max_idle);
        let diarizer_evicted = crate::diarization::evict_diarizer_cache_if_idle(max_idle);
        whisper_evicted || diarizer_evicted
    }
}

#[async_trait]
impl SttProvider for LocalSttProvider {
    fn name(&self) -> &str {
        "local"
    }

    fn supports_streaming(&self) -> bool {
        false
    }

    fn supports_diarization(&self) -> bool {
        crate::models::is_downloaded_file(&self.segmentation_model_path)
            && crate::models::is_downloaded_file(&self.embedding_model_path)
    }

    async fn transcribe(
        &self,
        audio: AudioData,
        config: SttConfig,
        cancel: CancellationToken,
    ) -> AppResult<Transcript> {
        // Pre-check: bail immediately if the caller already cancelled.
        // whisper-rs running inside spawn_blocking is not interruptible
        // mid-pass without callback plumbing (out of scope), so the best we
        // can do is check before/after the blocking model invocation.
        if cancel.is_cancelled() {
            return Err(AppError::Cancelled);
        }

        if !self.whisper_model_path.exists() {
            return Err(AppError::stt_provider(format!(
                "Whisper model not found at {}. Download a model in Settings → Audio / STT.",
                self.whisper_model_path.display()
            )));
        }

        let duration = audio.duration_seconds();

        // Stage 1: resample to 16 kHz mono, boost quiet input, and trim
        // trailing silence on the blocking pool. Wrapped in `Arc` so Whisper
        // and diarization share the 16 kHz f32 buffer zero-copy (and without
        // a redundant f32 → i16 → f32 round-trip).
        let audio_16k = Arc::new(
            tokio::task::spawn_blocking(move || {
                let mut audio_16k_raw = audio_prep::to_16k_mono_f32(&audio);
                // Boost quiet input first: the silence gate below is absolute, so
                // a low-level recording would otherwise be trimmed to a 0.5 s stub.
                let gain = audio_prep::boost_quiet_audio(&mut audio_16k_raw);
                if gain > 1.0 {
                    tracing::info!(gain, "boosted quiet recording before silence gate");
                }
                audio_prep::trim_trailing_silence(&audio_16k_raw, audio_prep::SILENCE_RMS)
            })
            .await
            .map_err(|e| AppError::stt_provider(format!("Audio prep task panicked: {e}")))?,
        );

        if cancel.is_cancelled() {
            return Err(AppError::Cancelled);
        }

        // Stage 2+3: Whisper transcription + optional pyannote diarization.
        //
        // On macOS, Whisper executes on the Metal GPU while pyannote/CAM++
        // execute on CPU, so we run both concurrently via `tokio::join!` with
        // diarization capped to 4 workers (`Some(4)`) to avoid starving Metal
        // command-buffer/OS host threads. On non-macOS CPU-only builds, keep
        // them sequential to avoid CPU oversubscription.
        let whisper_path = self.whisper_model_path.clone();
        let whisper_cache = Arc::clone(&self.whisper_cache);
        let language = config.language.clone();
        let best_of = config.best_of;
        let no_context = config.no_context;

        let models_available = self.supports_diarization();
        let should_diarize = config.diarize && models_available;
        if config.diarize && !models_available {
            warn!("Diarization requested but models not found — skipping");
        }

        let (whisper_segments, speaker_turns, diarization_attempted, diarization_failed) = {
            #[cfg(target_os = "macos")]
            {
                let diar_cancel = cancel.child_token();
                let diar_cancel_on_whisper_err = diar_cancel.clone();
                let audio_for_whisper = Arc::clone(&audio_16k);

                let whisper_fut = async move {
                    let res = tokio::task::spawn_blocking(move || {
                        let transcriber = WhisperTranscriber::new(whisper_path, whisper_cache);
                        transcriber.transcribe(
                            &audio_for_whisper,
                            language.as_deref(),
                            best_of,
                            no_context,
                        )
                    })
                    .await
                    .map_err(|e| AppError::stt_provider(format!("Whisper task panicked: {e}")))
                    .and_then(|r| r);
                    if res.is_err() {
                        diar_cancel_on_whisper_err.cancel();
                    }
                    res
                };

                let diar_fut = async {
                    if !should_diarize {
                        return (Vec::new(), false, None);
                    }
                    let seg_path = self.segmentation_model_path.clone();
                    let emb_path = self.embedding_model_path.clone();
                    let max_speakers = config.num_speakers;
                    let audio_for_diar = Arc::clone(&audio_16k);
                    let diar_cancel_worker = diar_cancel.clone();

                    let (turns, failure) = match tokio::task::spawn_blocking(move || {
                        let diarizer = SpeakerDiarizer::new(seg_path, emb_path);
                        diarizer.diarize_f32_with_cancel(
                            &audio_for_diar,
                            16_000,
                            max_speakers,
                            &diar_cancel_worker,
                            Some(LOCAL_MACOS_DIARIZER_MAX_WORKERS),
                        )
                    })
                    .await
                    {
                        Ok(Ok(turns)) => (turns, None),
                        Ok(Err(AppError::Cancelled)) => (Vec::new(), None),
                        Ok(Err(e)) => {
                            warn!(
                                error = %e,
                                "Diarization failed — proceeding without speaker labels"
                            );
                            (Vec::new(), Some(format!("diarization failed: {e}")))
                        }
                        Err(e) => {
                            warn!(
                                error = %e,
                                "Diarization task panicked — proceeding without speaker labels"
                            );
                            (Vec::new(), Some(format!("diarization task panicked: {e}")))
                        }
                    };
                    (turns, true, failure)
                };

                let (whisper_res, (turns, attempted, failed)) = tokio::join!(whisper_fut, diar_fut);
                if cancel.is_cancelled() {
                    return Err(AppError::Cancelled);
                }
                let segments = whisper_res?;
                (segments, turns, attempted, failed)
            }

            #[cfg(not(target_os = "macos"))]
            {
                let audio_for_whisper = Arc::clone(&audio_16k);
                let segments = tokio::task::spawn_blocking(move || {
                    let transcriber = WhisperTranscriber::new(whisper_path, whisper_cache);
                    transcriber.transcribe(
                        &audio_for_whisper,
                        language.as_deref(),
                        best_of,
                        no_context,
                    )
                })
                .await
                .map_err(|e| AppError::stt_provider(format!("Whisper task panicked: {e}")))??;

                if cancel.is_cancelled() {
                    return Err(AppError::Cancelled);
                }

                let (turns, attempted, failed) = if should_diarize {
                    let seg_path = self.segmentation_model_path.clone();
                    let emb_path = self.embedding_model_path.clone();
                    let max_speakers = config.num_speakers;
                    let cancel_worker = cancel.clone();

                    let (turns, failure) = match tokio::task::spawn_blocking(move || {
                        let diarizer = SpeakerDiarizer::new(seg_path, emb_path);
                        diarizer.diarize_f32_with_cancel(
                            &audio_16k,
                            16_000,
                            max_speakers,
                            &cancel_worker,
                            None,
                        )
                    })
                    .await
                    {
                        Ok(Ok(turns)) => (turns, None),
                        Ok(Err(AppError::Cancelled)) => (Vec::new(), None),
                        Ok(Err(e)) => {
                            warn!(
                                error = %e,
                                "Diarization failed — proceeding without speaker labels"
                            );
                            (Vec::new(), Some(format!("diarization failed: {e}")))
                        }
                        Err(e) => {
                            warn!(
                                error = %e,
                                "Diarization task panicked — proceeding without speaker labels"
                            );
                            (Vec::new(), Some(format!("diarization task panicked: {e}")))
                        }
                    };
                    (turns, true, failure)
                } else {
                    (Vec::new(), false, None)
                };

                (segments, turns, attempted, failed)
            }
        };

        if cancel.is_cancelled() {
            return Err(AppError::Cancelled);
        }

        // Stage 4: Merge whisper segments with speaker turns
        let segments: Vec<TranscriptSegment> =
            merge::merge_segments_with_speakers(&whisper_segments, &speaker_turns);

        let full_text: String = segments
            .iter()
            .map(|s| s.text.as_str())
            .collect::<Vec<_>>()
            .join(" ");

        info!(
            segments = segments.len(),
            text_len = full_text.len(),
            "Local transcription complete"
        );

        Ok(Transcript {
            text: full_text,
            segments,
            language: config.language.clone(),
            duration_seconds: Some(duration),
            provider: "local".to_owned(),
            metadata: serde_json::json!({
                "whisper_model": self.whisper_model_path.file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("unknown"),
                "diarization": !speaker_turns.is_empty(),
                // True when the diarization pipeline was actually invoked
                // (models present, diarize requested). A false value here
                // means diarization was skipped — models missing or not
                // requested — which is what the frontend warning checks.
                "diarization_attempted": diarization_attempted,
                // Some(reason) when the attempted run FAILED or panicked —
                // the failure is swallowed (labels dropped, transcription
                // still succeeds) but must remain observable so callers can
                // surface it; distinguishable from a successful run that
                // detected no speech turns (no labels, no failure; single-
                // speaker recordings emit `"Speaker 1"`).
                "diarization_failed": diarization_failed,
            }),
        })
    }

    async fn transcribe_stream(
        &self,
        _stream: AudioStream,
        _config: SttConfig,
    ) -> AppResult<Box<dyn Stream<Item = AppResult<TranscriptChunk>> + Send + Unpin>> {
        Err(AppError::stt_provider(
            "Local provider does not support streaming transcription".to_owned(),
        ))
    }

    /// Load the whisper model into the shared context cache ahead of the
    /// next transcription (see [`SttProvider::prewarm`]). Errors here are
    /// advisory only — `transcribe` retries the load and reports the real
    /// error at the point it matters.
    async fn prewarm(&self) -> AppResult<()> {
        let whisper_path = self.whisper_model_path.clone();
        let whisper_cache = Arc::clone(&self.whisper_cache);
        tokio::task::spawn_blocking(move || {
            WhisperTranscriber::new(whisper_path, whisper_cache).prewarm()
        })
        .await
        .map_err(|e| AppError::stt_provider(format!("Whisper prewarm task panicked: {e}")))?
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use medical_core::types::{AudioData, SttConfig};
    use std::path::PathBuf;
    use tokio_util::sync::CancellationToken;

    fn dummy_audio() -> AudioData {
        // 1 second of silent 16 kHz mono f32.
        AudioData {
            samples: vec![0.0_f32; 16_000],
            sample_rate: 16_000,
            channels: 1,
        }
    }

    /// Build a LocalSttProvider pointing at non-existent model paths.
    /// Suitable for tests that exercise pre-model-load behavior (e.g. cancellation).
    fn local_provider_for_test() -> LocalSttProvider {
        LocalSttProvider::new(
            PathBuf::from("/nonexistent/whisper-model.bin"),
            PathBuf::from("/nonexistent/segmentation.onnx"),
            PathBuf::from("/nonexistent/embedding.onnx"),
        )
    }

    #[tokio::test]
    async fn transcribe_returns_cancelled_immediately_when_token_pre_cancelled() {
        // The local provider can't interrupt whisper-rs once it's running, but
        // it should bail immediately if the token is already cancelled when
        // transcribe is called.
        let provider = local_provider_for_test();
        let cancel = CancellationToken::new();
        cancel.cancel(); // pre-cancelled

        let result = provider
            .transcribe(dummy_audio(), SttConfig::default(), cancel)
            .await;

        assert!(result.is_err(), "expected Err on pre-cancelled token");
        let err = result.unwrap_err();
        let msg = format!("{err}");
        assert!(
            msg.to_lowercase().contains("cancel"),
            "expected error to mention cancel, got: {msg}"
        );
    }

    /// `prewarm` surfaces the missing-model error (advisory — callers log
    /// it), and a second prewarm retries rather than replaying a cached
    /// failure.
    #[tokio::test]
    async fn prewarm_errors_on_missing_model_and_retries() {
        let provider = local_provider_for_test();
        assert!(provider.prewarm().await.is_err());
        assert!(provider.prewarm().await.is_err());
    }

    /// `evict_if_idle` on an empty cache is a no-op reporting no eviction —
    /// the sweeper's steady state between sessions.
    #[tokio::test]
    async fn evict_if_idle_on_an_empty_cache_is_a_no_op() {
        let provider = local_provider_for_test();
        assert!(!provider.evict_if_idle(std::time::Duration::from_secs(60)));
    }

    /// The default trait prewarm is a no-op that succeeds — pins the
    /// contract callers rely on (a prewarm error is advisory, never fatal).
    #[tokio::test]
    async fn default_prewarm_is_a_successful_no_op() {
        #[derive(Default)]
        struct Noop;
        #[async_trait]
        impl SttProvider for Noop {
            fn name(&self) -> &str {
                "noop"
            }
            fn supports_streaming(&self) -> bool {
                false
            }
            fn supports_diarization(&self) -> bool {
                false
            }
            async fn transcribe(
                &self,
                _audio: AudioData,
                _config: SttConfig,
                _cancel: CancellationToken,
            ) -> AppResult<Transcript> {
                Err(AppError::stt_provider("unused".to_owned()))
            }

            async fn transcribe_stream(
                &self,
                _stream: AudioStream,
                _config: SttConfig,
            ) -> AppResult<Box<dyn Stream<Item = AppResult<TranscriptChunk>> + Send + Unpin>>
            {
                Err(AppError::stt_provider("unused".to_owned()))
            }
        }
        // `Noop` does not override prewarm — this exercises the default.
        assert!(Noop.prewarm().await.is_ok());
    }

    #[test]
    fn supports_diarization_rejects_zero_byte_files_directories_and_truncated_catalog_models() {
        let dir = tempfile::tempdir().unwrap();
        let seg = dir.path().join("segmentation-3.0.onnx");
        let emb = dir.path().join("wespeaker_en_voxceleb_CAM++.onnx");

        // Missing files -> false
        let provider = LocalSttProvider::new(dir.path().join("w.bin"), seg.clone(), emb.clone());
        assert!(!provider.supports_diarization());

        // Directories at model paths -> false (raw `.exists()` would return true!)
        std::fs::create_dir(&seg).unwrap();
        std::fs::create_dir(&emb).unwrap();
        assert!(!provider.supports_diarization());
        std::fs::remove_dir(&seg).unwrap();
        std::fs::remove_dir(&emb).unwrap();

        // Zero-byte files -> false
        std::fs::write(&seg, b"").unwrap();
        std::fs::write(&emb, b"").unwrap();
        assert!(!provider.supports_diarization());

        // Truncated catalog files -> false
        std::fs::write(&seg, b"truncated").unwrap();
        std::fs::write(&emb, b"truncated").unwrap();
        assert!(!provider.supports_diarization());

        // Exact catalog sizes -> true
        std::fs::File::create(&seg)
            .unwrap()
            .set_len(5_983_836)
            .unwrap();
        std::fs::File::create(&emb)
            .unwrap()
            .set_len(29_292_684)
            .unwrap();
        assert!(provider.supports_diarization());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_local_provider_caps_concurrent_diarization_workers_at_four() {
        assert_eq!(LOCAL_MACOS_DIARIZER_MAX_WORKERS, 4);
        let src = include_str!("local_provider.rs");
        assert!(
            src.contains("tokio::join!(whisper_fut, diar_fut)"),
            "macOS local provider must run Metal Whisper and CPU diarization concurrently"
        );
        assert!(
            src.contains("diarize_f32_with_cancel"),
            "local provider must pass 16 kHz f32 directly without f32→i16→f32 round-trip"
        );
    }
}
