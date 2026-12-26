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
//! Cancellation is wired directly into whisper.cpp's ggml abort callback and
//! checked between blocking stages so long recordings abort promptly.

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
use crate::diarization::{
    DiarizationOutput, SpeakerTurn, diarize_best_available_with_legacy_paths,
    infer_app_data_dir_from_pyannote_path,
};
use crate::merge;
use crate::whisper::{
    TimedWord, WhisperContextCache, WhisperSegment, WhisperTranscriber, load_whisper_context,
};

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
    app_data_dir: Option<PathBuf>,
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
            app_data_dir: None,
            whisper_cache: Arc::new(WhisperContextCache::new(Arc::new(load_whisper_context))),
        }
    }

    /// Explicitly configure the `app_data_dir` used to discover
    /// `pyannote/community-1` models (optional — standard `{app_data_dir}/models/pyannote/*`
    /// paths are inferred automatically).
    pub fn with_app_data_dir(mut self, app_data_dir: PathBuf) -> Self {
        self.app_data_dir = Some(app_data_dir);
        self
    }

    fn effective_app_data_dir(&self) -> Option<PathBuf> {
        self.app_data_dir
            .clone()
            .or_else(|| infer_app_data_dir_from_pyannote_path(&self.segmentation_model_path))
    }

    /// Drop the cached whisper context (and any idle ONNX diarizer session
    /// pool) when they have gone `max_idle` without use — frees resident model
    /// weights after a translation/recording session ends.
    pub fn evict_if_idle(&self, max_idle: std::time::Duration) -> bool {
        let whisper_evicted = self.whisper_cache.evict_if_idle(max_idle);
        let diarizer_evicted = crate::diarization::evict_diarizer_cache_if_idle(max_idle);
        whisper_evicted || diarizer_evicted
    }

    /// Immediately evict the cached whisper context if it was loaded from
    /// `model_path` (e.g. after deleting a Whisper model from disk).
    pub fn evict_path(&self, model_path: &std::path::Path) -> bool {
        self.whisper_cache.evict_path(model_path)
    }

    /// Immediately evict any cached whisper context regardless of idleness.
    pub fn evict_now(&self) -> bool {
        self.whisper_cache.clear()
    }
}

/// Merge local Whisper output with diarization turns using upgraded v2 word-level
/// alignment (with `exclusive_turns`, `±0.25 s` collar, and punctuation-aware
/// Viterbi smoothing), falling back cleanly to `merge_segments_with_speakers_v2`
/// when timed words are empty or word/text alignment coverage is `< 0.5`.
fn merge_local_transcript(
    whisper_segments: &[WhisperSegment],
    whisper_words: &[TimedWord],
    speaker_turns: &[SpeakerTurn],
    exclusive_turns: Option<&[SpeakerTurn]>,
    diarize_requested: bool,
) -> (String, Vec<TranscriptSegment>) {
    let full_text: String = whisper_segments
        .iter()
        .map(|s| s.text.as_str())
        .collect::<Vec<_>>()
        .join(" ");

    let merge_opts = merge::MergeOptions {
        exclusive_turns,
        ..merge::MergeOptions::default()
    };

    if diarize_requested && !speaker_turns.is_empty() && !whisper_words.is_empty() {
        let word_segs: Vec<WhisperSegment> = whisper_words
            .iter()
            .map(|w| WhisperSegment {
                text: w.text.clone(),
                start: w.start,
                end: w.end,
            })
            .collect();
        let aligned = merge::word_spans_graceful(&full_text, &word_segs);
        if crate::is_word_alignment_usable(
            &full_text,
            &aligned,
            merge::DEFAULT_MIN_ALIGNMENT_COVERAGE,
        ) {
            let res = merge::merge_words_with_speakers_v2(
                &full_text,
                &word_segs,
                speaker_turns,
                &merge_opts,
            );
            if !res.segments.is_empty() {
                return (full_text, res.segments);
            }
        }
    }

    let segments =
        merge::merge_segments_with_speakers_v2(whisper_segments, speaker_turns, &merge_opts);
    (full_text, segments)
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
        let community1_ready = self
            .effective_app_data_dir()
            .is_some_and(|d| crate::models::is_community1_downloaded(&d));
        let legacy_ready = crate::models::is_downloaded_file(&self.segmentation_model_path)
            && crate::models::is_downloaded_file(&self.embedding_model_path);
        community1_ready || legacy_ready
    }

    async fn transcribe(
        &self,
        audio: AudioData,
        config: SttConfig,
        cancel: CancellationToken,
    ) -> AppResult<Transcript> {
        // Pre-check: bail immediately if the caller already cancelled.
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
                if audio_16k_raw.is_empty() {
                    return Vec::new();
                }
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

        // Short-circuit empty/corrupt-header audio before touching whisper.cpp FFI.
        if audio_16k.is_empty() {
            info!("Skipping local Whisper inference: preprocessed audio buffer is empty");
            return Ok(Transcript {
                text: String::new(),
                segments: Vec::new(),
                language: crate::whisper::normalize_whisper_language(config.language.as_deref()),
                duration_seconds: Some(duration),
                provider: "local".to_owned(),
                metadata: serde_json::json!({
                    "whisper_model": self.whisper_model_path.file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or("unknown"),
                    "diarization": false,
                    "diarization_engine": Option::<&str>::None,
                    "diarization_raw": Option::<serde_json::Value>::None,
                    "diarization_attempted": false,
                    "diarization_failed": Option::<&str>::None,
                }),
            });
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

        let precomputed = config
            .diarize
            .then_some(config.precomputed_diarization.as_ref())
            .flatten()
            .map(DiarizationOutput::from_precomputed);
        let models_available = self.supports_diarization();
        let diarization_enabled = config.diarize && (precomputed.is_some() || models_available);
        let should_run_diarizer = config.diarize && precomputed.is_none() && models_available;
        if config.diarize && precomputed.is_none() && !models_available {
            warn!("Diarization requested but models not found — skipping");
        }
        let app_data_dir = self.effective_app_data_dir();

        let (
            whisper_out,
            speaker_turns,
            exclusive_turns,
            diarization_engine,
            diarization_attempted,
            diarization_failed,
        ) = {
            #[cfg(target_os = "macos")]
            {
                let diar_cancel = cancel.child_token();
                let diar_cancel_on_whisper_err = diar_cancel.clone();
                let whisper_cancel = cancel.clone();
                let audio_for_whisper = Arc::clone(&audio_16k);
                let want_words = diarization_enabled;

                let whisper_fut = async move {
                    let res = tokio::task::spawn_blocking(move || {
                        let transcriber = WhisperTranscriber::new(whisper_path, whisper_cache);
                        transcriber.transcribe_cancellable(
                            &audio_for_whisper,
                            language.as_deref(),
                            best_of,
                            no_context,
                            want_words,
                            &whisper_cancel,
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
                    if let Some(pre) = precomputed {
                        return (pre.turns, pre.exclusive_turns, Some(pre.engine), true, None);
                    }
                    if !should_run_diarizer {
                        return (Vec::new(), None, None, false, None);
                    }
                    let seg_path = self.segmentation_model_path.clone();
                    let emb_path = self.embedding_model_path.clone();
                    let app_dir = app_data_dir.clone();
                    let max_speakers = config.num_speakers.map(|m| m as usize);
                    let audio_for_diar = Arc::clone(&audio_16k);
                    let diar_cancel_worker = diar_cancel.clone();

                    let (turns, exclusive, engine, failure) =
                        match tokio::task::spawn_blocking(move || {
                            diarize_best_available_with_legacy_paths(
                                app_dir.as_deref(),
                                &seg_path,
                                &emb_path,
                                &audio_for_diar,
                                16_000,
                                max_speakers,
                                Some(LOCAL_MACOS_DIARIZER_MAX_WORKERS),
                                Some(&diar_cancel_worker),
                            )
                        })
                        .await
                        {
                            Ok(Ok(out)) => (out.turns, out.exclusive_turns, Some(out.engine), None),
                            Ok(Err(AppError::Cancelled)) => (Vec::new(), None, None, None),
                            Ok(Err(e)) => {
                                warn!(
                                    error = %e,
                                    "Diarization failed — proceeding without speaker labels"
                                );
                                (
                                    Vec::new(),
                                    None,
                                    None,
                                    Some(format!("diarization failed: {e}")),
                                )
                            }
                            Err(e) => {
                                warn!(
                                    error = %e,
                                    "Diarization task panicked — proceeding without speaker labels"
                                );
                                (
                                    Vec::new(),
                                    None,
                                    None,
                                    Some(format!("diarization task panicked: {e}")),
                                )
                            }
                        };
                    (turns, exclusive, engine, true, failure)
                };

                let (whisper_res, (turns, exclusive, engine, attempted, failed)) =
                    tokio::join!(whisper_fut, diar_fut);
                if cancel.is_cancelled() {
                    return Err(AppError::Cancelled);
                }
                let whisper_out = whisper_res?;
                (whisper_out, turns, exclusive, engine, attempted, failed)
            }

            #[cfg(not(target_os = "macos"))]
            {
                let audio_for_whisper = Arc::clone(&audio_16k);
                let want_words = diarization_enabled;
                let whisper_cancel = cancel.clone();
                let whisper_out = tokio::task::spawn_blocking(move || {
                    let transcriber = WhisperTranscriber::new(whisper_path, whisper_cache);
                    transcriber.transcribe_cancellable(
                        &audio_for_whisper,
                        language.as_deref(),
                        best_of,
                        no_context,
                        want_words,
                        &whisper_cancel,
                    )
                })
                .await
                .map_err(|e| AppError::stt_provider(format!("Whisper task panicked: {e}")))??;

                if cancel.is_cancelled() {
                    return Err(AppError::Cancelled);
                }

                let (turns, exclusive, engine, attempted, failed) = if let Some(pre) = precomputed {
                    (pre.turns, pre.exclusive_turns, Some(pre.engine), true, None)
                } else if should_run_diarizer {
                    let seg_path = self.segmentation_model_path.clone();
                    let emb_path = self.embedding_model_path.clone();
                    let app_dir = app_data_dir.clone();
                    let max_speakers = config.num_speakers.map(|m| m as usize);
                    let cancel_worker = cancel.clone();

                    let (turns, exclusive, engine, failure) =
                        match tokio::task::spawn_blocking(move || {
                            diarize_best_available_with_legacy_paths(
                                app_dir.as_deref(),
                                &seg_path,
                                &emb_path,
                                &audio_16k,
                                16_000,
                                max_speakers,
                                None,
                                Some(&cancel_worker),
                            )
                        })
                        .await
                        {
                            Ok(Ok(out)) => (out.turns, out.exclusive_turns, Some(out.engine), None),
                            Ok(Err(AppError::Cancelled)) => (Vec::new(), None, None, None),
                            Ok(Err(e)) => {
                                warn!(
                                    error = %e,
                                    "Diarization failed — proceeding without speaker labels"
                                );
                                (
                                    Vec::new(),
                                    None,
                                    None,
                                    Some(format!("diarization failed: {e}")),
                                )
                            }
                            Err(e) => {
                                warn!(
                                    error = %e,
                                    "Diarization task panicked — proceeding without speaker labels"
                                );
                                (
                                    Vec::new(),
                                    None,
                                    None,
                                    Some(format!("diarization task panicked: {e}")),
                                )
                            }
                        };
                    (turns, exclusive, engine, true, failure)
                } else {
                    (Vec::new(), None, None, false, None)
                };

                (whisper_out, turns, exclusive, engine, attempted, failed)
            }
        };

        if cancel.is_cancelled() {
            return Err(AppError::Cancelled);
        }

        // Stage 4: Merge whisper words/segments with speaker turns (v2 merge)
        let (full_text, segments) = merge_local_transcript(
            &whisper_out.segments,
            &whisper_out.words,
            &speaker_turns,
            exclusive_turns.as_deref(),
            diarization_enabled,
        );

        info!(
            segments = segments.len(),
            text_len = full_text.len(),
            engine = diarization_engine.unwrap_or("none"),
            "Local transcription complete"
        );

        let diarization_raw = crate::diarization::DiarizationOutput::serialize_raw_metadata(
            &speaker_turns,
            exclusive_turns.as_deref(),
            diarization_engine,
            diarization_attempted,
            diarization_failed.as_deref(),
        );

        Ok(Transcript {
            text: full_text,
            segments,
            language: whisper_out
                .language
                .or_else(|| crate::whisper::normalize_whisper_language(config.language.as_deref())),
            duration_seconds: Some(duration),
            provider: "local".to_owned(),
            metadata: serde_json::json!({
                "whisper_model": self.whisper_model_path.file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("unknown"),
                "diarization": !speaker_turns.is_empty(),
                "diarization_engine": diarization_engine,
                "diarization_raw": diarization_raw,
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
        if !self.whisper_model_path.exists() {
            self.whisper_cache.evict_path(&self.whisper_model_path);
            return Err(AppError::stt_provider(format!(
                "Whisper model not found at {}. Download a model in Settings → Audio / STT.",
                self.whisper_model_path.display()
            )));
        }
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
            src.contains("diarize_best_available_with_legacy_paths"),
            "local provider must pass 16 kHz f32 directly via auto-engine dispatch"
        );
    }

    #[test]
    fn supports_diarization_returns_true_when_only_community1_models_are_installed() {
        let dir = tempfile::tempdir().unwrap();
        let seg = crate::models::pyannote_model_path(dir.path(), "segmentation-3.0.onnx");
        let emb =
            crate::models::pyannote_model_path(dir.path(), "wespeaker_en_voxceleb_CAM++.onnx");
        let provider = LocalSttProvider::new(dir.path().join("w.bin"), seg, emb);
        assert!(!provider.supports_diarization());

        let c1_dir = crate::models::community1_dir(dir.path());
        std::fs::create_dir_all(&c1_dir).unwrap();
        for entry in crate::models::COMMUNITY1_CATALOG {
            std::fs::File::create(c1_dir.join(entry.filename))
                .unwrap()
                .set_len(entry.size_bytes)
                .unwrap();
        }
        assert!(provider.supports_diarization());
    }

    #[test]
    fn merge_local_transcript_uses_word_v2_with_exclusive_turns_and_falls_back_on_low_coverage() {
        let whisper_segments = vec![WhisperSegment {
            text: "Any chest pain? No.".into(),
            start: 0.0,
            end: 2.0,
        }];
        let whisper_words = vec![
            TimedWord {
                text: "Any".into(),
                start: 0.0,
                end: 0.3,
            },
            TimedWord {
                text: "chest".into(),
                start: 0.3,
                end: 0.6,
            },
            TimedWord {
                text: "pain?".into(),
                start: 0.6,
                end: 1.0,
            },
            TimedWord {
                text: "No.".into(),
                start: 1.1,
                end: 1.5,
            },
        ];
        // Overlapping primary turns make "No." ambiguous unless exclusive_turns resolves it.
        let turns = vec![
            SpeakerTurn {
                speaker_id: 0,
                start: 0.0,
                end: 1.6,
            },
            SpeakerTurn {
                speaker_id: 1,
                start: 1.0,
                end: 1.6,
            },
        ];
        let exclusive = vec![
            SpeakerTurn {
                speaker_id: 0,
                start: 0.0,
                end: 1.05,
            },
            SpeakerTurn {
                speaker_id: 1,
                start: 1.05,
                end: 1.6,
            },
        ];

        let (text, segs) = merge_local_transcript(
            &whisper_segments,
            &whisper_words,
            &turns,
            Some(&exclusive),
            true,
        );
        assert_eq!(text, "Any chest pain? No.");
        assert_eq!(segs.len(), 2);
        assert_eq!(segs[0].speaker.as_deref(), Some("Speaker 1"));
        assert_eq!(segs[1].speaker.as_deref(), Some("Speaker 2"));

        // Low word coverage (< 0.5) falls back cleanly to segment-level v2 merge.
        let sparse_words = vec![TimedWord {
            text: "Any".into(),
            start: 0.0,
            end: 0.3,
        }];
        let (_, fallback_segs) = merge_local_transcript(
            &whisper_segments,
            &sparse_words,
            &turns,
            Some(&exclusive),
            true,
        );
        assert_eq!(fallback_segs.len(), 1);
        assert_eq!(fallback_segs[0].text, "Any chest pain? No.");
    }

    #[tokio::test]
    async fn transcribe_short_circuits_empty_and_corrupt_header_audio_without_whisper_ffi() {
        let dir = tempfile::tempdir().unwrap();
        // Dummy non-ggml file passes `.exists()` — if whisper.cpp FFI were
        // invoked, loading it would fail.
        let fake_model = dir.path().join("ggml-fake.bin");
        std::fs::write(&fake_model, b"not a valid ggml model").unwrap();
        let provider = LocalSttProvider::new(
            fake_model,
            dir.path().join("seg.onnx"),
            dir.path().join("emb.onnx"),
        );

        for audio in [
            AudioData {
                samples: vec![],
                sample_rate: 16_000,
                channels: 1,
            },
            AudioData {
                samples: vec![0.5; 1024],
                sample_rate: 0,
                channels: 1,
            },
        ] {
            let transcript = provider
                .transcribe(audio, SttConfig::default(), CancellationToken::new())
                .await
                .expect("empty/corrupt-header audio must short-circuit cleanly");
            assert!(transcript.text.is_empty());
            assert!(transcript.segments.is_empty());
            assert_eq!(transcript.provider, "local");
        }
    }
}
