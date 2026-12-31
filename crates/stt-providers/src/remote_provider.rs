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
//! reroute at runtime — the destination, its bearer and the engine asked for
//! change together, and the URL cache is cleared.
//!
//! # Bound dispatches
//!
//! A provider is rewired in place (Office Sharing starting or stopping on
//! this machine). A pre-upload check must therefore not be about the
//! provider, which can change before the upload: [`RemoteSttProvider::bound`]
//! freezes its current routing into a [`BoundRemote`], and the check and the
//! upload both go through that.
//!
//! # Cancellation
//!
//! The HTTP POST runs under `tokio::select!` with `biased` ordering so
//! cancellation is observed before the HTTP response on each poll. Dropping
//! the request future tears down the reqwest TCP connection.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use futures_core::Stream;
use reqwest::Client;
use tokio::sync::{Mutex, RwLock};
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

use medical_core::error::{AppError, AppResult};
use medical_core::traits::SttProvider;
use medical_core::types::settings::LocalSttEngine;
use medical_core::types::{
    AudioData, AudioStream, RemoteEndpoint, SttConfig, Transcript, TranscriptChunk,
    TranscriptSegment, http_url,
};

use crate::audio_prep;
use crate::client;
#[cfg(test)]
use crate::diarization::ENGINE_PYANNOTE30;
use crate::diarization::{
    DiarizationOutput, diarize_best_available_with_legacy_paths,
    infer_app_data_dir_from_pyannote_path,
};
use crate::endpoint;
use crate::merge;
use crate::whisper::WhisperSegment;

const TRANSCRIBE_TIMEOUT: Duration = Duration::from_secs(600);
const TARGET_SAMPLE_RATE: u32 = 16_000;

#[cfg(test)]
type TestDiarizer = std::sync::Arc<dyn Fn() -> Vec<crate::diarization::SpeakerTurn> + Send + Sync>;

#[cfg(test)]
type TestCancellableDiarizer = std::sync::Arc<
    dyn Fn(CancellationToken) -> AppResult<Vec<crate::diarization::SpeakerTurn>> + Send + Sync,
>;

/// Where the NEXT request from a [`RemoteSttProvider`] goes, and which engine
/// it asks for.
///
/// Whatever decides on behalf of an upload — a language check, a routing
/// hint — has to be about THIS. A provider is built once and settings can
/// change underneath it, so saved configuration is not what will upload.
#[derive(Debug)]
pub struct DispatchTarget {
    /// The engine this provider asks the server for. `None` sends no engine
    /// header and follows the server's own engine.
    pub engine: Option<LocalSttEngine>,
    /// The endpoint the provider follows: the paired office server, or this
    /// machine's own upstream while Office Sharing runs here. `None` for a
    /// server the user typed in, whose engine is unknown and not assumed.
    pub endpoint: Option<RemoteEndpoint>,
}

/// Everything a request needs to know about where it goes: the endpoint it
/// follows (if any), the credential it presents, and the engine it asks for. Read and replaced as ONE unit, so a request never mixes two
/// routings and a rewiring never leaves one of the three behind.
#[derive(Clone)]
struct Route {
    endpoint: Option<RemoteEndpoint>,
    api_key: Option<String>,
    engine: Option<LocalSttEngine>,
    client: Client,
}

/// The credential never reaches `Debug` output.
impl std::fmt::Debug for Route {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Route")
            .field("endpoint", &self.endpoint)
            .field("has_bearer", &self.api_key.is_some())
            .field("engine", &self.engine)
            .finish()
    }
}

impl Route {
    fn target(&self) -> DispatchTarget {
        DispatchTarget {
            engine: self.engine,
            endpoint: self.endpoint.clone(),
        }
    }
}

/// The addresses a request can be sent to, before any credential.
#[derive(Clone, Default, PartialEq, Eq)]
struct Destination {
    lan: Option<String>,
    tailscale: Option<String>,
    port: u16,
    tls_fingerprint: Option<String>,
}

impl Destination {
    fn of(endpoint: &RemoteEndpoint) -> Self {
        Self {
            lan: endpoint.lan.clone(),
            tailscale: endpoint.tailscale.clone(),
            port: endpoint.port,
            tls_fingerprint: endpoint.tls_fingerprint.clone(),
        }
    }
}

/// The last URL a destination resolved to. Shared by a provider and every
/// view bound from it, so binding a dispatch costs no extra probe. An entry
/// is tagged with the destination it was resolved FOR: once a rewiring
/// splits a provider from a view bound before it, neither may be handed the
/// other's URL.
///
/// The mutex is never held across network probing — only for fast-path reads
/// and post-probe writes — so `set_endpoint()` (`clear()`) and concurrent
/// callers never block behind an unreachable-LAN TCP timeout, and an `epoch`
/// counter prevents a slow pre-clear probe from overwriting a cleared slot.
#[derive(Default)]
struct UrlCache {
    slot: Mutex<Option<(Destination, endpoint::ResolvedCache)>>,
    epoch: AtomicU64,
}

impl UrlCache {
    /// [`endpoint::current_base_url`], with the entry kept per destination
    /// and no lock held across the network probe.
    async fn resolve(
        &self,
        endpoint: &Option<RemoteEndpoint>,
        fallback: &str,
    ) -> AppResult<String> {
        let Some(ep) = endpoint.as_ref() else {
            return Ok(fallback.to_string());
        };
        let destination = Destination::of(ep);
        let start_epoch = self.epoch.load(Ordering::Acquire);

        // Fast path: cache hit under a short-lived lock, no network probe.
        {
            let guard = self.slot.lock().await;
            if let Some((cached_dest, entry)) = guard.as_ref()
                && *cached_dest == destination
                && entry.is_fresh()
            {
                return Ok(entry.url.clone());
            }
        }

        // Slow path: probe the network with no locks held.
        let mut entry = None;
        let url = endpoint::current_base_url(endpoint, fallback, &mut entry).await?;

        // Only populate the cache if no explicit `clear()` or `invalidate_url()`
        // occurred while we were probing. Check `epoch` INSIDE the slot lock so
        // a concurrent `invalidate_url` cannot interleave between the check and
        // the write.
        if let Some(entry) = entry {
            let mut guard = self.slot.lock().await;
            if self.epoch.load(Ordering::Acquire) == start_epoch {
                *guard = Some((destination, entry));
            }
        }
        Ok(url)
    }

    async fn clear(&self) {
        self.epoch.fetch_add(1, Ordering::AcqRel);
        *self.slot.lock().await = None;
    }

    /// Evict the cached URL if it still matches `failed_url` (e.g. after an
    /// `EndpointOffline` transport error when roaming off clinic LAN), so the
    /// next retry re-probes LAN → Tailscale immediately instead of hitting the
    /// dead address for the rest of the 30 s TTL.
    async fn invalidate_url(&self, failed_url: &str) {
        let mut guard = self.slot.lock().await;
        if guard
            .as_ref()
            .is_some_and(|(_, entry)| entry.url == failed_url)
        {
            self.epoch.fetch_add(1, Ordering::AcqRel);
            *guard = None;
        }
    }
}

fn build_http_client() -> AppResult<Client> {
    Client::builder()
        .pool_max_idle_per_host(4)
        .connect_timeout(Duration::from_secs(10))
        .timeout(TRANSCRIBE_TIMEOUT)
        // Never follow HTTP redirects automatically: a misconfigured or hostile
        // local proxy returning 3xx to a public host must not bypass the
        // local-only endpoint policy or leak requests externally.
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|e| AppError::stt_provider(format!("Failed to build HTTP client: {e}")))
}

fn build_pinned_http_client(tls_fingerprint: &str) -> AppResult<Client> {
    let tls_cfg = medical_core::tls_pin::build_pinned_client_config(tls_fingerprint)
        .map_err(|e| AppError::stt_provider(format!("Invalid remote STT TLS pin: {e}")))?;
    Client::builder()
        .pool_max_idle_per_host(4)
        .connect_timeout(Duration::from_secs(10))
        .timeout(TRANSCRIBE_TIMEOUT)
        .redirect(reqwest::redirect::Policy::none())
        .tls_backend_preconfigured(tls_cfg)
        .build()
        .map_err(|e| AppError::stt_provider(format!("Failed to build pinned HTTP client: {e}")))
}

fn validate_remote_host(host: &str, allow_public: bool) -> AppResult<()> {
    medical_core::endpoint_policy::validate_local_endpoint(host, allow_public)
        .map_err(|e| AppError::invalid_endpoint_for(e, "stt_remote_host"))?;
    medical_core::types::endpoint::validate_host_syntax(host).map_err(AppError::InvalidInput)?;
    Ok(())
}

fn validate_remote_endpoint(ep: &RemoteEndpoint, allow_public: bool) -> AppResult<()> {
    medical_core::endpoint_policy::validate_endpoint_pair(
        ep.lan.as_deref(),
        ep.tailscale.as_deref(),
        allow_public,
    )
    .map_err(|err| AppError::invalid_endpoint_for(err, "stt_remote_host"))?;
    for host in [ep.lan.as_deref(), ep.tailscale.as_deref()]
        .into_iter()
        .flatten()
    {
        medical_core::types::endpoint::validate_host_syntax(host)
            .map_err(AppError::InvalidInput)?;
    }
    Ok(())
}

/// Remote STT provider that sends audio to an OpenAI-compatible Whisper server.
///
/// Implements [`medical_core::traits::SttProvider`] by POSTing WAV audio to
/// `/v1/audio/transcriptions` and parsing the `verbose_json` response. Speaker
/// diarization runs locally via pyannote, identical to `LocalSttProvider`.
///
/// # Thread Safety
///
/// The routing (endpoint, credential, engine) sits behind one `RwLock` and is
/// read as a unit; the URL cache behind a `Mutex`. Both allow
/// [`set_endpoint()`](Self::set_endpoint) to reroute without `&mut self`.
pub struct RemoteSttProvider {
    client: Client,
    #[cfg(test)]
    test_diarizer: Option<TestDiarizer>,
    #[cfg(test)]
    test_cancellable_diarizer: Option<TestCancellableDiarizer>,
    /// Fallback static base URL used when no `endpoint` is configured.
    base_url: String,
    /// Fallback static API key for `base_url` when `endpoint` is cleared back
    /// to `None` via [`set_endpoint`](Self::set_endpoint). Never sent to a
    /// `RemoteEndpoint` whose own `bearer` is `None`.
    static_api_key: Option<String>,
    model: String,
    segmentation_model_path: PathBuf,
    embedding_model_path: PathBuf,
    app_data_dir: Option<PathBuf>,
    /// The resolved-URL cache, shared with the views bound from this
    /// provider.
    url_cache: Arc<UrlCache>,
    /// Where requests go, how they authenticate and which engine they ask
    /// for.
    route: RwLock<Route>,
    /// Busy (`429`/`503`) retry policy propagated to [`BoundRemote`] and [`client::post_audio_with_retry`].
    retry_policy: client::SttRetryConfig,
}

impl RemoteSttProvider {
    /// Create a new remote STT provider targeting `host:port`.
    ///
    /// Validates that `host` is a LAN/private address unless `allow_public` is true
    /// (see [`medical_core::endpoint_policy::validate_local_endpoint`]), and always
    /// validates bare host syntax. The HTTP client is configured with a 10-second
    /// connect timeout, 600-second request timeout, and redirects disabled.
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
            validate_remote_host(host, allow_public)?;
        }
        let host = if host.is_empty() { "localhost" } else { host };
        let base_url = http_url(host, port);
        let client = build_http_client()?;
        let route_client = client.clone();

        Ok(Self {
            client,
            #[cfg(test)]
            test_diarizer: None,
            #[cfg(test)]
            test_cancellable_diarizer: None,
            base_url,
            static_api_key: api_key.clone(),
            model: model.to_string(),
            segmentation_model_path,
            embedding_model_path,
            app_data_dir: None,
            url_cache: Arc::new(UrlCache::default()),
            route: RwLock::new(Route {
                endpoint: None,
                api_key,
                engine: None,
                client: route_client,
            }),
            retry_policy: client::SttRetryConfig::default(),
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
            validate_remote_host(host, allow_public)?;
        }
        // Same policy set_endpoint enforces: an endpoint supplied at
        // construction must not smuggle a public or malformed host past
        // validation (its bearer would then be sent to an unvalidated host).
        if let Some(ref e) = ep {
            validate_remote_endpoint(e, allow_public)?;
        }
        let host = if host.is_empty() { "localhost" } else { host };
        let base_url = http_url(host, port);
        let client = build_http_client()?;
        let route_client = match ep.as_ref().and_then(|e| e.tls_fingerprint.as_deref()) {
            Some(fp) => build_pinned_http_client(fp)?,
            None => client.clone(),
        };
        // Match `set_endpoint` and the `static_api_key` invariant: when a
        // `RemoteEndpoint` is configured, use its own `bearer` exclusively
        // (never leak a custom server's `static_api_key` to an unrelated
        // endpoint whose `bearer` is `None`). Fall back to `api_key` only when
        // `ep` is `None`.
        let effective_api_key = match ep.as_ref() {
            Some(e) => e.bearer.clone(),
            None => api_key.clone(),
        };
        Ok(Self {
            client,
            #[cfg(test)]
            test_diarizer: None,
            #[cfg(test)]
            test_cancellable_diarizer: None,
            base_url,
            static_api_key: api_key,
            model: model.to_string(),
            segmentation_model_path,
            embedding_model_path,
            app_data_dir: None,
            url_cache: Arc::new(UrlCache::default()),
            route: RwLock::new(Route {
                endpoint: ep,
                api_key: effective_api_key,
                engine: None,
                client: route_client,
            }),
            retry_policy: client::SttRetryConfig::default(),
        })
    }

    /// Explicitly configure the `app_data_dir` used to discover
    /// `pyannote/community-1` models (optional — standard
    /// `{app_data_dir}/models/pyannote/*` paths are inferred automatically).
    pub fn with_app_data_dir(mut self, app_data_dir: PathBuf) -> Self {
        self.app_data_dir = Some(app_data_dir);
        self
    }

    /// Pin the engine this provider asks the office server for on every
    /// request (`x-ferriscribe-stt-engine`). `None` clears the preference.
    pub fn with_engine(mut self, engine: Option<LocalSttEngine>) -> Self {
        self.route.get_mut().engine = engine;
        self
    }

    /// Configure the busy (`429`/`503`) retry policy for remote uploads.
    pub fn with_retry_policy(mut self, policy: client::SttRetryConfig) -> Self {
        self.retry_policy = policy;
        self
    }

    /// Bind the provider's CURRENT routing. Requests through the view go to
    /// that destination, with that credential, asking for that engine — for
    /// as long as the view lives, whatever is done to the provider.
    pub async fn bound(&self) -> BoundRemote {
        let route = self.route.read().await.clone();
        BoundRemote {
            client: route.client.clone(),
            base_url: self.base_url.clone(),
            model: self.model.clone(),
            segmentation_model_path: self.segmentation_model_path.clone(),
            embedding_model_path: self.embedding_model_path.clone(),
            app_data_dir: self.app_data_dir.clone(),
            url_cache: Arc::clone(&self.url_cache),
            route,
            retry_policy: self.retry_policy.clone(),
            #[cfg(test)]
            test_diarizer: self.test_diarizer.clone(),
            #[cfg(test)]
            test_cancellable_diarizer: self.test_cancellable_diarizer.clone(),
        }
    }

    /// Reroute: where the provider sends requests from now on, and which
    /// engine it asks for there.
    ///
    /// The three change together. An engine preference belongs to the server
    /// it was chosen for: carried to a different destination it would ask a
    /// server that never heard of it — or make a language check refuse on
    /// behalf of an engine that is not the one serving. So `engine` is not
    /// optional: whoever reroutes states which engine the new destination is
    /// to be asked for (`None` leaves the choice to the server).
    ///
    /// Invalidates the URL cache, replaces the endpoint, and propagates the
    /// endpoint's bearer into the route so subsequent transcribe requests
    /// authenticate with the current token. Without the last step, an
    /// in-session Unpair → Pair leaves a stale bearer baked in at
    /// construction time — a 401 source if the office admin revoked the
    /// previous client entry.
    pub async fn set_endpoint(
        &self,
        ep: Option<RemoteEndpoint>,
        engine: Option<LocalSttEngine>,
        allow_public: bool,
    ) -> AppResult<()> {
        if let Some(ref e) = ep {
            validate_remote_endpoint(e, allow_public)?;
        }
        // When routing to a RemoteEndpoint, use its bearer exclusively (never
        // leak a custom server's static API key to an unrelated paired/local
        // endpoint). When clearing back to None (static `base_url`), restore
        // the static API key captured at construction.
        let route_client = match ep.as_ref().and_then(|e| e.tls_fingerprint.as_deref()) {
            Some(fp) => build_pinned_http_client(fp)?,
            None => self.client.clone(),
        };
        let api_key = match ep.as_ref() {
            Some(e) => e.bearer.clone(),
            None => self.static_api_key.clone(),
        };
        self.url_cache.clear().await;
        *self.route.write().await = Route {
            endpoint: ep,
            api_key,
            engine,
            client: route_client,
        };
        Ok(())
    }

    fn effective_app_data_dir(&self) -> Option<PathBuf> {
        self.app_data_dir
            .clone()
            .or_else(|| infer_app_data_dir_from_pyannote_path(&self.segmentation_model_path))
    }

    fn diarization_available(&self) -> bool {
        let community1_ready = self
            .effective_app_data_dir()
            .is_some_and(|d| crate::models::is_community1_downloaded(&d));
        let legacy_ready = crate::models::is_downloaded_file(&self.segmentation_model_path)
            && crate::models::is_downloaded_file(&self.embedding_model_path);
        community1_ready || legacy_ready
    }

    /// What the next request from this provider will target — the identity
    /// any pre-upload check has to be about. The provider can be rerouted
    /// after this is read: a check that must hold for the upload goes
    /// through [`Self::bound`] instead.
    pub async fn dispatch_target(&self) -> DispatchTarget {
        self.route.read().await.target()
    }

    /// Upload one recording asking for `engine`, whatever this provider's own
    /// preference is — for a caller that resolved the engine to use just now
    /// and wants THIS request bound to what it resolved. The engine the
    /// server reports back remains authoritative for the transcript.
    pub async fn transcribe_as(
        &self,
        audio: AudioData,
        config: SttConfig,
        cancel: CancellationToken,
        engine: LocalSttEngine,
    ) -> AppResult<Transcript> {
        self.bound()
            .await
            .asking(engine)
            .transcribe(audio, config, cancel)
            .await
    }
}

/// A [`RemoteSttProvider`] bound to ONE routing — destination, credential
/// and engine — for the life of a checked dispatch.
///
/// The provider it came from stays live: settings, pairing and Office
/// Sharing rewire it. None of that reaches this view. A language check made
/// about a `BoundRemote` therefore stays true of the upload made through it,
/// and that upload goes to the server that was checked.
#[derive(Clone)]
pub struct BoundRemote {
    client: Client,
    /// Fallback static base URL, for a server the user typed in.
    base_url: String,
    model: String,
    segmentation_model_path: PathBuf,
    embedding_model_path: PathBuf,
    app_data_dir: Option<PathBuf>,
    /// Shared with the provider this view was bound from.
    url_cache: Arc<UrlCache>,
    route: Route,
    retry_policy: client::SttRetryConfig,
    #[cfg(test)]
    test_diarizer: Option<TestDiarizer>,
    #[cfg(test)]
    test_cancellable_diarizer: Option<TestCancellableDiarizer>,
}

impl BoundRemote {
    /// Where this view's requests go, and which engine they ask for.
    pub fn target(&self) -> DispatchTarget {
        self.route.target()
    }

    /// The same routing, asking for `engine` on every request — for a caller
    /// that has just resolved which engine to use and wants its uploads
    /// (retries included) bound to what it resolved.
    pub fn asking(self, engine: LocalSttEngine) -> Self {
        Self {
            route: Route {
                engine: Some(engine),
                ..self.route
            },
            ..self
        }
    }

    /// [`Self::asking`] as a plain [`SttProvider`].
    pub fn pinned(&self, engine: LocalSttEngine) -> Arc<dyn SttProvider + Send + Sync> {
        Arc::new(self.clone().asking(engine))
    }

    async fn current_base_url(&self) -> AppResult<String> {
        self.url_cache
            .resolve(&self.route.endpoint, &self.base_url)
            .await
    }

    fn effective_app_data_dir(&self) -> Option<PathBuf> {
        self.app_data_dir
            .clone()
            .or_else(|| infer_app_data_dir_from_pyannote_path(&self.segmentation_model_path))
    }

    fn diarization_available(&self) -> bool {
        let community1_ready = self
            .effective_app_data_dir()
            .is_some_and(|d| crate::models::is_community1_downloaded(&d));
        let legacy_ready = crate::models::is_downloaded_file(&self.segmentation_model_path)
            && crate::models::is_downloaded_file(&self.embedding_model_path);
        community1_ready || legacy_ready
    }

    async fn post_audio(
        &self,
        base_url: &str,
        wav_bytes: Vec<u8>,
        language: Option<&str>,
        decode: client::RemoteDecodeOptions,
        cancel: &CancellationToken,
    ) -> AppResult<client::VerboseJson> {
        client::post_audio_with_retry(
            &self.client,
            base_url,
            &self.model,
            self.route.api_key.as_deref(),
            self.route.engine,
            wav_bytes,
            language,
            decode,
            &self.retry_policy,
            cancel,
        )
        .await
    }
    /// The whole of a remote transcription, against this view's routing.
    async fn transcribe_route(
        &self,
        audio: AudioData,
        config: SttConfig,
        cancel: CancellationToken,
    ) -> AppResult<Transcript> {
        // Pre-check: bail immediately if the caller already cancelled before
        // paying for endpoint probing or CPU-bound audio preprocessing.
        if cancel.is_cancelled() {
            return Err(AppError::Cancelled);
        }

        let duration = audio.duration_seconds();

        // Resolve the server URL once for this transcription (cached 30s),
        // and post to exactly that URL. Select against cancellation so a
        // mid-probe cancel aborts unreachable-LAN TCP probes immediately.
        let resolved_server = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(AppError::Cancelled),
            res = self.current_base_url() => res?,
        };

        if cancel.is_cancelled() {
            return Err(AppError::Cancelled);
        }

        // Stage 1: resample to 16 kHz mono f32, boost quiet input, trim
        // trailing silence (skipped when explicitly targeting Cohere to match
        // `CohereLocalSttProvider`), and encode the PCM WAV — on the blocking
        // pool. The 16 kHz f32 buffer comes back directly for zero-round-trip
        // local diarization.
        let cancel_prep = cancel.clone();
        let skip_silence_trim = self.route.engine == Some(LocalSttEngine::Cohere);
        let (wav_bytes, audio_16k) = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(AppError::Cancelled),
            res = tokio::task::spawn_blocking(move || {
                let mut audio_16k_raw = audio_prep::to_16k_mono_f32(&audio);
                if cancel_prep.is_cancelled() {
                    return None;
                }
                if audio_16k_raw.is_empty() {
                    return Some((Vec::new(), Vec::new()));
                }
                // Boost quiet input first so low-level loopback recordings
                // clear the silence gate and preserve i16 dynamic range.
                let gain = audio_prep::boost_quiet_audio(&mut audio_16k_raw);
                if gain > 1.0 {
                    tracing::info!(gain, "boosted quiet recording before silence gate");
                }
                let audio_16k = if skip_silence_trim {
                    audio_16k_raw
                } else {
                    audio_prep::trim_trailing_silence(&audio_16k_raw, audio_prep::SILENCE_RMS)
                };
                if cancel_prep.is_cancelled() {
                    return None;
                }
                if audio_16k.is_empty() {
                    return Some((Vec::new(), Vec::new()));
                }
                let samples_i16 = audio_prep::f32_to_i16(&audio_16k);
                let wav_bytes = audio_prep::write_pcm16_wav_bytes(&samples_i16, TARGET_SAMPLE_RATE);
                Some((wav_bytes, audio_16k))
            }) => match res.map_err(|e| AppError::stt_provider(format!("Audio preprocessing task panicked: {e}")))? {
                Some(pair) => pair,
                None => return Err(AppError::Cancelled),
            },
        };

        // Post-preprocessing check: bail before uploading if cancelled while
        // the blocking pool finished.
        if cancel.is_cancelled() {
            return Err(AppError::Cancelled);
        }

        // Short-circuit empty/corrupt-header audio before sending a 44-byte
        // empty WAV over HTTP or invoking local diarization.
        if audio_16k.is_empty() {
            info!("Skipping remote STT upload: preprocessed audio buffer is empty");
            return Ok(Transcript {
                text: String::new(),
                segments: Vec::new(),
                language: config.language,
                duration_seconds: Some(duration),
                provider: "remote".to_owned(),
                metadata: serde_json::json!({
                    "server": resolved_server,
                    "model": self.model,
                    "stt_engine": Option::<String>::None,
                    "word_alignment_complete": false,
                    "diarization": false,
                    "diarization_engine": Option::<&str>::None,
                    "diarization_raw": Option::<serde_json::Value>::None,
                    "diarization_attempted": false,
                    "diarization_failed": Option::<&str>::None,
                }),
            });
        }

        // Stage 2 + Stage 3 IN PARALLEL via `tokio::join!`:
        // - Upload WAV to the remote STT server (`post_audio`).
        // - Concurrently run local pyannote diarization on `audio_16k` (when
        //   requested and models are present).
        // A child CancellationToken ensures that both caller cancellation AND
        // remote HTTP failures (e.g. `EndpointOffline`) stop local diarization
        // promptly at the next batch/embedding boundary.
        let precomputed = config
            .diarize
            .then_some(config.precomputed_diarization.as_ref())
            .flatten()
            .map(DiarizationOutput::from_precomputed);
        let models_available = self.diarization_available();
        let has_diarization_source = precomputed.is_some() || models_available;
        let should_run_diarization = config.diarize && precomputed.is_none() && models_available;
        let app_data_dir = self.effective_app_data_dir();
        let diar_cancel = cancel.child_token();
        let diar_cancel_on_post_err = diar_cancel.clone();

        let decode_opts = client::RemoteDecodeOptions {
            best_of: config.best_of,
            no_context: config.no_context,
        };
        let post_fut = async {
            let res = self
                .post_audio(
                    &resolved_server,
                    wav_bytes,
                    config.language.as_deref(),
                    decode_opts,
                    &cancel,
                )
                .await;
            if res.is_err() {
                diar_cancel_on_post_err.cancel();
            }
            res
        };

        let diar_fut = async {
            if !should_run_diarization {
                return None;
            }
            let seg_path = self.segmentation_model_path.clone();
            let emb_path = self.embedding_model_path.clone();
            let app_dir = app_data_dir.clone();
            let max_speakers = config.num_speakers.map(|m| m as usize);
            let diar_cancel_worker = diar_cancel.clone();
            #[cfg(test)]
            let test_diarizer = self.test_diarizer.clone();
            #[cfg(test)]
            let test_cancellable_diarizer = self.test_cancellable_diarizer.clone();
            let res = tokio::task::spawn_blocking(move || {
                #[cfg(test)]
                if let Some(diarizer) = test_cancellable_diarizer {
                    return diarizer(diar_cancel_worker).map(|turns| DiarizationOutput {
                        turns,
                        exclusive_turns: None,
                        engine: ENGINE_PYANNOTE30,
                    });
                }
                #[cfg(test)]
                if let Some(diarizer) = test_diarizer {
                    return Ok(DiarizationOutput {
                        turns: diarizer(),
                        exclusive_turns: None,
                        engine: ENGINE_PYANNOTE30,
                    });
                }
                diarize_best_available_with_legacy_paths(
                    app_dir.as_deref(),
                    &seg_path,
                    &emb_path,
                    &audio_16k,
                    TARGET_SAMPLE_RATE,
                    max_speakers,
                    None,
                    Some(&diar_cancel_worker),
                )
            })
            .await;
            Some(res)
        };

        let (post_result, diar_result) = tokio::join!(post_fut, diar_fut);

        // On EndpointOffline, evict the cached URL so a retry after roaming off
        // clinic LAN immediately re-probes LAN → Tailscale.
        let parsed = match post_result {
            Ok(parsed) => parsed,
            Err(e @ AppError::EndpointOffline { .. }) => {
                self.url_cache.invalidate_url(&resolved_server).await;
                return Err(e);
            }
            Err(e) => return Err(e),
        };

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

        // Validate and trim the server's segments into `WhisperSegment`s so
        // invalid/inverted timestamps never silently break speaker overlap.
        let mut whisper_segments: Vec<WhisperSegment> = Vec::with_capacity(parsed.segments.len());
        for s in parsed.segments {
            let start = s.start as f64;
            let end = s.end as f64;
            if !start.is_finite() || !end.is_finite() || start < 0.0 || end < start {
                return Err(AppError::stt_provider("Invalid remote segment timestamps"));
            }
            let Some(text) = s.text else {
                continue;
            };
            let trimmed = text.trim();
            if trimmed.is_empty() {
                continue;
            }
            whisper_segments.push(WhisperSegment {
                start,
                end,
                text: trimmed.to_owned(),
            });
        }

        let is_cohere = remote_engine.as_deref() == Some("cohere");
        let prefer_words_for_text = !words.is_empty() && (is_cohere || whisper_segments.is_empty());

        let full_text = server_text.unwrap_or_else(|| {
            let source = if prefer_words_for_text {
                &words
            } else if !whisper_segments.is_empty() {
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
        let word_alignment_complete = !words.is_empty() && {
            let aligned = merge::word_spans_graceful(&full_text, &words);
            crate::is_word_alignment_usable(
                &full_text,
                &aligned,
                merge::DEFAULT_MIN_ALIGNMENT_COVERAGE,
            )
        };

        // Use word-level attribution for Cohere / segment-less responses, AND
        // for remote Whisper responses with `diarize: true` whenever graceful
        // alignment coverage >= 0.5. Keep `diarize: false` preserving
        // `whisper_segments` as before.
        let use_word_spans = !words.is_empty()
            && (is_cohere
                || whisper_segments.is_empty()
                || (config.diarize && word_alignment_complete));

        // Reconcile the concurrent diarization result against the exact
        // metadata contract:
        // Check `has_diarization_source` FIRST so missing diarization models
        // always surface as Skipped (`models_unavailable`) rather than
        // `word_alignment_incomplete`.
        let requires_word_alignment = is_cohere || whisper_segments.is_empty();
        let alignment_blocks_diarization =
            (requires_word_alignment && !words.is_empty() && !word_alignment_complete)
                || (is_cohere
                    && words.is_empty()
                    && whisper_segments.is_empty()
                    && !full_text.is_empty());

        let (
            speaker_turns,
            exclusive_turns,
            diarization_engine,
            diarization_attempted,
            diarization_failed,
        ) = if !config.diarize {
            (Vec::new(), None, None, false, None)
        } else if !has_diarization_source {
            warn!("Diarization requested but diarization models not found — skipping");
            (Vec::new(), None, None, false, None)
        } else if alignment_blocks_diarization {
            (
                Vec::new(),
                None,
                None,
                false,
                Some("word_alignment_incomplete".to_string()),
            )
        } else if let Some(pre) = precomputed {
            (pre.turns, pre.exclusive_turns, Some(pre.engine), true, None)
        } else {
            let (turns, exclusive, engine, failure) = match diar_result {
                Some(Ok(Ok(out))) => (out.turns, out.exclusive_turns, Some(out.engine), None),
                Some(Ok(Err(AppError::Cancelled))) => (Vec::new(), None, None, None),
                Some(Ok(Err(e))) => {
                    warn!(error = %e, "Diarization failed — proceeding without speaker labels");
                    (
                        Vec::new(),
                        None,
                        None,
                        Some(format!("diarization failed: {e}")),
                    )
                }
                Some(Err(e)) => {
                    warn!(error = %e, "Diarization task panicked — proceeding without speaker labels");
                    (
                        Vec::new(),
                        None,
                        None,
                        Some(format!("diarization task panicked: {e}")),
                    )
                }
                None => (Vec::new(), None, None, None),
            };
            (turns, exclusive, engine, true, failure)
        };

        // Word spans preserve the server's verbatim text, including untimed punctuation.
        if cancel.is_cancelled() {
            return Err(AppError::Cancelled);
        }
        let merge_opts = merge::MergeOptions {
            exclusive_turns: exclusive_turns.as_deref(),
            ..merge::MergeOptions::default()
        };
        let mut merged: Vec<TranscriptSegment> = if use_word_spans {
            if word_alignment_complete {
                merge::merge_words_with_speakers_v2(&full_text, &words, &speaker_turns, &merge_opts)
                    .segments
            } else if !whisper_segments.is_empty() && !is_cohere {
                merge::merge_segments_with_speakers_v2(
                    &whisper_segments,
                    &speaker_turns,
                    &merge_opts,
                )
            } else {
                Vec::new()
            }
        } else {
            merge::merge_segments_with_speakers_v2(&whisper_segments, &speaker_turns, &merge_opts)
        };
        // Match `CohereLocalSttProvider`: when falling back with empty segments
        // and non-empty text (e.g. incomplete word alignment or text-only
        // server response), emit one unlabeled `[0.0..duration]` segment.
        if merged.is_empty() && !full_text.is_empty() {
            merged.push(TranscriptSegment {
                text: full_text.clone(),
                start: 0.0,
                end: duration,
                speaker: None,
                confidence: None,
            });
        }

        info!(
            segments = merged.len(),
            text_len = full_text.len(),
            engine = diarization_engine.unwrap_or("none"),
            "Remote transcription complete"
        );

        let diarization_raw = crate::diarization::DiarizationOutput::serialize_raw_metadata(
            &speaker_turns,
            exclusive_turns.as_deref(),
            diarization_engine,
            diarization_attempted,
            diarization_failed.as_deref(),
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
}

#[async_trait]
impl SttProvider for BoundRemote {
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
        self.transcribe_route(audio, config, cancel).await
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

    /// The provider's routing as it is when the call starts, held for the
    /// whole request.
    async fn transcribe(
        &self,
        audio: AudioData,
        config: SttConfig,
        cancel: CancellationToken,
    ) -> AppResult<Transcript> {
        self.bound().await.transcribe(audio, config, cancel).await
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
    use wiremock::matchers::{header, header_exists, method, path};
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
            tls_fingerprint: None,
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

    pub(super) fn dummy_audio() -> AudioData {
        // 1 second of silent 16 kHz mono f32.
        AudioData {
            samples: vec![0.0_f32; 16_000],
            sample_rate: 16_000,
            channels: 1,
        }
    }

    pub(super) fn verbose_body() -> serde_json::Value {
        serde_json::json!({
            "text": "Hello patient.",
            "segments": [
                { "start": 0.0, "end": 1.0, "text": "Hello patient." }
            ],
            "language": "en",
            "duration": 1.0
        })
    }

    pub(super) fn provider_at(base: &str, api_key: Option<String>) -> RemoteSttProvider {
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

    /// `with_engine` pins the engine this client asks the office server for.
    /// A provider without a preference stays headerless — the v0.88.x wire
    /// shape, which an older server routes to its active engine.
    #[tokio::test]
    async fn provider_sends_the_configured_remote_engine_and_is_headerless_by_default() {
        use medical_core::types::settings::LocalSttEngine;
        for engine in [
            None,
            Some(LocalSttEngine::Whisper),
            Some(LocalSttEngine::Cohere),
        ] {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .and(path("/v1/audio/transcriptions"))
                .respond_with(ResponseTemplate::new(200).set_body_json(verbose_body()))
                .mount(&server)
                .await;

            let transcript = provider_at(&server.uri(), None)
                .with_engine(engine)
                .transcribe(
                    dummy_audio(),
                    SttConfig::default(),
                    CancellationToken::new(),
                )
                .await
                .unwrap();

            assert_eq!(transcript.provider, "remote");
            let requests = server.received_requests().await.unwrap();
            assert_eq!(requests.len(), 1);
            assert_eq!(
                requests[0]
                    .headers
                    .get("x-ferriscribe-stt-engine")
                    .and_then(|value| value.to_str().ok()),
                engine.map(LocalSttEngine::as_str),
                "{engine:?}"
            );
        }
    }

    /// Downstream behaviour (word-span diarization merge, Cohere repetition
    /// bypass) keys on the engine the server REPORTS, never on the one the
    /// client requested — a server may legitimately serve the other engine.
    #[tokio::test]
    async fn served_engine_identity_wins_over_the_requested_engine() {
        use medical_core::types::settings::LocalSttEngine;
        let server = MockServer::start().await;
        let text = "I,  I... 是的！";
        Mock::given(method("POST"))
            .and(path("/v1/audio/transcriptions"))
            .and(header(
                "x-ferriscribe-stt-engine",
                LocalSttEngine::Whisper.as_str(),
            ))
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
            .with_engine(Some(LocalSttEngine::Whisper))
            .transcribe(
                dummy_audio(),
                SttConfig::default(),
                CancellationToken::new(),
            )
            .await
            .unwrap();

        assert_eq!(transcript.text, text, "verbatim word spans survive");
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
        assert_eq!(transcript.segments.len(), 1);
        assert_eq!(transcript.segments[0].text, "Keep all these words.");
        assert!(transcript.segments[0].speaker.is_none());
        assert_eq!(transcript.segments[0].start, 0.0);
        assert_eq!(transcript.segments[0].end, 1.0);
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
            assert_eq!(partial.segments.len(), 1);
            assert_eq!(partial.segments[0].text, text);
            assert!(partial.segments[0].speaker.is_none());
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

    /// The resolved-URL cache is shared by a provider and the views bound
    /// from it, and an entry only ever serves the destination it was
    /// resolved for. A rewiring must not hand the new route — or a view
    /// still on the old one — the other's URL.
    #[tokio::test]
    async fn a_cached_url_never_serves_another_destination() {
        use std::net::TcpListener;
        fn paired(port: u16) -> RemoteEndpoint {
            RemoteEndpoint {
                lan: Some("127.0.0.1".into()),
                tailscale: None,
                port,
                bearer: None,
                tls_fingerprint: None,
            }
        }
        // A live server for the old destination, so its URL resolves.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let old_port = listener.local_addr().unwrap().port();
        let p = RemoteSttProvider::new_with_endpoint(
            "localhost",
            9,
            "whisper-1",
            false,
            None,
            PathBuf::from("/no/seg.onnx"),
            PathBuf::from("/no/emb.onnx"),
            Some(paired(old_port)),
        )
        .expect("build");

        // A view bound to the old destination, and the shared cache filled
        // with that destination's URL.
        let view = p.bound().await;
        assert_eq!(
            view.current_base_url().await.unwrap(),
            format!("http://127.0.0.1:{old_port}")
        );

        // The provider is rerouted to ANOTHER paired destination: the fresh
        // cache entry for its old one is not served to it.
        let other = TcpListener::bind("127.0.0.1:0").unwrap();
        let other_port = other.local_addr().unwrap().port();
        p.set_endpoint(Some(paired(other_port)), None, false)
            .await
            .expect("reroute");
        assert_eq!(
            p.bound().await.current_base_url().await.unwrap(),
            format!("http://127.0.0.1:{other_port}"),
            "the new destination gets its own URL, not the old one's"
        );

        // The view bound before the rewiring still resolves ITS destination.
        assert_eq!(
            view.current_base_url().await.unwrap(),
            format!("http://127.0.0.1:{old_port}")
        );

        // And a typed-in server needs no resolution at all.
        p.set_endpoint(None, None, false)
            .await
            .expect("clear endpoint");
        assert_eq!(
            p.bound().await.current_base_url().await.unwrap(),
            "http://localhost:9"
        );
    }

    /// A view reports the routing it was bound with — destination,
    /// credential and engine — not the provider's current one.
    #[tokio::test]
    async fn a_bound_view_holds_the_routing_it_was_bound_with() {
        use medical_core::types::settings::LocalSttEngine;
        fn endpoint(port: u16, bearer: Option<&str>) -> RemoteEndpoint {
            RemoteEndpoint {
                lan: Some("127.0.0.1".into()),
                tailscale: None,
                port,
                bearer: bearer.map(str::to_owned),
                tls_fingerprint: None,
            }
        }
        let remote = Arc::new(
            RemoteSttProvider::new_with_endpoint(
                "localhost",
                9,
                "whisper-1",
                false,
                None,
                PathBuf::new(),
                PathBuf::new(),
                Some(endpoint(8100, Some("first-token"))),
            )
            .expect("provider")
            .with_engine(Some(LocalSttEngine::Cohere)),
        );
        let view = remote.bound().await;

        remote
            .set_endpoint(
                Some(endpoint(8200, Some("second-token"))),
                Some(LocalSttEngine::Whisper),
                false,
            )
            .await
            .expect("rewire");

        let held = view.target();
        assert_eq!(held.engine, Some(LocalSttEngine::Cohere));
        assert_eq!(held.endpoint.as_ref().map(|ep| ep.port), Some(8100));
        assert_eq!(
            held.endpoint.and_then(|ep| ep.bearer).as_deref(),
            Some("first-token")
        );
        // The provider itself reports the new routing, engine included.
        let live = remote.dispatch_target().await;
        assert_eq!(live.engine, Some(LocalSttEngine::Whisper));
        assert_eq!(live.endpoint.as_ref().map(|ep| ep.port), Some(8200));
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
            tls_fingerprint: None,
        };
        let r = p.set_endpoint(Some(bad), None, false).await;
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
            tls_fingerprint: None,
        };
        assert!(p.set_endpoint(Some(good), None, false).await.is_ok());
    }
    /// Whatever decides on behalf of an upload — a language check, a routing
    /// hint — must be about the provider that will really send it, not about
    /// saved configuration.
    #[tokio::test]
    async fn dispatch_target_reports_where_the_next_request_really_goes() {
        use medical_core::types::settings::LocalSttEngine;
        let paired = RemoteSttProvider::new_with_endpoint(
            "localhost",
            8080,
            "whisper-1",
            false,
            None,
            PathBuf::new(),
            PathBuf::new(),
            Some(RemoteEndpoint {
                lan: Some("127.0.0.1".into()),
                tailscale: Some("100.64.0.9".into()),
                port: 8081,
                bearer: Some("pairing-token".into()),
                tls_fingerprint: None,
            }),
        )
        .expect("provider")
        .with_engine(Some(LocalSttEngine::Cohere));

        let target = paired.dispatch_target().await;

        assert_eq!(target.engine, Some(LocalSttEngine::Cohere));
        let endpoint = target.endpoint.as_ref().expect("the paired server");
        assert_eq!(endpoint.port, 8081);
        assert_eq!(endpoint.tailscale.as_deref(), Some("100.64.0.9"));
        assert_eq!(endpoint.bearer.as_deref(), Some("pairing-token"));
        assert!(
            !format!("{target:?}").contains("pairing-token"),
            "the bearer never reaches Debug output"
        );

        let custom =
            provider_at("http://127.0.0.1:9", None).with_engine(Some(LocalSttEngine::Whisper));
        let target = custom.dispatch_target().await;
        assert_eq!(target.engine, Some(LocalSttEngine::Whisper));
        assert!(
            target.endpoint.is_none(),
            "a server typed in by the user is not a paired one"
        );
    }

    /// A check that has just resolved which engine to use can bind THIS
    /// upload to it: the request names the engine on the wire, whatever the
    /// provider's own preference is.
    #[tokio::test]
    async fn a_pinned_upload_names_the_checked_engine_on_the_wire() {
        use medical_core::types::settings::LocalSttEngine;
        let server = MockServer::start().await;
        // The check resolved Whisper: a request naming it is accepted. It is
        // the FIRST matching mock, so it wins over the catch-alls below.
        Mock::given(method("POST"))
            .and(path("/v1/audio/transcriptions"))
            .and(header("x-ferriscribe-stt-engine", "whisper"))
            .respond_with(ResponseTemplate::new(200).set_body_json(verbose_body()))
            .expect(1)
            .mount(&server)
            .await;
        // Any OTHER engine selection is refused, so a request that did not
        // name Whisper could not pass this test.
        Mock::given(method("POST"))
            .and(path("/v1/audio/transcriptions"))
            .and(header_exists("x-ferriscribe-stt-engine"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&server)
            .await;
        // The provider follows the server (no preference of its own): its
        // ordinary request carries no engine header.
        Mock::given(method("POST"))
            .and(path("/v1/audio/transcriptions"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&server)
            .await;
        let provider = provider_at(&server.uri(), None);

        let pinned = provider
            .transcribe_as(
                dummy_audio(),
                SttConfig::default(),
                CancellationToken::new(),
                LocalSttEngine::Whisper,
            )
            .await
            .expect("the pinned upload names the checked engine");

        assert_eq!(pinned.text, "Hello patient.");
        assert_eq!(pinned.provider, "remote");
    }

    /// Pinning the request does not make the client the authority: the
    /// engine the server REPORTS is still what the transcript carries.
    #[tokio::test]
    async fn a_pinned_upload_still_takes_its_identity_from_the_response() {
        use medical_core::types::settings::LocalSttEngine;
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/audio/transcriptions"))
            .and(header("x-ferriscribe-stt-engine", "whisper"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("x-ferriscribe-stt-engine", "cohere")
                    .set_body_json(verbose_body()),
            )
            .mount(&server)
            .await;

        let transcript = provider_at(&server.uri(), None)
            .transcribe_as(
                dummy_audio(),
                SttConfig::default(),
                CancellationToken::new(),
                LocalSttEngine::Whisper,
            )
            .await
            .expect("upload");

        assert_eq!(transcript.metadata["stt_engine"], "cohere");
    }
    /// A checked dispatch must upload to the server it was checked against.
    /// Rewiring the provider it came from — Office Sharing starting or
    /// stopping on this machine — moves the PROVIDER. It must not move a
    /// dispatch already bound to the previous server: its destination,
    /// credential and engine are what the check approved.
    #[tokio::test]
    async fn a_checked_upload_keeps_its_destination_when_the_provider_is_rewired() {
        use medical_core::types::settings::LocalSttEngine;
        fn endpoint(port: u16, bearer: Option<&str>) -> RemoteEndpoint {
            RemoteEndpoint {
                lan: Some("127.0.0.1".into()),
                tailscale: None,
                port,
                bearer: bearer.map(str::to_owned),
                tls_fingerprint: None,
            }
        }
        let checked = MockServer::start().await;
        let local = MockServer::start().await;
        // The checked server: a paired proxy, serving exactly the request
        // the check approved — Whisper named, the pairing's bearer presented.
        Mock::given(method("POST"))
            .and(path("/v1/audio/transcriptions"))
            .and(header("x-ferriscribe-stt-engine", "whisper"))
            .and(header("authorization", "Bearer pairing-token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(verbose_body()))
            .expect(1)
            .mount(&checked)
            .await;
        Mock::given(method("POST"))
            .and(path("/v1/audio/transcriptions"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&checked)
            .await;
        // The local upstream serves anything: an upload that followed the
        // rewiring would succeed silently, so its count is what is asserted.
        Mock::given(method("POST"))
            .and(path("/v1/audio/transcriptions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(verbose_body()))
            .expect(0)
            .mount(&local)
            .await;

        // Built the way the app builds it: the pairing's bearer is the
        // credential the provider presents.
        let remote = Arc::new(
            RemoteSttProvider::new_with_endpoint(
                "localhost",
                9,
                "whisper-1",
                false,
                Some("pairing-token".into()),
                PathBuf::new(),
                PathBuf::new(),
                Some(endpoint(checked.address().port(), Some("pairing-token"))),
            )
            .expect("provider"),
        );
        let pinned = remote.bound().await.pinned(LocalSttEngine::Whisper);

        // Office Sharing starts on this machine: the PROVIDER now follows the
        // local upstream.
        remote
            .set_endpoint(Some(endpoint(local.address().port(), None)), None, false)
            .await
            .expect("rewire");

        pinned
            .transcribe(
                dummy_audio(),
                SttConfig::default(),
                CancellationToken::new(),
            )
            .await
            .expect("the checked upload");

        checked.verify().await;
        local.verify().await;
    }

    /// A pinned view is a plain `SttProvider`: whatever uploads through it —
    /// a first pass or a retry — names the fixed engine every time.
    #[tokio::test]
    async fn a_pinned_view_names_its_fixed_engine_on_every_request() {
        use medical_core::types::settings::LocalSttEngine;
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/audio/transcriptions"))
            .and(header("x-ferriscribe-stt-engine", "cohere"))
            .respond_with(ResponseTemplate::new(200).set_body_json(verbose_body()))
            .expect(2)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/v1/audio/transcriptions"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&server)
            .await;
        let remote = Arc::new(provider_at(&server.uri(), None));
        let pinned = remote.bound().await.pinned(LocalSttEngine::Cohere);

        assert_eq!(pinned.name(), "remote");
        assert!(!pinned.supports_streaming());
        for _ in 0..2 {
            pinned
                .transcribe(
                    dummy_audio(),
                    SttConfig::default(),
                    CancellationToken::new(),
                )
                .await
                .expect("every request through the view names the engine");
        }
    }
}

#[cfg(test)]
mod offline_tests {
    use super::tests::{dummy_audio, provider_at, verbose_body};
    use super::*;
    use medical_core::error::{AppError, OfflineReason, ServiceKind};
    use wiremock::matchers::{header, header_exists, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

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

    #[tokio::test]
    async fn transcribe_pre_cancelled_bails_before_probing_or_uploading() {
        // Closed port — if `transcribe_route` probed it, this would fail with
        // EndpointOffline instead of Cancelled.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let dead_port = listener.local_addr().unwrap().port();
        drop(listener);

        let ep = RemoteEndpoint {
            lan: Some("127.0.0.1".into()),
            tailscale: None,
            port: dead_port,
            bearer: None,
            tls_fingerprint: None,
        };
        let provider = RemoteSttProvider::new_with_endpoint(
            "127.0.0.1",
            dead_port,
            "whisper-1",
            false,
            None,
            PathBuf::from("/nonexistent-seg.onnx"),
            PathBuf::from("/nonexistent-emb.onnx"),
            Some(ep),
        )
        .expect("build provider");

        let cancel = CancellationToken::new();
        cancel.cancel();

        let audio = AudioData {
            samples: vec![0.0_f32; 16_000],
            sample_rate: 16_000,
            channels: 1,
        };
        let err = provider
            .transcribe(audio, SttConfig::default(), cancel)
            .await
            .unwrap_err();
        assert!(
            matches!(err, AppError::Cancelled),
            "pre-cancelled transcribe must return Cancelled immediately, got {err:?}"
        );
    }

    #[tokio::test]
    async fn set_endpoint_does_not_block_behind_inflight_url_probe_and_cancel_aborts_probe() {
        // Non-routable RFC 1918 LAN IP: TCP connect hangs until timeout on
        // standard networks, letting us verify both mid-probe cancellation and
        // that UrlCache drops its mutex before probing (so set_endpoint does
        // not stall behind it).
        let hanging_ep = RemoteEndpoint {
            lan: Some("10.255.255.1".into()),
            tailscale: None,
            port: 9999,
            bearer: None,
            tls_fingerprint: None,
        };
        let provider = Arc::new(
            RemoteSttProvider::new_with_endpoint(
                "127.0.0.1",
                9,
                "whisper-1",
                false,
                None,
                PathBuf::from("/nonexistent-seg.onnx"),
                PathBuf::from("/nonexistent-emb.onnx"),
                Some(hanging_ep),
            )
            .expect("build provider"),
        );

        let cancel = CancellationToken::new();
        let bound = provider.bound().await;
        let audio = AudioData {
            samples: vec![0.0_f32; 16_000],
            sample_rate: 16_000,
            channels: 1,
        };

        let cancel_bg = cancel.clone();
        let probe_task = tokio::spawn(async move {
            bound
                .transcribe(audio, SttConfig::default(), cancel_bg)
                .await
        });

        // Give the probe task a moment to enter `current_base_url()`.
        tokio::time::sleep(Duration::from_millis(25)).await;

        // `set_endpoint` calls `url_cache.clear().await`, which previously
        // deadlocked until the multi-second probe timed out.
        tokio::time::timeout(
            Duration::from_millis(200),
            provider.set_endpoint(None, None, false),
        )
        .await
        .expect("set_endpoint must not block behind an in-flight URL probe")
        .expect("set_endpoint");

        // Cancel the in-flight probe and verify it exits promptly (without
        // waiting out the full LAN TCP probe timeout).
        cancel.cancel();
        let result = tokio::time::timeout(Duration::from_millis(200), probe_task)
            .await
            .expect("mid-probe cancel must return promptly")
            .expect("probe task join");

        // On hosts with a default route, the probe was still hanging and
        // cancellation wins; on isolated sandboxes where 10.255.255.1 returns
        // ENETUNREACH immediately before sleep(25ms), EndpointOffline is valid.
        match result {
            Err(AppError::Cancelled) => {}
            Err(AppError::EndpointOffline { .. }) => {}
            other => panic!("expected Cancelled (or immediate EndpointOffline), got {other:?}"),
        }
    }

    #[tokio::test]
    async fn whisper_server_with_both_segments_and_words_preserves_segments_and_diarizes() {
        use crate::diarization::SpeakerTurn;
        let server = MockServer::start().await;
        // Whisper server returns both `segments` (with leading spaces!) and
        // `words` whose token doesn't align cleanly with `text` ("$5" vs "5").
        Mock::given(method("POST"))
            .and(path("/v1/audio/transcriptions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "text": "Cost is $5. Thank you.",
                "segments": [
                    { "start": 0.0, "end": 1.0, "text": " Cost is $5." },
                    { "start": 1.0, "end": 2.0, "text": " Thank you." }
                ],
                "words": [
                    { "start": 0.0, "end": 0.3, "word": "Cost" },
                    { "start": 0.3, "end": 0.6, "word": "is" },
                    { "start": 0.6, "end": 1.0, "word": "five" }
                ]
            })))
            .mount(&server)
            .await;

        let dir = tempfile::tempdir().unwrap();
        let mut provider = provider_at(&server.uri(), None);
        provider.segmentation_model_path = dir.path().join("seg");
        provider.embedding_model_path = dir.path().join("emb");
        std::fs::write(&provider.segmentation_model_path, b"synthetic").unwrap();
        std::fs::write(&provider.embedding_model_path, b"synthetic").unwrap();
        provider.test_diarizer = Some(Arc::new(|| {
            vec![
                SpeakerTurn {
                    start: 0.0,
                    end: 1.0,
                    speaker_id: 0,
                },
                SpeakerTurn {
                    start: 1.0,
                    end: 2.0,
                    speaker_id: 1,
                },
            ]
        }));

        // With diarize = true: must NOT fail with word_alignment_incomplete;
        // must preserve trimmed segments and attribute speakers.
        let diarized = provider
            .transcribe(
                dummy_audio(),
                SttConfig {
                    diarize: true,
                    ..Default::default()
                },
                CancellationToken::new(),
            )
            .await
            .expect("whisper segments + misaligned words must succeed");
        assert_eq!(diarized.segments.len(), 2);
        assert_eq!(diarized.segments[0].text, "Cost is $5.");
        assert_eq!(diarized.segments[0].speaker.as_deref(), Some("Speaker 1"));
        assert_eq!(diarized.segments[1].text, "Thank you.");
        assert_eq!(diarized.segments[1].speaker.as_deref(), Some("Speaker 2"));
        assert_eq!(diarized.metadata["diarization_attempted"], true);
        assert!(diarized.metadata["diarization_failed"].is_null());

        // With diarize = false: must preserve both segments instead of collapsing.
        let plain = provider
            .transcribe(
                dummy_audio(),
                SttConfig {
                    diarize: false,
                    ..Default::default()
                },
                CancellationToken::new(),
            )
            .await
            .expect("diarize=false must preserve segments");
        assert_eq!(plain.segments.len(), 2);
        assert_eq!(plain.segments[0].text, "Cost is $5.");
        assert_eq!(plain.segments[1].text, "Thank you.");
    }

    #[tokio::test]
    async fn missing_diarization_models_reports_skipped_even_when_word_alignment_incomplete() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/audio/transcriptions"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("x-ferriscribe-stt-engine", "cohere")
                    .set_body_json(serde_json::json!({
                        "text": "Keep all these words.",
                        "words": [{"start": 0.0, "end": 0.2, "word": "Keep"}]
                    })),
            )
            .mount(&server)
            .await;

        // Provider has no pyannote models installed.
        let provider = provider_at(&server.uri(), None);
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
        assert_eq!(transcript.metadata["diarization_attempted"], false);
        assert!(
            transcript.metadata["diarization_failed"].is_null(),
            "missing models must surface as Skipped (null failure), not word_alignment_incomplete"
        );
    }

    #[tokio::test]
    async fn invalid_remote_segment_timestamps_are_rejected() {
        for bad_seg in [
            serde_json::json!({"start": -0.5, "end": 1.0, "text": "Neg"}),
            serde_json::json!({"start": 2.0, "end": 1.0, "text": "Inverted"}),
        ] {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .and(path("/v1/audio/transcriptions"))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "text": "Sample",
                    "segments": [bad_seg]
                })))
                .mount(&server)
                .await;
            let err = provider_at(&server.uri(), None)
                .transcribe(
                    dummy_audio(),
                    SttConfig::default(),
                    CancellationToken::new(),
                )
                .await
                .expect_err("invalid segment timestamp must fail");
            assert!(
                err.to_string()
                    .contains("Invalid remote segment timestamps"),
                "unexpected error: {err}"
            );
        }
    }

    #[tokio::test]
    async fn remote_provider_rejects_http_redirects_without_following() {
        let target = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_json(verbose_body()))
            .expect(0)
            .mount(&target)
            .await;

        let proxy = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/audio/transcriptions"))
            .respond_with(ResponseTemplate::new(302).insert_header(
                "Location",
                format!("{}/v1/audio/transcriptions", target.uri()),
            ))
            .mount(&proxy)
            .await;

        let err = provider_at(&proxy.uri(), None)
            .transcribe(
                dummy_audio(),
                SttConfig::default(),
                CancellationToken::new(),
            )
            .await
            .expect_err("redirect must be rejected");
        assert!(
            err.to_string().contains("redirect"),
            "expected redirect error, got: {err}"
        );
    }

    #[test]
    fn allow_public_still_rejects_malformed_host_syntax() {
        for bad in [
            "https://api.openai.com",
            "api.openai.com/v1",
            "api.openai.com:8443",
            "bad host.com",
        ] {
            let err = RemoteSttProvider::new(
                bad,
                8080,
                "whisper-1",
                /* allow_public */ true,
                None,
                PathBuf::new(),
                PathBuf::new(),
            );
            assert!(
                matches!(err, Err(AppError::InvalidInput(_))),
                "malformed host {bad:?} must fail even with allow_public=true"
            );
        }
    }

    #[tokio::test]
    async fn new_with_endpoint_uses_ep_bearer_and_set_endpoint_none_restores_static_key() {
        // 1. new_with_endpoint with api_key=None still authenticates using ep.bearer.
        let paired_server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/audio/transcriptions"))
            .and(header("Authorization", "Bearer pair-token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(verbose_body()))
            .expect(1)
            .mount(&paired_server)
            .await;
        let ep = RemoteEndpoint {
            lan: Some("127.0.0.1".into()),
            tailscale: None,
            port: paired_server.address().port(),
            bearer: Some("pair-token".into()),
            tls_fingerprint: None,
        };
        let p = RemoteSttProvider::new_with_endpoint(
            "127.0.0.1",
            9,
            "whisper-1",
            false,
            None,
            PathBuf::new(),
            PathBuf::new(),
            Some(ep),
        )
        .unwrap();
        p.transcribe(
            dummy_audio(),
            SttConfig::default(),
            CancellationToken::new(),
        )
        .await
        .expect("ep.bearer must be sent even when api_key arg is None");

        // 2. Static custom server with api_key survives set_endpoint(Some(local_no_bearer))
        //    -> set_endpoint(None) without leaking static key to local upstream OR losing it!
        let custom_server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/audio/transcriptions"))
            .and(header("Authorization", "Bearer static-custom-key"))
            .respond_with(ResponseTemplate::new(200).set_body_json(verbose_body()))
            .expect(1)
            .mount(&custom_server)
            .await;

        let local_upstream = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/audio/transcriptions"))
            .and(header_exists("Authorization"))
            .respond_with(ResponseTemplate::new(500))
            .expect(0)
            .mount(&local_upstream)
            .await;
        Mock::given(method("POST"))
            .and(path("/v1/audio/transcriptions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(verbose_body()))
            .expect(1)
            .mount(&local_upstream)
            .await;

        let provider = provider_at(&custom_server.uri(), Some("static-custom-key".into()));
        // Reroute to local upstream with bearer=None: must NOT leak static key.
        provider
            .set_endpoint(
                Some(RemoteEndpoint {
                    lan: Some("127.0.0.1".into()),
                    tailscale: None,
                    port: local_upstream.address().port(),
                    bearer: None,
                    tls_fingerprint: None,
                }),
                None,
                false,
            )
            .await
            .unwrap();
        provider
            .transcribe(
                dummy_audio(),
                SttConfig::default(),
                CancellationToken::new(),
            )
            .await
            .expect("local upstream should receive no Authorization header");

        // Clear endpoint back to None: must restore static-custom-key.
        provider.set_endpoint(None, None, false).await.unwrap();
        provider
            .transcribe(
                dummy_audio(),
                SttConfig::default(),
                CancellationToken::new(),
            )
            .await
            .expect("custom server should receive restored static API key");
    }

    #[tokio::test]
    async fn endpoint_offline_invalidates_stale_url_cache_so_retry_fails_over() {
        use std::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let ep = RemoteEndpoint {
            lan: Some("127.0.0.1".into()),
            tailscale: None,
            port,
            bearer: None,
            tls_fingerprint: None,
        };
        let provider = RemoteSttProvider::new_with_endpoint(
            "127.0.0.1",
            9,
            "whisper-1",
            false,
            None,
            PathBuf::new(),
            PathBuf::new(),
            Some(ep),
        )
        .unwrap();
        // Warm cache while listener is alive.
        let view = provider.bound().await;
        let resolved = view.current_base_url().await.unwrap();
        assert_eq!(resolved, format!("http://127.0.0.1:{port}"));
        assert!(provider.url_cache.slot.lock().await.is_some());

        // Shut down listener: upload hits cached URL, gets ConnectionRefused ->
        // EndpointOffline, and MUST evict the stale cache slot!
        drop(listener);
        let err = view
            .transcribe(
                dummy_audio(),
                SttConfig::default(),
                CancellationToken::new(),
            )
            .await
            .expect_err("dead server must return EndpointOffline");
        assert!(matches!(err, AppError::EndpointOffline { .. }));
        assert!(
            provider.url_cache.slot.lock().await.is_none(),
            "EndpointOffline must evict the stale URL cache entry"
        );
    }

    #[test]
    fn remote_diarization_available_rejects_zero_byte_dir_and_truncated_catalog() {
        let dir = tempfile::tempdir().unwrap();
        let seg = dir.path().join("segmentation-3.0.onnx");
        let emb = dir.path().join("wespeaker_en_voxceleb_CAM++.onnx");
        let p = RemoteSttProvider::new(
            "localhost",
            8080,
            "whisper-1",
            false,
            None,
            seg.clone(),
            emb.clone(),
        )
        .unwrap();
        assert!(!p.diarization_available());

        std::fs::create_dir(&seg).unwrap();
        std::fs::create_dir(&emb).unwrap();
        assert!(!p.diarization_available());
        std::fs::remove_dir(&seg).unwrap();
        std::fs::remove_dir(&emb).unwrap();

        std::fs::write(&seg, b"").unwrap();
        std::fs::write(&emb, b"").unwrap();
        assert!(!p.diarization_available());

        std::fs::write(&seg, b"truncated").unwrap();
        std::fs::write(&emb, b"truncated").unwrap();
        assert!(!p.diarization_available());

        std::fs::File::create(&seg)
            .unwrap()
            .set_len(5_983_836)
            .unwrap();
        std::fs::File::create(&emb)
            .unwrap()
            .set_len(29_292_684)
            .unwrap();
        assert!(p.diarization_available());
    }

    #[tokio::test]
    async fn remote_post_and_diarization_run_concurrently() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/audio/transcriptions"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_delay(Duration::from_millis(250))
                    .set_body_json(serde_json::json!({
                        "text": "Hello doctor.",
                        "segments": [{"start": 0.0, "end": 1.0, "text": "Hello doctor."}]
                    })),
            )
            .mount(&server)
            .await;

        let dir = tempfile::tempdir().unwrap();
        let mut provider = provider_at(&server.uri(), None);
        provider.segmentation_model_path = dir.path().join("seg");
        provider.embedding_model_path = dir.path().join("emb");
        std::fs::write(&provider.segmentation_model_path, b"synthetic").unwrap();
        std::fs::write(&provider.embedding_model_path, b"synthetic").unwrap();

        let started_at = std::time::Instant::now();
        let diar_started_ms = Arc::new(AtomicU64::new(u64::MAX));
        let diar_started_ms_clone = Arc::clone(&diar_started_ms);
        provider.test_diarizer = Some(Arc::new(move || {
            diar_started_ms_clone.store(started_at.elapsed().as_millis() as u64, Ordering::SeqCst);
            vec![crate::diarization::SpeakerTurn {
                speaker_id: 0,
                start: 0.0,
                end: 1.0,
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
            .expect("concurrent remote transcribe must succeed");

        let diar_ms = diar_started_ms.load(Ordering::SeqCst);
        assert!(
            diar_ms < 200,
            "diarization must start concurrently BEFORE the 250 ms HTTP response finishes (started at {diar_ms} ms)"
        );
        assert_eq!(transcript.segments[0].speaker.as_deref(), Some("Speaker 1"));
        assert_eq!(transcript.metadata["diarization_attempted"], true);
    }

    #[tokio::test]
    async fn remote_endpoint_offline_cancels_in_flight_diarization_promptly() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener); // Closed port → immediate ConnectionRefused → EndpointOffline.

        let dir = tempfile::tempdir().unwrap();
        let mut provider = provider_at(&format!("http://127.0.0.1:{port}"), None);
        provider.segmentation_model_path = dir.path().join("seg");
        provider.embedding_model_path = dir.path().join("emb");
        std::fs::write(&provider.segmentation_model_path, b"synthetic").unwrap();
        std::fs::write(&provider.embedding_model_path, b"synthetic").unwrap();

        let observed_cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let observed_cancel_clone = Arc::clone(&observed_cancel);
        provider.test_cancellable_diarizer = Some(Arc::new(move |token: CancellationToken| {
            let deadline = std::time::Instant::now() + Duration::from_secs(2);
            while std::time::Instant::now() < deadline {
                if token.is_cancelled() {
                    observed_cancel_clone.store(true, Ordering::SeqCst);
                    return Err(AppError::Cancelled);
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            Ok(Vec::new())
        }));

        let err = provider
            .transcribe(
                dummy_audio(),
                SttConfig {
                    diarize: true,
                    ..Default::default()
                },
                CancellationToken::new(),
            )
            .await
            .expect_err("offline server must return EndpointOffline");
        assert!(matches!(err, AppError::EndpointOffline { .. }));
        assert!(
            observed_cancel.load(Ordering::SeqCst),
            "EndpointOffline must cancel the concurrent diarization token promptly"
        );
    }

    #[test]
    fn diarization_available_returns_true_when_only_community1_models_exist() {
        let dir = tempfile::tempdir().unwrap();
        let seg = crate::models::pyannote_model_path(dir.path(), "segmentation-3.0.onnx");
        let emb =
            crate::models::pyannote_model_path(dir.path(), "wespeaker_en_voxceleb_CAM++.onnx");
        let provider =
            RemoteSttProvider::new("localhost", 8080, "whisper", false, None, seg, emb).unwrap();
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

    #[tokio::test]
    async fn precomputed_diarization_reuses_turns_and_exclusive_turns_without_running_diarizer() {
        use medical_core::types::{PrecomputedDiarization, PrecomputedSpeakerTurn};

        let server = MockServer::start().await;
        // Remote Whisper returns both segments AND words with 1 isolated token mismatch ("$5" vs "five")
        Mock::given(method("POST"))
            .and(path("/v1/audio/transcriptions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "text": "Cost is $5. Thank you.",
                "segments": [
                    { "start": 0.0, "end": 2.0, "text": "Cost is $5. Thank you." }
                ],
                "words": [
                    { "start": 0.0, "end": 0.3, "word": "Cost" },
                    { "start": 0.3, "end": 0.6, "word": "is" },
                    { "start": 0.6, "end": 0.9, "word": "five" },
                    { "start": 1.1, "end": 1.5, "word": "Thank" },
                    { "start": 1.5, "end": 1.9, "word": "you." }
                ]
            })))
            .mount(&server)
            .await;

        let mut provider = provider_at(&server.uri(), None);
        // Deliberately poison `test_diarizer` to panic if invoked — precomputed must bypass it!
        provider.test_diarizer = Some(Arc::new(|| {
            panic!("test_diarizer must NOT be called when precomputed_diarization is supplied");
        }));

        let precomputed = PrecomputedDiarization {
            // Overlapping primary turns make "Thank you." ambiguous without exclusive_turns.
            turns: vec![
                PrecomputedSpeakerTurn {
                    speaker_id: 0,
                    start: 0.0,
                    end: 2.0,
                },
                PrecomputedSpeakerTurn {
                    speaker_id: 1,
                    start: 1.0,
                    end: 2.0,
                },
            ],
            exclusive_turns: Some(vec![
                PrecomputedSpeakerTurn {
                    speaker_id: 0,
                    start: 0.0,
                    end: 1.0,
                },
                PrecomputedSpeakerTurn {
                    speaker_id: 1,
                    start: 1.0,
                    end: 2.0,
                },
            ]),
            engine: "community-1".into(),
        };

        let transcript = provider
            .transcribe(
                dummy_audio(),
                SttConfig {
                    diarize: true,
                    precomputed_diarization: Some(precomputed),
                    ..Default::default()
                },
                CancellationToken::new(),
            )
            .await
            .expect("precomputed diarization with graceful 1-token mismatch must succeed");

        assert_eq!(transcript.metadata["diarization"], true);
        assert_eq!(transcript.metadata["diarization_attempted"], true);
        assert_eq!(transcript.metadata["diarization_engine"], "community-1");
        assert!(transcript.metadata["diarization_failed"].is_null());
        // Lossless verbatim text split cleanly across Speaker 1 and Speaker 2!
        let joined: String = transcript
            .segments
            .iter()
            .map(|s| s.text.as_str())
            .collect();
        assert_eq!(joined, "Cost is $5. Thank you.");
        assert_eq!(transcript.segments.len(), 2);
        assert_eq!(transcript.segments[0].speaker.as_deref(), Some("Speaker 1"));
        assert_eq!(transcript.segments[1].speaker.as_deref(), Some("Speaker 2"));
    }

    #[tokio::test]
    async fn new_with_endpoint_never_leaks_static_api_key_when_ep_bearer_is_none() {
        let ep_server = MockServer::start().await;
        // Reject any request carrying Authorization to the bearer-less endpoint.
        Mock::given(method("POST"))
            .and(path("/v1/audio/transcriptions"))
            .and(wiremock::matchers::header_exists("Authorization"))
            .respond_with(ResponseTemplate::new(401))
            .expect(0)
            .mount(&ep_server)
            .await;
        Mock::given(method("POST"))
            .and(path("/v1/audio/transcriptions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(verbose_body()))
            .expect(1)
            .mount(&ep_server)
            .await;

        let static_server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/audio/transcriptions"))
            .and(wiremock::matchers::header(
                "Authorization",
                "Bearer custom-static-secret",
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(verbose_body()))
            .expect(1)
            .mount(&static_server)
            .await;

        let ep_port = ep_server.address().port();
        let static_port = static_server.address().port();
        let provider = RemoteSttProvider::new_with_endpoint(
            "127.0.0.1",
            static_port,
            "whisper-1",
            false,
            Some("custom-static-secret".to_string()),
            PathBuf::from("/nonexistent/seg.onnx"),
            PathBuf::from("/nonexistent/emb.onnx"),
            Some(RemoteEndpoint {
                lan: Some("127.0.0.1".to_string()),
                tailscale: None,
                port: ep_port,
                bearer: None,
                tls_fingerprint: None,
            }),
        )
        .expect("build provider");

        // Request to bearer-less RemoteEndpoint must NOT send static_api_key.
        provider
            .transcribe(
                dummy_audio(),
                SttConfig::default(),
                CancellationToken::new(),
            )
            .await
            .expect("bearer-less endpoint must not receive static_api_key");

        // Clearing endpoint back to None restores static_api_key for base_url.
        provider
            .set_endpoint(None, None, false)
            .await
            .expect("clear endpoint");
        provider
            .transcribe(
                dummy_audio(),
                SttConfig::default(),
                CancellationToken::new(),
            )
            .await
            .expect("cleared endpoint must restore static_api_key");
    }

    #[tokio::test]
    async fn remote_provider_forwards_retry_decode_options_and_short_circuits_empty_audio() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/audio/transcriptions"))
            .and(|req: &wiremock::Request| {
                // Multipart body contains binary WAV bytes, so inspect via lossy UTF-8.
                let body = String::from_utf8_lossy(&req.body);
                body.contains("name=\"best_of\"\r\n\r\n5\r\n")
                    && body.contains("name=\"condition_on_previous_text\"\r\n\r\ntrue\r\n")
                    && body.contains("name=\"temperature\"\r\n\r\n0.2\r\n")
            })
            .respond_with(ResponseTemplate::new(200).set_body_json(verbose_body()))
            .expect(1)
            .mount(&server)
            .await;

        let provider = provider_at(&server.uri(), None);

        // Empty and 0-sample-rate audio must short-circuit with zero HTTP requests.
        for empty in [
            AudioData {
                samples: vec![],
                sample_rate: 16_000,
                channels: 1,
            },
            AudioData {
                samples: vec![0.5; 512],
                sample_rate: 0,
                channels: 1,
            },
        ] {
            let t = provider
                .transcribe(empty, SttConfig::default(), CancellationToken::new())
                .await
                .expect("empty audio short-circuits cleanly");
            assert!(t.text.is_empty());
            assert!(t.segments.is_empty());
        }

        // Real audio with retry decode options reaches server exactly once.
        provider
            .transcribe(
                dummy_audio(),
                SttConfig {
                    best_of: Some(5),
                    no_context: Some(false),
                    ..Default::default()
                },
                CancellationToken::new(),
            )
            .await
            .expect("retry decode options forwarded");
    }

    #[tokio::test]
    async fn auto_retry_failed_false_disables_remote_stt_busy_retries() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/audio/transcriptions"))
            .respond_with(ResponseTemplate::new(503))
            .expect(1)
            .mount(&server)
            .await;

        let mut cfg = medical_core::types::settings::AppConfig::default();
        cfg.auto_retry_failed = false;
        let policy = crate::client::SttRetryConfig::from_app_config(&cfg);
        assert!(policy.busy_max_wait.is_zero());

        let provider = provider_at(&server.uri(), None).with_retry_policy(policy);
        let bound = provider.bound().await;
        let err = bound
            .transcribe(
                dummy_audio(),
                SttConfig::default(),
                CancellationToken::new(),
            )
            .await
            .expect_err("503 must fail immediately when auto_retry_failed=false");
        assert!(err.to_string().contains("503"), "got: {err}");
        assert_eq!(server.received_requests().await.unwrap().len(), 1);
    }
}
