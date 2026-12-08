//! `RemoteSttProvider` — OpenAI-compatible Whisper server client.
//!
//! Sends 16 kHz mono PCM WAV to `POST {base}/v1/audio/transcriptions` and
//! parses `verbose_json` back into `TranscriptSegment[]`. Local pyannote
//! diarization runs on the same audio buffer (paralleling `LocalSttProvider`)
//! so speaker labels still work even when Whisper is remote.
//!
//! # Endpoint Resolution
//!
//! When a `RemoteEndpoint` is configured (LAN/Tailscale paired mode), the
//! provider resolves the base URL via [`crate::endpoint::current_base_url()`]
//! with a 30-second cache. Call [`RemoteSttProvider::set_endpoint()`] to
//! switch endpoints at runtime — this also clears the URL cache and updates
//! the bearer token.
//!
//! # Cancellation
//!
//! The HTTP POST runs under `tokio::select!` with `biased` ordering so
//! cancellation is observed before the HTTP response on each poll. Dropping
//! the request future tears down the reqwest TCP connection.

use std::path::PathBuf;
use std::time::Duration;

use async_trait::async_trait;
use futures_core::Stream;
use reqwest::Client;
use tokio::sync::{Mutex, RwLock};
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

use medical_core::error::{AppError, AppResult};
use medical_core::traits::SttProvider;
use medical_core::types::{
    AudioData, AudioStream, RemoteEndpoint, SttConfig, Transcript, TranscriptChunk,
    TranscriptSegment, http_url,
};

use crate::audio_prep;
use crate::client;
use crate::diarization::SpeakerDiarizer;
use crate::endpoint;
use crate::merge;
use crate::whisper::WhisperSegment;

const TRANSCRIBE_TIMEOUT: Duration = Duration::from_secs(600);
const TARGET_SAMPLE_RATE: u32 = 16_000;

#[cfg(test)]
type TestDiarizer = std::sync::Arc<dyn Fn() -> Vec<crate::diarization::SpeakerTurn> + Send + Sync>;

/// Remote STT provider that sends audio to an OpenAI-compatible Whisper server.
///
/// Implements [`medical_core::traits::SttProvider`] by POSTing WAV audio to
/// `/v1/audio/transcriptions` and parsing the `verbose_json` response. Speaker
/// diarization runs locally via pyannote, identical to `LocalSttProvider`.
///
/// # Thread Safety
///
/// Interior mutability via `RwLock` (endpoint, api_key) and `Mutex` (url_cache)
/// allows `set_endpoint()` to update configuration without `&mut self`.
pub struct RemoteSttProvider {
    client: Client,
    #[cfg(test)]
    test_diarizer: Option<TestDiarizer>,
    /// Fallback static base URL used when no `endpoint` is configured.
    base_url: String,
    model: String,
    /// Bearer token sent as `Authorization: Bearer <token>`. Semantically
    /// this is a bearer credential (for the auth proxy in paired mode), not
    /// a whisper.cpp `--api-key`. The field name `api_key` is preserved to
    /// avoid churn at existing call sites.
    api_key: RwLock<Option<String>>,
    segmentation_model_path: PathBuf,
    embedding_model_path: PathBuf,
    /// Optional LAN/Tailscale endpoint. When set, `current_base_url()` resolves
    /// the first reachable address with a 30-second cache.
    endpoint: RwLock<Option<RemoteEndpoint>>,
    url_cache: Mutex<Option<endpoint::ResolvedCache>>,
}

impl RemoteSttProvider {
    /// Create a new remote STT provider targeting `host:port`.
    ///
    /// Validates that `host` is a LAN/private address unless `allow_public` is true
    /// (see [`medical_core::endpoint_policy::validate_local_endpoint`]). The HTTP
    /// client is configured with a 10-second connect timeout and 600-second request
    /// timeout to accommodate long audio files.
    pub fn new(
        host: &str,
        port: u16,
        model: &str,
        allow_public: bool,
        api_key: Option<String>,
        segmentation_model_path: PathBuf,
        embedding_model_path: PathBuf,
    ) -> AppResult<Self> {
        if !host.is_empty() {
            medical_core::endpoint_policy::validate_local_endpoint(host, allow_public)
                .map_err(|e| AppError::invalid_endpoint_for(e, "stt_remote_host"))?;
        }
        let host = if host.is_empty() { "localhost" } else { host };
        let base_url = http_url(host, port);

        let client = Client::builder()
            .pool_max_idle_per_host(4)
            .connect_timeout(Duration::from_secs(10))
            .timeout(TRANSCRIBE_TIMEOUT)
            .build()
            .map_err(|e| AppError::stt_provider(format!("Failed to build HTTP client: {e}")))?;

        Ok(Self {
            client,
            #[cfg(test)]
            test_diarizer: None,
            base_url,
            model: model.to_string(),
            api_key: RwLock::new(api_key),
            segmentation_model_path,
            embedding_model_path,
            endpoint: RwLock::new(None),
            url_cache: Mutex::new(None),
        })
    }

    /// Create a new RemoteSttProvider with a `RemoteEndpoint` pre-configured.
    ///
    /// Usable in synchronous initialization code (no running async runtime required).
    #[allow(clippy::too_many_arguments)]
    pub fn new_with_endpoint(
        host: &str,
        port: u16,
        model: &str,
        allow_public: bool,
        api_key: Option<String>,
        segmentation_model_path: PathBuf,
        embedding_model_path: PathBuf,
        ep: Option<RemoteEndpoint>,
    ) -> AppResult<Self> {
        if !host.is_empty() {
            medical_core::endpoint_policy::validate_local_endpoint(host, allow_public)
                .map_err(|e| AppError::invalid_endpoint_for(e, "stt_remote_host"))?;
        }
        // Same policy set_endpoint enforces: an endpoint supplied at
        // construction must not smuggle a public host past validation
        // (its bearer would then be sent to an unvalidated host).
        if let Some(ref e) = ep {
            medical_core::endpoint_policy::validate_endpoint_pair(
                e.lan.as_deref(),
                e.tailscale.as_deref(),
                allow_public,
            )
            .map_err(|err| AppError::invalid_endpoint_for(err, "stt_remote_host"))?;
        }
        let host = if host.is_empty() { "localhost" } else { host };
        let base_url = http_url(host, port);
        let client = Client::builder()
            .pool_max_idle_per_host(4)
            .connect_timeout(Duration::from_secs(10))
            .timeout(TRANSCRIBE_TIMEOUT)
            .build()
            .map_err(|e| AppError::stt_provider(format!("Failed to build HTTP client: {e}")))?;
        Ok(Self {
            client,
            #[cfg(test)]
            test_diarizer: None,
            base_url,
            model: model.to_string(),
            api_key: RwLock::new(api_key),
            segmentation_model_path,
            embedding_model_path,
            endpoint: RwLock::new(ep),
            url_cache: Mutex::new(None),
        })
    }

    /// Override the remote endpoint used for LAN/Tailscale resolution.
    /// Invalidates the URL cache, replaces the endpoint, and propagates the
    /// endpoint's bearer into `api_key` so subsequent transcribe requests
    /// authenticate with the current token. Without the last step, an
    /// in-session Unpair → Pair leaves a stale bearer baked in at
    /// construction time — a 401 source if the office admin revoked the
    /// previous client entry.
    pub async fn set_endpoint(
        &self,
        ep: Option<RemoteEndpoint>,
        allow_public: bool,
    ) -> AppResult<()> {
        if let Some(ref e) = ep {
            medical_core::endpoint_policy::validate_endpoint_pair(
                e.lan.as_deref(),
                e.tailscale.as_deref(),
                allow_public,
            )
            .map_err(|err| AppError::invalid_endpoint_for(err, "stt_remote_host"))?;
        }
        let new_bearer = ep.as_ref().and_then(|e| e.bearer.clone());
        *self.url_cache.lock().await = None;
        *self.endpoint.write().await = ep;
        *self.api_key.write().await = new_bearer;
        Ok(())
    }

    /// Resolve the current base URL (no trailing path).
    /// If a RemoteEndpoint is configured, probe LAN then Tailscale with a 30s
    /// cache.  Falls back to `self.base_url` when no endpoint is set.
    async fn current_base_url(&self) -> AppResult<String> {
        let ep_guard = self.endpoint.read().await;
        let mut cache_guard = self.url_cache.lock().await;
        endpoint::current_base_url(&ep_guard, &self.base_url, &mut cache_guard).await
    }

    fn diarization_available(&self) -> bool {
        self.segmentation_model_path.exists() && self.embedding_model_path.exists()
    }

    async fn post_audio(
        &self,
        wav_bytes: Vec<u8>,
        language: Option<&str>,
        cancel: &CancellationToken,
    ) -> AppResult<client::VerboseJson> {
        let base_url = self.current_base_url().await?;
        let api_key = self.api_key.read().await.clone();
        client::post_audio(
            &self.client,
            &base_url,
            &self.model,
            api_key.as_deref(),
            wav_bytes,
            language,
            cancel,
        )
        .await
    }
}

#[async_trait]
impl SttProvider for RemoteSttProvider {
    fn name(&self) -> &str {
        "remote"
    }

    fn supports_streaming(&self) -> bool {
        false
    }

    fn supports_diarization(&self) -> bool {
        self.diarization_available()
    }

    async fn transcribe(
        &self,
        audio: AudioData,
        config: SttConfig,
        cancel: CancellationToken,
    ) -> AppResult<Transcript> {
        let duration = audio.duration_seconds();

        // Resolve the server URL once for this transcription (cached 30s).
        let resolved_server = self.current_base_url().await?;

        // Stage 1: resample to 16 kHz mono f32, trim silence, convert to
        // i16, and encode the PCM WAV — on the blocking pool (these passes
        // are O(samples) CPU and previously ran inline on the async
        // runtime). The i16 samples come back for local diarization.
        let (wav_bytes, samples_i16) = tokio::task::spawn_blocking(move || {
            let mut audio_16k_raw = audio_prep::to_16k_mono_f32(&audio);
            // Boost quiet input first: the silence gate below is absolute, so
            // a low-level recording would otherwise be trimmed to a 0.5 s stub.
            let gain = audio_prep::boost_quiet_audio(&mut audio_16k_raw);
            if gain > 1.0 {
                tracing::info!(gain, "boosted quiet recording before silence gate");
            }
            let audio_16k =
                audio_prep::trim_trailing_silence(&audio_16k_raw, audio_prep::SILENCE_RMS);
            let samples_i16 = audio_prep::f32_to_i16(&audio_16k);
            let wav_bytes = audio_prep::write_pcm16_wav_bytes(&samples_i16, TARGET_SAMPLE_RATE);
            (wav_bytes, samples_i16)
        })
        .await
        .map_err(|e| AppError::stt_provider(format!("Audio preprocessing task panicked: {e}")))?;

        // Stage 2: POST to the Whisper server (cancellable via tokio::select!).
        let parsed = self
            .post_audio(wav_bytes, config.language.as_deref(), &cancel)
            .await?;

        // Capture the server's full-text field (if any) before consuming `parsed.segments`.
        let remote_engine = parsed.engine.clone();
        let words: Vec<WhisperSegment> = parsed
            .words
            .into_iter()
            .map(|w| WhisperSegment {
                start: w.start,
                end: w.end,
                text: w.word,
            })
            .collect();
        if words
            .iter()
            .any(|w| !w.start.is_finite() || !w.end.is_finite() || w.start < 0.0 || w.end < w.start)
        {
            return Err(AppError::stt_provider("Invalid remote word timestamps"));
        }
        let server_text = parsed.text.clone();
        let server_language = parsed.language.clone();

        // Convert the server's segments into `WhisperSegment`s so they can be
        // handed to the existing `merge_segments_with_speakers` helper, which
        // outputs `TranscriptSegment`s with a `speaker` field filled in when
        // diarization turns are available.
        let whisper_segments: Vec<WhisperSegment> = parsed
            .segments
            .into_iter()
            .filter_map(|s| {
                let text = s.text?;
                if text.trim().is_empty() {
                    return None;
                }
                Some(WhisperSegment {
                    start: s.start as f64,
                    end: s.end as f64,
                    text,
                })
            })
            .collect();

        let full_text = server_text.unwrap_or_else(|| {
            let source = if words.is_empty() {
                &whisper_segments
            } else {
                &words
            };
            source
                .iter()
                .map(|s| s.text.as_str())
                .collect::<Vec<_>>()
                .join(" ")
        });
        let word_alignment_complete =
            !words.is_empty() && merge::word_spans(&full_text, &words).is_some();

        // Stage 3: local diarization if requested and models present.
        // Track whether diarization was actually attempted (models present and
        // diarize requested) vs. skipped. An empty speaker_turns after a
        // successful run just means a single speaker was detected — that's not
        // a failure and must not trigger a "models missing" warning.
        let (speaker_turns, diarization_attempted, diarization_failed) = if config.diarize
            && self.diarization_available()
            && (words.is_empty() || word_alignment_complete)
        {
            let seg_path = self.segmentation_model_path.clone();
            let emb_path = self.embedding_model_path.clone();
            let audio_for_diarize = samples_i16;
            let max_speakers = config.num_speakers;
            #[cfg(test)]
            let test_diarizer = self.test_diarizer.clone();
            let (turns, failure) = match tokio::task::spawn_blocking(move || {
                #[cfg(test)]
                if let Some(diarizer) = test_diarizer {
                    return Ok(diarizer());
                }
                let diarizer = SpeakerDiarizer::new(seg_path, emb_path);
                diarizer.diarize(&audio_for_diarize, TARGET_SAMPLE_RATE, max_speakers)
            })
            .await
            {
                Ok(Ok(turns)) => (turns, None),
                Ok(Err(e)) => {
                    warn!(error = %e, "Diarization failed — proceeding without speaker labels");
                    (Vec::new(), Some(format!("diarization failed: {e}")))
                }
                Err(e) => {
                    warn!(error = %e, "Diarization task panicked — proceeding without speaker labels");
                    (Vec::new(), Some(format!("diarization task panicked: {e}")))
                }
            };
            (turns, true, failure)
        } else {
            if config.diarize && !self.diarization_available() {
                warn!("Diarization requested but pyannote models not found — skipping");
            }
            (
                Vec::new(),
                false,
                if config.diarize && !words.is_empty() && !word_alignment_complete {
                    Some("word_alignment_incomplete".to_string())
                } else {
                    None
                },
            )
        };

        // Word spans preserve the server's verbatim text, including untimed punctuation.
        if cancel.is_cancelled() {
            return Err(AppError::Cancelled);
        }
        let merged: Vec<TranscriptSegment> = if words.is_empty() {
            merge::merge_segments_with_speakers(&whisper_segments, &speaker_turns)
        } else {
            // Incomplete alignment must never publish a partial transcript as labeled speech.
            merge::merge_words_with_speakers(&full_text, &words, &speaker_turns).unwrap_or_default()
        };

        info!(
            segments = merged.len(),
            text_len = full_text.len(),
            "Remote transcription complete"
        );

        let diarization = merged.iter().any(|s| s.speaker.is_some());
        Ok(Transcript {
            text: full_text,
            segments: merged,
            language: server_language.or(config.language),
            duration_seconds: Some(duration),
            provider: "remote".to_owned(),
            metadata: serde_json::json!({
                "server": resolved_server,
                "model": self.model,
                "stt_engine": remote_engine,
                "word_alignment_complete": word_alignment_complete,
                "diarization": diarization,
                // True when the diarization pipeline was actually invoked
                // (models present, diarize requested). A false value here
                // means diarization was skipped — models missing or not
                // requested — which is what the frontend warning checks.
                "diarization_attempted": diarization_attempted,
                // Some(reason) when the attempted run FAILED or panicked —
                // the failure is swallowed (labels dropped, transcription
                // still succeeds) but must remain observable so callers can
                // surface it; distinguishable from a successful run that
                // collapsed to a single speaker (no labels, no failure).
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
            "Remote provider does not support streaming transcription".to_owned(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use medical_core::types::{AudioData, RemoteEndpoint, SttConfig};
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    /// Regression: `new_with_endpoint` used to skip the lan/tailscale
    /// validation `set_endpoint` enforces, letting a public host bypass
    /// the local-only policy at construction time (with the endpoint's
    /// bearer then sent to that host).
    #[test]
    fn new_with_endpoint_rejects_public_ep_host() {
        let ep = RemoteEndpoint {
            lan: Some("api.openai.com".into()),
            tailscale: None,
            port: 9000,
            bearer: None,
        };
        let err = RemoteSttProvider::new_with_endpoint(
            "localhost",
            9000,
            "whisper-1",
            /* allow_public */ false,
            None,
            PathBuf::new(),
            PathBuf::new(),
            Some(ep),
        );
        assert!(err.is_err(), "public ep.lan must be rejected");
    }

    fn dummy_audio() -> AudioData {
        // 1 second of silent 16 kHz mono f32.
        AudioData {
            samples: vec![0.0_f32; 16_000],
            sample_rate: 16_000,
            channels: 1,
        }
    }

    fn verbose_body() -> serde_json::Value {
        serde_json::json!({
            "text": "Hello patient.",
            "segments": [
                { "start": 0.0, "end": 1.0, "text": "Hello patient." }
            ],
            "language": "en",
            "duration": 1.0
        })
    }

    fn provider_at(base: &str, api_key: Option<String>) -> RemoteSttProvider {
        // Strip the http:// prefix to feed RemoteSttProvider::new which re-adds it.
        let stripped = base.trim_start_matches("http://");
        let (host, port) = stripped
            .split_once(':')
            .map(|(h, p)| (h.to_string(), p.parse::<u16>().unwrap()))
            .unwrap();
        RemoteSttProvider::new(
            &host,
            port,
            "whisper-1",
            /* allow_public */ false,
            api_key,
            PathBuf::from("/nonexistent-seg.onnx"),
            PathBuf::from("/nonexistent-emb.onnx"),
        )
        .expect("build provider")
    }

    #[tokio::test]
    async fn happy_path_returns_segments_without_diarization() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/audio/transcriptions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(verbose_body()))
            .mount(&server)
            .await;

        let provider = provider_at(&server.uri(), None);
        let transcript = provider
            .transcribe(
                dummy_audio(),
                SttConfig {
                    language: Some("en".into()),
                    diarize: false,
                    ..SttConfig::default()
                },
                CancellationToken::new(),
            )
            .await
            .expect("transcribe");

        assert_eq!(transcript.provider, "remote");
        assert_eq!(transcript.segments.len(), 1);
        assert_eq!(transcript.segments[0].text, "Hello patient.");
        assert!(transcript.segments[0].speaker.is_none());
    }

    #[tokio::test]
    async fn cohere_words_preserve_verbatim_text_and_engine_identity() {
        let server = MockServer::start().await;
        let text = "I,  I... 是的！";
        Mock::given(method("POST"))
            .and(path("/v1/audio/transcriptions"))
            .and(|request: &wiremock::Request| {
                String::from_utf8_lossy(&request.body)
                    .contains("name=\"timestamp_granularities[]\"\r\n\r\nword\r\n")
            })
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("x-ferriscribe-stt-engine", "cohere")
                    .set_body_json(serde_json::json!({"text": text, "words": [
                        {"start":0.0,"end":0.2,"word":"I"}, {"start":0.3,"end":0.4,"word":"I"},
                        {"start":0.5,"end":0.9,"word":"是的"}
                    ]})),
            )
            .expect(1)
            .mount(&server)
            .await;
        let transcript = provider_at(&server.uri(), None)
            .transcribe(
                dummy_audio(),
                SttConfig::default(),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(transcript.text, text);
        assert_eq!(
            transcript
                .segments
                .iter()
                .map(|s| s.text.as_str())
                .collect::<String>(),
            text
        );
        assert_eq!(transcript.metadata["stt_engine"], "cohere");
        assert_eq!(transcript.metadata["word_alignment_complete"], true);
    }

    #[tokio::test]
    async fn partial_word_alignment_never_drops_untimed_speech() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/audio/transcriptions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "text":"Keep all these words.", "words":[{"start":0.0,"end":0.2,"word":"Keep"}]
            })))
            .mount(&server)
            .await;
        let transcript = provider_at(&server.uri(), None)
            .transcribe(
                dummy_audio(),
                SttConfig::default(),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(transcript.text, "Keep all these words.");
        assert!(transcript.segments.is_empty());
        assert_eq!(transcript.metadata["word_alignment_complete"], false);
    }

    #[tokio::test]
    async fn word_diarization_boundaries_are_lossless_and_partial_alignment_has_its_own_reason() {
        use crate::diarization::SpeakerTurn;
        for (text, tokens) in [
            ("Yes,  yes! No.", vec!["Yes", "yes", "No"]),
            ("你好！ 好，继续。", vec!["你好", "好", "继续"]),
            ("A B C", vec!["A", "B", "C"]),
        ] {
            let server = MockServer::start().await;
            let words: Vec<_> = tokens
                .iter()
                .enumerate()
                .map(|(i, w)| serde_json::json!({"word":w,"start":i as f64,"end":i as f64+0.2}))
                .collect();
            Mock::given(method("POST"))
                .respond_with(
                    ResponseTemplate::new(200)
                        .set_body_json(serde_json::json!({"text":text,"words":words})),
                )
                .mount(&server)
                .await;
            let dir = tempfile::tempdir().unwrap();
            let mut provider = provider_at(&server.uri(), None);
            provider.segmentation_model_path = dir.path().join("seg");
            provider.embedding_model_path = dir.path().join("emb");
            std::fs::write(&provider.segmentation_model_path, b"synthetic").unwrap();
            std::fs::write(&provider.embedding_model_path, b"synthetic").unwrap();
            let overlap = text == "A B C";
            provider.test_diarizer = Some(std::sync::Arc::new(move || {
                if overlap {
                    return vec![
                        SpeakerTurn {
                            start: 0.0,
                            end: 3.0,
                            speaker_id: 0,
                        },
                        SpeakerTurn {
                            start: 0.9,
                            end: 1.3,
                            speaker_id: 1,
                        },
                    ];
                }
                vec![
                    SpeakerTurn {
                        start: 0.0,
                        end: 0.8,
                        speaker_id: 0,
                    },
                    SpeakerTurn {
                        start: 0.8,
                        end: 1.4,
                        speaker_id: 1,
                    },
                    SpeakerTurn {
                        start: 1.2,
                        end: 3.0,
                        speaker_id: 0,
                    },
                ]
            }));
            let transcript = provider
                .transcribe(
                    dummy_audio(),
                    SttConfig {
                        diarize: true,
                        ..Default::default()
                    },
                    CancellationToken::new(),
                )
                .await
                .unwrap();
            assert_eq!(
                transcript
                    .segments
                    .iter()
                    .map(|s| s.text.as_str())
                    .collect::<String>(),
                text
            );
            if overlap {
                assert!(transcript.segments.iter().any(|s| s.speaker.is_none()));
            } else {
                assert!(
                    transcript
                        .segments
                        .iter()
                        .any(|s| s.speaker.as_deref() == Some("Speaker 2"))
                );
            }
            assert_eq!(transcript.metadata["diarization_attempted"], true);
            server.reset().await;
            Mock::given(method("POST")).respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"text":text,"words":[{"word":tokens[0],"start":0.0,"end":0.2}]}))).mount(&server).await;
            let partial = provider
                .transcribe(
                    dummy_audio(),
                    SttConfig {
                        diarize: true,
                        ..Default::default()
                    },
                    CancellationToken::new(),
                )
                .await
                .unwrap();
            assert_eq!(partial.text, text);
            assert!(partial.segments.is_empty());
            assert_eq!(partial.metadata["diarization_attempted"], false);
            assert_eq!(
                partial.metadata["diarization_failed"],
                "word_alignment_incomplete"
            );
        }
    }

    #[tokio::test]
    async fn missing_and_empty_words_use_segment_diarization() {
        for words in [None, Some(serde_json::json!([]))] {
            let server = MockServer::start().await;
            let mut body = serde_json::json!({"text":"fallback","segments":[{"text":"fallback","start":0.0,"end":1.0}]});
            if let Some(words) = words {
                body["words"] = words;
            }
            Mock::given(method("POST"))
                .respond_with(ResponseTemplate::new(200).set_body_json(body))
                .mount(&server)
                .await;
            let dir = tempfile::tempdir().unwrap();
            let mut provider = provider_at(&server.uri(), None);
            provider.segmentation_model_path = dir.path().join("seg");
            provider.embedding_model_path = dir.path().join("emb");
            std::fs::write(&provider.segmentation_model_path, b"synthetic").unwrap();
            std::fs::write(&provider.embedding_model_path, b"synthetic").unwrap();
            provider.test_diarizer = Some(std::sync::Arc::new(|| {
                vec![crate::diarization::SpeakerTurn {
                    start: 0.0,
                    end: 1.0,
                    speaker_id: 0,
                }]
            }));
            let transcript = provider
                .transcribe(
                    dummy_audio(),
                    SttConfig {
                        diarize: true,
                        ..Default::default()
                    },
                    CancellationToken::new(),
                )
                .await
                .unwrap();
            assert_eq!(transcript.segments[0].speaker.as_deref(), Some("Speaker 1"));
            assert_eq!(transcript.text, "fallback");
            assert!(transcript.metadata["diarization_failed"].is_null());
        }
    }

    #[test]
    fn diarization_available_is_false_without_models() {
        let p = RemoteSttProvider::new(
            "localhost",
            8080,
            "whisper-1",
            /* allow_public */ false,
            None,
            PathBuf::from("/nowhere/seg.onnx"),
            PathBuf::from("/nowhere/emb.onnx"),
        )
        .expect("build");
        assert!(!p.diarization_available());
    }

    #[tokio::test]
    async fn transcribe_returns_promptly_when_cancelled_mid_request() {
        use std::time::{Duration, Instant};
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};

        // Mock server that delays the response by 5 seconds — far longer
        // than the test should tolerate if cancellation works.
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"text": "should not arrive"}))
                    .set_delay(Duration::from_secs(5)),
            )
            .mount(&server)
            .await;

        let provider = provider_at(&server.uri(), None);
        let cancel = CancellationToken::new();
        let cancel_clone = cancel.clone();

        // Cancel after 100ms.
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(100)).await;
            cancel_clone.cancel();
        });

        let started = Instant::now();
        let result = provider
            .transcribe(dummy_audio(), SttConfig::default(), cancel)
            .await;
        let elapsed = started.elapsed();

        // Should have returned an error (cancelled) well under the 5s mock delay.
        assert!(
            result.is_err(),
            "expected Err on cancellation, got {:?}",
            result
        );
        assert!(
            elapsed < Duration::from_secs(2),
            "transcribe should return promptly on cancel, took {:?}",
            elapsed
        );
        // The error should mention cancellation.
        let err = result.unwrap_err();
        let msg = format!("{err}");
        assert!(
            msg.to_lowercase().contains("cancel"),
            "expected error to mention cancel, got: {msg}"
        );
    }

    #[tokio::test]
    async fn segments_without_text_are_skipped() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/audio/transcriptions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "text": "Hello.",
                "segments": [
                    { "start": 0.0, "end": 0.5 },
                    { "start": 0.5, "end": 1.0, "text": "" },
                    { "start": 1.0, "end": 2.0, "text": "Hello." }
                ]
            })))
            .mount(&server)
            .await;

        let provider = provider_at(&server.uri(), None);
        let transcript = provider
            .transcribe(
                dummy_audio(),
                SttConfig::default(),
                CancellationToken::new(),
            )
            .await
            .expect("transcribe");
        assert_eq!(
            transcript.segments.len(),
            1,
            "empty/missing text segments must be filtered"
        );
        assert_eq!(transcript.segments[0].text, "Hello.");
    }

    #[tokio::test]
    async fn set_endpoint_clears_url_cache() {
        let p = RemoteSttProvider::new(
            "localhost",
            8080,
            "whisper-1",
            /* allow_public */ false,
            None,
            PathBuf::from("/no/seg.onnx"),
            PathBuf::from("/no/emb.onnx"),
        )
        .expect("build");

        // Seed the cache manually.
        *p.url_cache.lock().await = Some(endpoint::ResolvedCache {
            url: "http://stale:9999".to_string(),
            resolved_at: std::time::Instant::now(),
        });

        p.set_endpoint(None, false).await.expect("clear endpoint");
        assert!(
            p.url_cache.lock().await.is_none(),
            "cache must be cleared on set_endpoint"
        );
    }

    #[test]
    fn new_blocks_public_host_by_default() {
        let result = RemoteSttProvider::new(
            "api.openai.com",
            8080,
            "whisper-1",
            /* allow_public */ false,
            None,
            std::path::PathBuf::from("/dev/null"),
            std::path::PathBuf::from("/dev/null"),
        );
        assert!(matches!(
            result,
            Err(medical_core::error::AppError::InvalidEndpoint {
                field, ..
            }) if field == "stt_remote_host"
        ));
    }

    #[test]
    fn new_accepts_public_host_when_allow_public() {
        let result = RemoteSttProvider::new(
            "api.openai.com",
            8080,
            "whisper-1",
            /* allow_public */ true,
            None,
            std::path::PathBuf::from("/dev/null"),
            std::path::PathBuf::from("/dev/null"),
        );
        assert!(result.is_ok());
    }

    #[test]
    fn new_accepts_local_hosts_with_default_allow_public() {
        for host in ["localhost", "192.168.1.42", "100.64.0.1", "clinic.local"] {
            let r = RemoteSttProvider::new(
                host,
                8080,
                "whisper-1",
                /* allow_public */ false,
                None,
                std::path::PathBuf::from("/dev/null"),
                std::path::PathBuf::from("/dev/null"),
            );
            assert!(r.is_ok(), "expected Ok for {host}");
        }
    }

    #[test]
    fn new_accepts_empty_host() {
        // Empty host means "use default" — provider-level no-op; Settings save
        // layer enforces the stricter empty-vs-non-empty + mode policy.
        let r = RemoteSttProvider::new(
            "",
            8080,
            "whisper-1",
            /* allow_public */ false,
            None,
            std::path::PathBuf::from("/dev/null"),
            std::path::PathBuf::from("/dev/null"),
        );
        assert!(r.is_ok());
    }

    #[tokio::test]
    async fn set_endpoint_rejects_public_lan_address() {
        let p = RemoteSttProvider::new(
            "localhost",
            8080,
            "whisper-1",
            /* allow_public */ false,
            None,
            std::path::PathBuf::from("/dev/null"),
            std::path::PathBuf::from("/dev/null"),
        )
        .expect("build");
        let bad = medical_core::types::RemoteEndpoint {
            lan: Some("api.openai.com".into()),
            tailscale: None,
            port: 8080,
            bearer: None,
        };
        let r = p.set_endpoint(Some(bad), false).await;
        assert!(matches!(
            r,
            Err(medical_core::error::AppError::InvalidEndpoint { .. })
        ));
    }

    #[tokio::test]
    async fn set_endpoint_accepts_lan_and_tailscale_addresses() {
        let p = RemoteSttProvider::new(
            "localhost",
            8080,
            "whisper-1",
            /* allow_public */ false,
            None,
            std::path::PathBuf::from("/dev/null"),
            std::path::PathBuf::from("/dev/null"),
        )
        .expect("build");
        let good = medical_core::types::RemoteEndpoint {
            lan: Some("192.168.1.42".into()),
            tailscale: Some("100.64.0.1".into()),
            port: 8080,
            bearer: None,
        };
        assert!(p.set_endpoint(Some(good), false).await.is_ok());
    }
}

#[cfg(test)]
mod offline_tests {
    use super::*;
    use medical_core::error::{AppError, OfflineReason, ServiceKind};

    #[tokio::test]
    async fn transcribe_returns_endpoint_offline_when_remote_unreachable() {
        // Bind then immediately drop a TCP listener to get a port that will
        // refuse connections. The OS reclaims the port but new connections to
        // it yield ECONNREFUSED — the canonical "server is down" signal.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);

        // Build the provider pointing at the now-closed port.
        let provider = RemoteSttProvider::new(
            "127.0.0.1",
            port,
            "whisper-1",
            /* allow_public */ false,
            None,
            PathBuf::from("/nonexistent-seg.onnx"),
            PathBuf::from("/nonexistent-emb.onnx"),
        )
        .expect("build provider");

        // Use 1 second of silent 16 kHz mono f32 audio — same shape as the
        // happy-path tests above.
        let audio = AudioData {
            samples: vec![0.0_f32; 16_000],
            sample_rate: 16_000,
            channels: 1,
        };

        let err = provider
            .transcribe(audio, SttConfig::default(), CancellationToken::new())
            .await
            .unwrap_err();

        match err {
            AppError::EndpointOffline {
                service,
                endpoint,
                reason,
                provider_name,
            } => {
                assert_eq!(service, ServiceKind::RemoteStt);
                assert_eq!(
                    reason,
                    OfflineReason::ConnectionRefused,
                    "refused loopback port must yield ConnectionRefused, not {reason:?}"
                );
                assert_eq!(provider_name, "Whisper STT");
                assert!(
                    endpoint.contains("127.0.0.1"),
                    "endpoint should carry the target host; got {endpoint:?}"
                );
            }
            other => panic!("expected EndpointOffline, got {other:?}"),
        }
    }
}
